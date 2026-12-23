pub mod anthropic_messages;
pub mod auxiliary;
pub mod openai_chat;
pub mod openai_responses;
pub mod replay;

use async_trait::async_trait;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use gateway_core::{parse_web_model_spec, CanonicalRequest, DisconnectPolicy, ModelTransport, RequestIdentity};
use gateway_scheduler::StabilityScheduler;
use gateway_session::SessionStore;
use replay::TurnManager;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[async_trait]
pub trait ProviderReloader: Send + Sync {
    async fn reload_all(&self) -> Result<Vec<String>, String>;
}

#[derive(Clone)]
pub struct IngressConfig {
    pub expected_bearer_token: Option<String>,
    pub sse_heartbeat: Duration,
    pub disconnect_policy: DisconnectPolicy,
    pub reconnect_grace: Duration,
    pub idempotency_ttl: Duration,
    pub max_replay_buffer_bytes: usize,
    /// Phase 0 抓包模式：非空时将脱敏后的真实请求头与请求体落盘到该目录
    pub capture_dir: Option<PathBuf>,
}

impl Default for IngressConfig {
    fn default() -> Self {
        Self {
            expected_bearer_token: None,
            sse_heartbeat: Duration::from_secs(10),
            disconnect_policy: DisconnectPolicy::GraceWindow,
            reconnect_grace: Duration::from_secs(15),
            idempotency_ttl: Duration::from_secs(60),
            max_replay_buffer_bytes: 4 * 1024 * 1024,
            capture_dir: None,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: IngressConfig,
    pub transports: Arc<HashMap<String, Arc<dyn ModelTransport>>>,
    pub default_model: String,
    pub turns: Arc<TurnManager>,
    pub scheduler: Arc<StabilityScheduler>,
    pub store: Option<Arc<SessionStore>>,
    pub reloader: Option<Arc<dyn ProviderReloader>>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        // Phase 1: OpenCode (OpenAI Chat Completions)
        .route("/v1/chat/completions", post(openai_chat::chat_completions))
        // Phase 4: Codex CLI / App (OpenAI Responses)
        .route("/v1/responses", post(openai_responses::create_response))
        .route(
            "/v1/responses/{id}/cancel",
            post(openai_responses::cancel_response),
        )
        // Phase 5: Claude Code (Anthropic Messages)
        .route("/v1/messages", post(anthropic_messages::create_message))
        .route(
            "/v1/messages/count_tokens",
            post(anthropic_messages::count_tokens),
        )
        // Admin & Human-in-the-Loop control endpoints
        .route("/admin/health", get(admin_health))
        .route("/admin/status", get(admin_status))
        .route("/admin/requests/{id}/cancel", post(admin_cancel_request))
        .route("/admin/providers/{id}/resume", post(admin_resume_provider))
        .route("/admin/providers/reload", post(admin_reload_providers))
        .with_state(state)
}

pub(crate) fn check_auth_and_origin(
    headers: &HeaderMap,
    config: &IngressConfig,
) -> Result<String, Response> {
    // 禁止浏览器跨域页面调用本地网关
    if headers.contains_key("origin") {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "type": "permission_error",
                    "message": "cross-origin browser requests are forbidden on localhost gateway"
                }
            })),
        )
            .into_response());
    }

    let provided = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        })
        .filter(|s| !s.is_empty());

    if let Some(expected) = &config.expected_bearer_token {
        if !expected.is_empty() && provided != Some(expected.as_str()) {
            return Err((
                StatusCode::UNAUTHORIZED,
                [("x-should-retry", "false")],
                Json(json!({
                    "error": {
                        "type": "authentication_error",
                        "message": "invalid or missing Bearer / x-api-key token"
                    }
                })),
            )
                .into_response());
        }
    }

    Ok(provided.unwrap_or("local_default").to_string())
}

/// 严格按 v1.2.1 规范分离会话、代理、父子血缘、缓存亲和与用户作用域
pub(crate) fn extract_identity(
    headers: &HeaderMap,
    token_scope: &str,
    body_user: Option<&str>,
    body_prompt_cache_key: Option<&str>,
    previous_response_id: Option<String>,
) -> RequestIdentity {
    let hdr = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };

    // 1) 独立会话/线程 ID（严禁把 X-Session-Id / x-session-affinity 混入）
    let session_id = hdr("x-webbridge-session")
        .or_else(|| hdr("x-opencode-session-id"))
        .or_else(|| hdr("thread-id"))
        .or_else(|| hdr("x-claude-code-session-id"));

    // 2) 同会话内子代理 ID（Claude Code）
    let agent_id = hdr("x-claude-code-agent-id");
    let parent_agent_id = hdr("x-claude-code-parent-agent-id");

    // 3) 直接父会话/父线程 ID
    let parent_session_id = hdr("x-opencode-parent-session-id")
        .or_else(|| hdr("x-codex-parent-thread-id"));

    // 4) 缓存亲和键（仅作提示，绝不替代 session_id）
    let cache_affinity_key = hdr("x-session-affinity")
        .or_else(|| hdr("x-session-id"))
        .or_else(|| hdr("session-id"))
        .or_else(|| body_prompt_cache_key.map(ToString::to_string));

    let request_class = hdr("x-claude-code-request-class");

    let workspace = hdr("x-webbridge-workspace").unwrap_or_default();
    let user_part = body_user.unwrap_or("");
    let user_scope = format!("{token_scope}|{workspace}|{user_part}");

    let client_kind = hdr("x-webbridge-client").or_else(|| hdr("user-agent"));

    RequestIdentity {
        session_id,
        agent_id,
        parent_agent_id,
        parent_session_id,
        cache_affinity_key,
        request_class,
        user_scope,
        previous_response_id,
        client_kind,
    }
}

pub(crate) fn capture_golden_fixture(
    capture_dir: &Option<PathBuf>,
    request_id: &str,
    headers: &HeaderMap,
    raw_body: &Value,
) {
    let Some(dir) = capture_dir else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut sanitized_headers = serde_json::Map::new();
    for (k, v) in headers {
        let key = k.as_str().to_lowercase();
        let val = if key == "authorization" || key == "x-api-key" || key == "cookie" {
            "[REDACTED]".to_string()
        } else {
            v.to_str().unwrap_or("<non-utf8>").to_string()
        };
        sanitized_headers.insert(key, Value::String(val));
    }
    let record = json!({
        "request_id": request_id,
        "headers": sanitized_headers,
        "body": raw_body
    });
    let path = dir.join(format!("capture_{request_id}.json"));
    if let Ok(pretty) = serde_json::to_string_pretty(&record) {
        let _ = std::fs::write(path, pretty);
    }
}


/// 按精确模型名、或动态语法 `web/<provider>[/<web_model>][@<effort>]` 解析目标 Transport，
/// 并将解析出的网页子模型与推理强度写回 `CanonicalRequest`（显式 API 参数优先于 `@effort` 后缀）。
pub(crate) fn resolve_transport_for_request(
    state: &AppState,
    canonical: &mut CanonicalRequest,
) -> Option<Arc<dyn ModelTransport>> {
    if let Some(tr) = state.transports.get(&canonical.model) {
        return Some(Arc::clone(tr));
    }

    let (base_model, parsed_web_model, parsed_effort) = parse_web_model_spec(&canonical.model);
    if canonical.web_model.is_none() {
        canonical.web_model = parsed_web_model;
    }
    if canonical.reasoning.effort.is_none() {
        if let Some(eff) = parsed_effort {
            let enabled = eff != "none";
            if canonical.reasoning.enabled.is_none() {
                canonical.reasoning.enabled = Some(enabled);
            }
            canonical.reasoning.effort = Some(eff);
        }
    }

    state
        .transports
        .get(&base_model)
        .or_else(|| state.transports.get(&state.default_model))
        .cloned()
}

async fn list_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let data: Vec<Value> = state
        .transports
        .keys()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 1733529600,
                "owned_by": "webbridge-local"
            })
        })
        .collect();
    Json(json!({ "object": "list", "data": data })).into_response()
}

async fn admin_health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let active_turns = state.turns.active_count().await;
    Json(json!({
        "status": "ok",
        "models": state.transports.keys().collect::<Vec<_>>(),
        "protocols": ["openai_chat", "openai_responses", "anthropic_messages"],
        "active_turns": active_turns,
        "disconnect_policy": state.config.disconnect_policy
    }))
    .into_response()
}

async fn admin_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let providers = state.scheduler.status_snapshot().await;
    let active_turns = state.turns.active_count().await;
    let audit_rows = state.store.as_ref().map(|s| s.audit_row_count()).unwrap_or(0);
    let snapshot_mode = state.store.as_ref().map(|s| s.snapshot_mode());
    Json(json!({
        "status": "ok",
        "active_turns": active_turns,
        "audit_rows": audit_rows,
        "snapshot_mode": snapshot_mode,
        "providers": providers
    }))
    .into_response()
}

async fn admin_cancel_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    if state.turns.explicit_cancel(&id).await {
        Json(json!({ "status": "cancelled", "request_id": id })).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "type": "not_found_error", "message": "request not active" } })),
        )
            .into_response()
    }
}

async fn admin_resume_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let resumed = state.scheduler.resume_provider(&id).await
        || state.scheduler.resume_provider(&format!("web:{id}")).await;
    if resumed {
        Json(json!({ "status": "resumed", "provider": id })).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "type": "not_found_error", "message": "provider not tracked or not paused" } })),
        )
            .into_response()
    }
}

async fn admin_reload_providers(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let Some(reloader) = &state.reloader else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({ "error": { "type": "not_supported", "message": "provider reloader not configured" } })),
        )
            .into_response();
    };
    match reloader.reload_all().await {
        Ok(reloaded) => Json(json!({ "status": "reloaded", "providers": reloaded })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "type": "reload_error", "message": e } })),
        )
            .into_response(),
    }
}
