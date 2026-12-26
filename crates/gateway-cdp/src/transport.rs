use crate::attachment::{
    extract_latest_turn_instruction, plan_prompt_delivery_with_tools, DeliveryPlan,
};
use crate::client::CdpSession;
use crate::provider::{ProviderPlugin, ProviderTier};
use async_trait::async_trait;
use gateway_core::{
    generate_128bit_hex, CanonicalRequest, EventStream, ModelTransport, StopReason, StreamEvent,
    TokenAccuracy, ToolChoice, ToolParsePolicy, TransportError,
};
use gateway_parser::StreamingToolParser;
use gateway_prompt::{
    compile_compact_tool_signatures, compile_delta_messages_with_options,
    compile_full_prompt_with_options, compile_handshake_ack_with_messages,
    compile_handshake_nudge, compile_session_setup_with_handshake,
    response_has_handshake_block, PromptOptions, PromptProfile,
};
use gateway_session::redact_secrets;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const BINDING_NAME: &str = "__wbEmit";
const ISOLATED_WORLD_NAME: &str = "wb_main_bridge";
const DEFAULT_POOL_SLOT: &str = "__default__";

#[derive(Debug, Clone)]
pub struct CdpTransportOptions {
    pub tool_parse_policy: ToolParsePolicy,
    pub debug_unknown_sse: bool,
    pub redact_attachment_secrets: bool,
    pub max_tabs_per_provider: usize,
    pub prompt_profile_override: Option<PromptProfile>,
    pub prompt_template_override: Option<String>,
    /// 新工具会话首轮是否自动执行 1 轮静默握手预热（None = 跟随 Provider manifest，默认 true）
    pub init_handshake_override: Option<bool>,
    /// 握手预热未输出合规 JSON 块时的最大自动纠偏次数（默认 1）
    pub handshake_max_retries: usize,
    /// 可选：该模型映射在网页版 UI 内的默认子模型名（如 DeepSeek / Hunyuan / Qwen3-Max）
    pub default_web_model: Option<String>,
    /// 可选：该模型映射在网页版 UI 内的默认推理强度（none / low / medium / high / max）
    pub default_reasoning_effort: Option<String>,
}

impl Default for CdpTransportOptions {
    fn default() -> Self {
        Self {
            tool_parse_policy: ToolParsePolicy::Strict,
            debug_unknown_sse: false,
            redact_attachment_secrets: true,
            max_tabs_per_provider: 4,
            prompt_profile_override: None,
            prompt_template_override: None,
            init_handshake_override: None,
            handshake_max_retries: 1,
            default_web_model: None,
            default_reasoning_effort: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct BridgeEnvelope {
    secret: String,
    turn_id: String,
    seq: u64,
    kind: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    retry_after_secs: Option<u64>,
    #[serde(default)]
    accumulated_tokens: Option<u64>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

struct ActiveTabState {
    target_id: String,
    session: Arc<CdpSession>,
    root_frame_id: String,
    isolated_ctx_id: i64,
    tab_secret: String,
    _channel_event: String,
    nonce: String,
    seeded_msg_count: usize,
    active_session_key: Option<String>,
    handshake_done: bool,
    applied_web_model: Option<String>,
    applied_reasoning_effort: Option<String>,
    last_accumulated_tokens: u64,
}

/// CDP Web Transport：
/// - 主 Frame 专属 executionContextId 隔离世界 Binding
/// - 严格连续序号 seq == last_seq + 1 校验
/// - 多会话并发标签页池（按 `(user_scope, session_id, agent_id)` 隔离，防止主/子代理串台）
/// - 缓存标签页失活自动重建与多标签页防冲突锁定
/// - 附件密钥自动脱敏 + CDP DOM.setFileInputFiles 上传与就绪检测
/// - 网关侧显式发送按钮兜底、插件热重载与分阶段耗时日志打点
pub struct CdpWebTransport {
    id: String,
    debug_base_url: String,
    plugin: Arc<RwLock<ProviderPlugin>>,
    options: CdpTransportOptions,
    tab_pool: Arc<Mutex<HashMap<String, Arc<Mutex<Option<ActiveTabState>>>>>>,
}

impl CdpWebTransport {
    pub fn new(debug_base_url: String, plugin: ProviderPlugin) -> Self {
        Self::new_with_options(debug_base_url, plugin, CdpTransportOptions::default())
    }

    pub fn new_with_options(
        debug_base_url: String,
        plugin: ProviderPlugin,
        options: CdpTransportOptions,
    ) -> Self {
        Self {
            id: format!("web:{}", plugin.manifest.id),
            debug_base_url,
            plugin: Arc::new(RwLock::new(plugin)),
            options,
            tab_pool: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 热重载磁盘上的 manifest.json / hook.js / input.js，并清空已缓存标签页以注入新脚本
    pub async fn reload_plugin(&self) -> Result<String, TransportError> {
        let dir = self.plugin.read().await.dir.clone();
        let reloaded = ProviderPlugin::load_from_dir(&dir)?;
        let id = reloaded.manifest.id.clone();
        *self.plugin.write().await = reloaded;
        let slots: Vec<Arc<Mutex<Option<ActiveTabState>>>> =
            self.tab_pool.lock().await.values().cloned().collect();
        for slot in slots {
            *slot.lock().await = None;
        }
        info!(provider = %id, dir = %dir.display(), "Hot-reloaded provider plugin scripts");
        Ok(id)
    }

    async fn resolve_pool_slot(&self, route_key: Option<&str>) -> Arc<Mutex<Option<ActiveTabState>>> {
        let mut pool = self.tab_pool.lock().await;
        let slot_key = match route_key {
            Some(rk) if self.options.max_tabs_per_provider > 1 => {
                if pool.contains_key(rk) || pool.len() < self.options.max_tabs_per_provider {
                    rk.to_string()
                } else {
                    DEFAULT_POOL_SLOT.to_string()
                }
            }
            _ => DEFAULT_POOL_SLOT.to_string(),
        };
        Arc::clone(
            pool.entry(slot_key)
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    }

    async fn collect_claimed_target_ids(&self, exclude_slot: &Arc<Mutex<Option<ActiveTabState>>>) -> HashSet<String> {
        let slots: Vec<Arc<Mutex<Option<ActiveTabState>>>> =
            self.tab_pool.lock().await.values().cloned().collect();
        let mut claimed = HashSet::new();
        for slot in slots {
            if Arc::ptr_eq(&slot, exclude_slot) {
                continue;
            }
            if let Ok(guard) = slot.try_lock() {
                if let Some(st) = guard.as_ref() {
                    claimed.insert(st.target_id.clone());
                }
            }
        }
        claimed
    }

    async fn init_session_on_target(
        &self,
        plugin: &ProviderPlugin,
        target_id: String,
        session: Arc<CdpSession>,
    ) -> Result<ActiveTabState, TransportError> {
        session
            .wait_document_ready(Some(&plugin.manifest.home_url), Duration::from_secs(10))
            .await?;

        let _ = session.apply_ua_client_hints_override().await;

        let (root_frame_id, isolated_ctx_id) = session
            .setup_main_frame_isolated_binding(BINDING_NAME, ISOLATED_WORLD_NAME)
            .await?;

        let tab_secret = generate_128bit_hex();
        let channel_event = format!("wb-evt-{}", generate_128bit_hex());
        let nonce = generate_128bit_hex();

        let relay_js = build_isolated_relay_js(&channel_event, &tab_secret);
        session
            .eval_in_context(Some(isolated_ctx_id), &relay_js)
            .await?;

        let main_bootstrap = format!(
            "window.__WB_CHANNEL_EVENT__ = {};\nwindow.__WB_DEBUG_SSE__ = {};\n{}\n{}",
            serde_json::to_string(&channel_event).unwrap(),
            if self.options.debug_unknown_sse {
                "true"
            } else {
                "false"
            },
            plugin.hook_js,
            plugin.input_js
        );
        session.eval_in_context(None, &main_bootstrap).await?;

        info!(
            provider = %plugin.manifest.id,
            target_id = %target_id,
            root_frame = %root_frame_id,
            isolated_ctx = isolated_ctx_id,
            "CDP tab initialized with main-frame isolated binding"
        );

        Ok(ActiveTabState {
            target_id,
            session,
            root_frame_id,
            isolated_ctx_id,
            tab_secret,
            _channel_event: channel_event,
            nonce,
            seeded_msg_count: 0,
            active_session_key: None,
            handshake_done: false,
            applied_web_model: None,
            applied_reasoning_effort: None,
            last_accumulated_tokens: 0,
        })
    }

    async fn ensure_tab(
        &self,
        plugin: &ProviderPlugin,
        route_key: Option<&str>,
    ) -> Result<(Arc<Mutex<Option<ActiveTabState>>>, u64), TransportError> {
        let t0 = Instant::now();
        let slot = self.resolve_pool_slot(route_key).await;
        let claimed = self.collect_claimed_target_ids(&slot).await;

        let mut guard = slot.lock().await;
        let mut preferred_id: Option<String> = None;

        if let Some(existing) = guard.as_ref() {
            let listed = CdpSession::is_target_listed(&self.debug_base_url, &existing.target_id).await;
            let alive = if listed {
                existing.session.is_alive().await
            } else {
                false
            };
            if listed && alive {
                return Ok((Arc::clone(&slot), t0.elapsed().as_millis() as u64));
            }
            warn!(
                provider = %plugin.manifest.id,
                target_id = %existing.target_id,
                listed,
                alive,
                "Cached CDP tab became stale or unresponsive; rebuilding tab session"
            );
            preferred_id = if listed {
                Some(existing.target_id.clone())
            } else {
                None
            };
            *guard = None;
        }

        let mut target = CdpSession::discover_or_open_target_with_preference(
            &self.debug_base_url,
            &plugin.manifest.home_url,
            &plugin.manifest.url_patterns,
            preferred_id.as_deref(),
        )
        .await?;

        // 若该 target_id 已被其他并发会话槽位占用，则为本会话独立新开标签页避免串台
        if claimed.contains(&target.id) {
            info!(
                provider = %plugin.manifest.id,
                claimed_target = %target.id,
                "Target tab is claimed by another concurrent session; opening dedicated tab"
            );
            target = CdpSession::open_new_tab(&self.debug_base_url, &plugin.manifest.home_url).await?;
        }

        let target_id = target.id.clone();
        let target_url = target.url.clone();
        let ws_url = target
            .ws_url
            .ok_or_else(|| TransportError::Fatal("target missing ws_url".into()))?;
        let session = Arc::new(CdpSession::connect(&ws_url).await?);
        let host_part = plugin
            .manifest
            .home_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or("");
        if target_url == "about:blank" || (!host_part.is_empty() && !target_url.contains(host_part))
        {
            session.navigate(&plugin.manifest.home_url).await?;
        }
        let state = self.init_session_on_target(plugin, target_id, session).await?;
        self.wait_new_chat_ready(plugin, &state.session).await;
        *guard = Some(state);
        drop(guard);
        Ok((slot, t0.elapsed().as_millis() as u64))
    }

    async fn wait_new_chat_ready(&self, plugin: &ProviderPlugin, session: &CdpSession) {
        let timeout_ms = plugin
            .manifest
            .capabilities
            .new_chat_ready_timeout_ms
            .max(500);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let check_js = r#"(function() {
            if (typeof window.__wbIsChatReady === 'function') return Boolean(window.__wbIsChatReady());
            if (typeof window.__wbFocusInput === 'function') return Boolean(window.__wbFocusInput());
            return document.readyState === 'complete';
        })()"#;
        loop {
            if let Ok(Value::Bool(true)) = session.eval_in_context(None, check_js).await {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    provider = %plugin.manifest.id,
                    timeout_ms,
                    "New chat readiness check timed out; continuing cautiously"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn wait_attachment_ready(
        &self,
        plugin: &ProviderPlugin,
        session: &CdpSession,
        filename: &str,
    ) -> Result<(), TransportError> {
        let timeout = Duration::from_secs(
            plugin
                .manifest
                .capabilities
                .attachment_ready_timeout_secs
                .max(3),
        );
        let deadline = tokio::time::Instant::now() + timeout;
        let check_js = format!(
            "(window.__wbWaitAttachmentReady ? Boolean(window.__wbWaitAttachmentReady({})) : true)",
            serde_json::to_string(filename).unwrap()
        );
        loop {
            match session.eval_in_context(None, &check_js).await {
                Ok(Value::Bool(true)) => return Ok(()),
                Ok(_) => {}
                Err(e) => warn!("__wbWaitAttachmentReady check error: {e}"),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(TransportError::ContextOverflow(format!(
                    "attachment `{filename}` did not finish uploading within {}s",
                    timeout.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn ensure_submitted_fallback(&self, plugin: &ProviderPlugin, session: &CdpSession) {
        tokio::time::sleep(Duration::from_millis(180)).await;
        let is_empty = session
            .eval_in_context(
                None,
                "(typeof window.__wbIsInputEmpty === 'function' ? Boolean(window.__wbIsInputEmpty()) : true)",
            )
            .await
            .unwrap_or(Value::Bool(true));

        if is_empty == Value::Bool(true) {
            return;
        }

        let submitted_via_hook = session
            .eval_in_context(
                None,
                "(typeof window.__wbSubmitInput === 'function' ? Boolean(window.__wbSubmitInput()) : false)",
            )
            .await
            .unwrap_or(Value::Bool(false));

        if submitted_via_hook == Value::Bool(true) {
            info!(
                provider = %plugin.manifest.id,
                "Input remained non-empty after Enter; triggered explicit __wbSubmitInput() fallback"
            );
            return;
        }

        if let Some(sel) = plugin.manifest.capabilities.send_button_selector_trimmed() {
            let click_js = format!(
                r#"(function() {{
                    const el = document.querySelector({});
                    if (el && el.offsetWidth > 0 && el.offsetHeight > 0) {{
                        el.click();
                        return true;
                    }}
                    return false;
                }})()"#,
                serde_json::to_string(sel).unwrap()
            );
            let clicked = session
                .eval_in_context(None, &click_js)
                .await
                .unwrap_or(Value::Bool(false));
            if clicked == Value::Bool(true) {
                info!(
                    provider = %plugin.manifest.id,
                    selector = sel,
                    "Input remained non-empty after Enter; clicked send_button_selector fallback"
                );
            }
        }
    }
}

fn build_isolated_relay_js(channel_event: &str, tab_secret: &str) -> String {
    let ev = serde_json::to_string(channel_event).unwrap();
    let sec = serde_json::to_string(tab_secret).unwrap();
    format!(
        r#"(function() {{
  if (globalThis.__wbRelayInstalled) return;
  globalThis.__wbRelayInstalled = true;
  const emit = globalThis.{BINDING_NAME};
  const secret = {sec};
  window.addEventListener({ev}, (e) => {{
    try {{
      const d = e && e.detail ? e.detail : null;
      if (!d || typeof emit !== 'function') return;
      const payload = {{
        secret,
        turn_id: String(d.turn_id || ''),
        seq: Number(d.seq || 0),
        kind: String(d.kind || ''),
        text: String(d.text || ''),
        error: String(d.error || '')
      }};
      if (typeof d.retry_after_secs === 'number' && isFinite(d.retry_after_secs) && d.retry_after_secs > 0) {{
        payload.retry_after_secs = Math.floor(d.retry_after_secs);
      }}
      if (typeof d.accumulated_tokens === 'number' && isFinite(d.accumulated_tokens) && d.accumulated_tokens >= 0) {{
        payload.accumulated_tokens = Math.floor(d.accumulated_tokens);
      }}
      if (typeof d.input_tokens === 'number' && isFinite(d.input_tokens) && d.input_tokens >= 0) {{
        payload.input_tokens = Math.floor(d.input_tokens);
      }}
      if (typeof d.output_tokens === 'number' && isFinite(d.output_tokens) && d.output_tokens >= 0) {{
        payload.output_tokens = Math.floor(d.output_tokens);
      }}
      emit(JSON.stringify(payload));
    }} catch (_) {{}}
  }});
}})();"#
    )
}

impl CdpWebTransport {
    /// 在网页端静默发送一轮文本并等待完整生成结束（不向客户端输出中间内容），返回模型回复全文。
    /// 供分段发送确认与新会话初始化握手预热复用。
    #[allow(clippy::too_many_arguments)]
    async fn send_silent_turn_and_collect(
        &self,
        plugin: &ProviderPlugin,
        session: &Arc<CdpSession>,
        root_frame_id: &str,
        isolated_ctx_id: i64,
        tab_secret: &str,
        tab_lock: &Arc<Mutex<Option<ActiveTabState>>>,
        turn_id: &str,
        text: &str,
        cancel: &CancellationToken,
        stage_label: &str,
    ) -> Result<String, TransportError> {
        let mut rx = session.subscribe();
        let _ = session.bring_to_front().await;

        let prep_js = format!(
            "window.__WB_ACTIVE_TURN_ID__ = {}; (function(){{ const ok = window.__wbFocusInput ? Boolean(window.__wbFocusInput()) : true; if (ok && typeof window.__wbClearInput === 'function') {{ try {{ window.__wbClearInput(); }} catch(_) {{}} }} return ok; }})();",
            serde_json::to_string(turn_id).unwrap()
        );
        let focused = match session.eval_in_context(None, &prep_js).await {
            Ok(v) => v,
            Err(e) => {
                if matches!(e, TransportError::StreamInterrupted(_)) {
                    *tab_lock.lock().await = None;
                }
                return Err(e);
            }
        };
        if focused == Value::Bool(false) {
            return Err(TransportError::Fatal(format!(
                "provider input.js failed to focus chat input during {stage_label}"
            )));
        }

        if let Err(e) = session.insert_text_and_enter(text).await {
            if matches!(e, TransportError::StreamInterrupted(_)) {
                *tab_lock.lock().await = None;
            }
            return Err(e);
        }
        self.ensure_submitted_fallback(plugin, session).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut expected_seq: u64 = 1;
        let mut collected = String::new();

        loop {
            let ev = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                    return Err(TransportError::Cancelled);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                    *tab_lock.lock().await = None;
                    return Err(TransportError::StreamInterrupted(format!(
                        "timeout waiting for {stage_label} response"
                    )));
                }
                recv = rx.recv() => match recv {
                    Ok(e) => e,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        return Err(TransportError::StreamInterrupted(format!(
                            "CDP event buffer lagged by {n} during {stage_label}"
                        )));
                    }
                    Err(_) => {
                        *tab_lock.lock().await = None;
                        return Err(TransportError::StreamInterrupted(format!(
                            "CDP event channel closed during {stage_label}"
                        )));
                    }
                }
            };

            if ev.method == "Page.frameNavigated" {
                if ev.params.pointer("/frame/id").and_then(Value::as_str) == Some(root_frame_id) {
                    *tab_lock.lock().await = None;
                    return Err(TransportError::StreamInterrupted(format!(
                        "main frame navigated during {stage_label}"
                    )));
                }
                continue;
            }
            if ev.method != "Runtime.bindingCalled"
                || ev.params.get("name").and_then(Value::as_str) != Some(BINDING_NAME)
                || ev.params.get("executionContextId").and_then(Value::as_i64)
                    != Some(isolated_ctx_id)
            {
                continue;
            }
            let Some(payload_str) = ev.params.get("payload").and_then(Value::as_str) else {
                continue;
            };
            let Ok(env) = serde_json::from_str::<BridgeEnvelope>(payload_str) else {
                continue;
            };
            if env.secret != tab_secret || env.turn_id != turn_id {
                continue;
            }
            if env.seq != expected_seq {
                return Err(TransportError::StreamGapDetected {
                    expected: expected_seq,
                    got: env.seq,
                });
            }
            expected_seq += 1;
            match env.kind.as_str() {
                "delta" | "text" => {
                    collected.push_str(&env.text);
                }
                "done" => {
                    return Ok(collected);
                }
                "stopped" => {
                    return Err(TransportError::Cancelled);
                }
                "rate_limited" => {
                    return Err(TransportError::RateLimited {
                        retry_after_secs: env.retry_after_secs.or(Some(60)),
                        message: env.error,
                    });
                }
                "human_check" => {
                    return Err(TransportError::HumanCheckRequired(env.error));
                }
                "error" => {
                    return Err(TransportError::StreamInterrupted(env.error));
                }
                _ => {}
            }
        }
    }
}

#[async_trait]
impl ModelTransport for CdpWebTransport {
    fn id(&self) -> &str {
        &self.id
    }

    async fn send(
        &self,
        req: CanonicalRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, TransportError> {
        let plugin = self.plugin.read().await.clone();
        let allow_tools = plugin.manifest.allow_tool_calling
            && plugin.manifest.tier != ProviderTier::Tier3DomFallback
            && !req.tools.is_empty()
            && !matches!(req.tool_choice, ToolChoice::None);

        let req_session_key = req
            .identity
            .explicit_route_key()
            .or_else(|| req.identity.session_id.clone());

        let (tab_lock, tab_init_ms) = self
            .ensure_tab(&plugin, req_session_key.as_deref())
            .await?;
        let (
            session,
            isolated_ctx_id,
            tab_secret,
            root_frame_id,
            mut prompt_text,
            nonce,
            prompt_opts,
            need_handshake,
        ) = {
            let mut guard = tab_lock.lock().await;
            let state = guard
                .as_mut()
                .ok_or_else(|| TransportError::Fatal("tab state missing".into()))?;

            let session_changed = state.seeded_msg_count > 0
                && req_session_key.is_some()
                && state.active_session_key.is_some()
                && req_session_key != state.active_session_key;

            if session_changed {
                info!(
                    provider = %plugin.manifest.id,
                    "Session ID changed; resetting web conversation for isolated context"
                );
                let clicked = state
                    .session
                    .eval_in_context(None, "Boolean(window.__wbNewChat && window.__wbNewChat())")
                    .await
                    .unwrap_or(Value::Bool(false));
                if clicked != Value::Bool(true) {
                    let sess = Arc::clone(&state.session);
                    let tid = state.target_id.clone();
                    sess.navigate(&plugin.manifest.home_url).await?;
                    *state = self.init_session_on_target(&plugin, tid, sess).await?;
                } else {
                    self.wait_new_chat_ready(&plugin, &state.session).await;
                    state.seeded_msg_count = 0;
                    state.handshake_done = false;
                    state.applied_web_model = None;
                    state.applied_reasoning_effort = None;
                    state.last_accumulated_tokens = 0;
                    state.nonce = generate_128bit_hex();
                }
            }
            if req_session_key.is_some() {
                state.active_session_key = req_session_key.clone();
            }

            // 按需切换网页版内的模型与思考强度（带标签页级缓存，避免每轮重复点击菜单）
            let desired_web_model = req
                .web_model
                .clone()
                .or_else(|| self.options.default_web_model.clone());
            let desired_effort = req
                .reasoning
                .effort
                .clone()
                .or_else(|| {
                    req.reasoning.enabled.map(|b| {
                        if b {
                            "high".to_string()
                        } else {
                            "none".to_string()
                        }
                    })
                })
                .or_else(|| self.options.default_reasoning_effort.clone());
            let desired_thinking = req.reasoning.enabled.or_else(|| {
                desired_effort
                    .as_deref()
                    .map(|e| !e.eq_ignore_ascii_case("none") && !e.eq_ignore_ascii_case("off"))
            });
            let need_switch = (desired_web_model.is_some()
                && desired_web_model != state.applied_web_model)
                || (desired_effort.is_some()
                    && desired_effort != state.applied_reasoning_effort);
            if need_switch {
                let payload = serde_json::json!({
                    "model": desired_web_model,
                    "effort": desired_effort,
                    "thinking": desired_thinking,
                });
                let js = format!(
                    "(async function() {{ if (typeof window.__wbConfigureModelAndEffort === 'function') {{ return await window.__wbConfigureModelAndEffort({}); }} return {{ ok: false, detail: 'not_supported' }}; }})()",
                    serde_json::to_string(&payload).unwrap()
                );
                match state.session.eval_in_context(None, &js).await {
                    Ok(v) => {
                        info!(
                            provider = %plugin.manifest.id,
                            desired_model = ?desired_web_model,
                            desired_effort = ?desired_effort,
                            result = %v,
                            "Applied web UI model/effort configuration"
                        );
                        if desired_web_model.is_some() {
                            state.applied_web_model = desired_web_model;
                        }
                        if desired_effort.is_some() {
                            state.applied_reasoning_effort = desired_effort;
                        }
                    }
                    Err(e) => {
                        warn!(
                            provider = %plugin.manifest.id,
                            error = %e,
                            "Best-effort web UI model/effort switch failed; continuing"
                        );
                    }
                }
            }

            let prompt_opts = PromptOptions {
                profile: self
                    .options
                    .prompt_profile_override
                    .or(plugin.manifest.capabilities.prompt_profile)
                    .unwrap_or_default(),
                custom_template: self
                    .options
                    .prompt_template_override
                    .clone()
                    .or_else(|| plugin.prompt_template.clone()),
            };
            let is_fresh_session =
                state.seeded_msg_count == 0 || req.messages.len() <= state.seeded_msg_count;
            let need_handshake = is_fresh_session
                && allow_tools
                && !state.handshake_done
                && self
                    .options
                    .init_handshake_override
                    .or(plugin.manifest.capabilities.init_handshake)
                    .unwrap_or(true);
            let text = if is_fresh_session {
                compile_full_prompt_with_options(&req, &state.nonce, &prompt_opts)
            } else {
                compile_delta_messages_with_options(
                    &req.messages[state.seeded_msg_count..],
                    &req.tools,
                    allow_tools,
                    req.parallel_tool_calls.unwrap_or(true),
                    &state.nonce,
                    &prompt_opts,
                )
            };
            (
                Arc::clone(&state.session),
                state.isolated_ctx_id,
                state.tab_secret.clone(),
                state.root_frame_id.clone(),
                text,
                state.nonce.clone(),
                prompt_opts,
                need_handshake,
            )
        };

        let mut parser = StreamingToolParser::with_policy(
            &nonce,
            &req.tools,
            req.parallel_tool_calls.unwrap_or(true),
            allow_tools,
            self.options.tool_parse_policy,
        )?;

        let turn_id = req.request_id.clone();
        let latest_instruction = extract_latest_turn_instruction(&req.messages);
        let compact_tools = if allow_tools && !req.tools.is_empty() {
            let max_tool_chars = (plugin.manifest.capabilities.max_turn_inline_chars / 2)
                .clamp(600, 2800);
            Some(compile_compact_tool_signatures(&req.tools, max_tool_chars))
        } else {
            None
        };
        // 新工具会话冷启动握手预热：先发系统规范+工具清单+虚拟校准块，等模型真实输出 1 轮 JSON 代码块，
        // 确认后将“桥接执行成功”与用户真实首轮问题合并发出，彻底固化工具调用 Loop。
        if need_handshake {
            let setup_prompt = compile_session_setup_with_handshake(&req, &nonce, &prompt_opts);
            let setup_delivery = plan_prompt_delivery_with_tools(
                &setup_prompt,
                "请输出 _wb_bridge_ping 校准 JSON 代码块",
                &plugin.manifest.capabilities,
                &format!("{turn_id}_hs"),
                Some(nonce.as_str()),
                compact_tools.as_deref(),
            );
            let setup_chunks_opt = match setup_delivery {
                DeliveryPlan::Inline(s) => Some(vec![s]),
                DeliveryPlan::Chunked(chunks) => Some(chunks),
                DeliveryPlan::Attachment { .. } | DeliveryPlan::ExceedsLimitNoAttachment { .. } => {
                    None
                }
            };
            if let Some(mut chunks) = setup_chunks_opt {
                let hs_final = chunks.pop().unwrap_or_default();
                let total_setup = chunks.len() + 1;
                info!(
                    provider = %plugin.manifest.id,
                    turn_id = %turn_id,
                    setup_chunks = total_setup,
                    "Running silent session-init handshake to prime tool-calling loop"
                );
                for (idx, chunk_text) in chunks.into_iter().enumerate() {
                    let c_tid = format!("{turn_id}_hsc{idx}");
                    let _ = self
                        .send_silent_turn_and_collect(
                            &plugin,
                            &session,
                            &root_frame_id,
                            isolated_ctx_id,
                            &tab_secret,
                            &tab_lock,
                            &c_tid,
                            &chunk_text,
                            &cancel,
                            &format!("handshake setup chunk {}/{total_setup}", idx + 1),
                        )
                        .await?;
                }
                let mut reply = self
                    .send_silent_turn_and_collect(
                        &plugin,
                        &session,
                        &root_frame_id,
                        isolated_ctx_id,
                        &tab_secret,
                        &tab_lock,
                        &format!("{turn_id}_hs0"),
                        &hs_final,
                        &cancel,
                        "session init handshake",
                    )
                    .await?;
                let mut hs_ok = response_has_handshake_block(&reply);
                let mut retries_used = 0usize;
                while !hs_ok && retries_used < self.options.handshake_max_retries {
                    retries_used += 1;
                    info!(
                        provider = %plugin.manifest.id,
                        turn_id = %turn_id,
                        retry = retries_used,
                        "Model did not emit JSON block on handshake; sending concise calibration nudge"
                    );
                    let nudge = compile_handshake_nudge(prompt_opts.profile);
                    reply = self
                        .send_silent_turn_and_collect(
                            &plugin,
                            &session,
                            &root_frame_id,
                            isolated_ctx_id,
                            &tab_secret,
                            &tab_lock,
                            &format!("{turn_id}_hsn{retries_used}"),
                            &nudge,
                            &cancel,
                            "session init handshake nudge",
                        )
                        .await?;
                    hs_ok = response_has_handshake_block(&reply);
                }
                if hs_ok {
                    info!(
                        provider = %plugin.manifest.id,
                        turn_id = %turn_id,
                        retries_used,
                        "Session init handshake succeeded; model locked into JSON tool-calling loop"
                    );
                } else {
                    warn!(
                        provider = %plugin.manifest.id,
                        turn_id = %turn_id,
                        retries_used,
                        "Session init handshake did not match JSON block after retries; proceeding gracefully"
                    );
                }
                if let Some(st) = tab_lock.lock().await.as_mut() {
                    st.handshake_done = true;
                }
                prompt_text =
                    compile_handshake_ack_with_messages(&req, &nonce, &prompt_opts, hs_ok);
            }
        }

        let delivery = plan_prompt_delivery_with_tools(
            &prompt_text,
            &latest_instruction,
            &plugin.manifest.capabilities,
            &turn_id,
            if allow_tools { Some(nonce.as_str()) } else { None },
            compact_tools.as_deref(),
        );

        let mut attach_ready_ms: Option<u64> = None;
        let (text_to_type, temp_attachment_path): (String, Option<PathBuf>) = match delivery {
            DeliveryPlan::Inline(text) => (text, None),
            DeliveryPlan::Chunked(mut chunks) => {
                let last_chunk = chunks.pop().unwrap_or_default();
                let total_chunks = chunks.len() + 1;
                if !chunks.is_empty() {
                    info!(
                        provider = %plugin.manifest.id,
                        turn_id = %turn_id,
                        total_chunks,
                        "Prompt exceeded max_turn_inline_chars; sending sequentially in chunks"
                    );
                }
                for (idx, chunk_text) in chunks.into_iter().enumerate() {
                    let chunk_turn_id = format!("{turn_id}_c{idx}");
                    let mut chunk_rx = session.subscribe();
                    let _ = session.bring_to_front().await;

                    let prep_chunk_js = format!(
                        "window.__WB_ACTIVE_TURN_ID__ = {}; (function(){{ const ok = window.__wbFocusInput ? Boolean(window.__wbFocusInput()) : true; if (ok && typeof window.__wbClearInput === 'function') {{ try {{ window.__wbClearInput(); }} catch(_) {{}} }} return ok; }})();",
                        serde_json::to_string(&chunk_turn_id).unwrap()
                    );
                    let focused = match session.eval_in_context(None, &prep_chunk_js).await {
                        Ok(v) => v,
                        Err(e) => {
                            if matches!(e, TransportError::StreamInterrupted(_)) {
                                *tab_lock.lock().await = None;
                            }
                            return Err(e);
                        }
                    };
                    if focused == Value::Bool(false) {
                        return Err(TransportError::Fatal(
                            "provider input.js failed to focus chat input during chunked delivery".into(),
                        ));
                    }

                    if let Err(e) = session.insert_text_and_enter(&chunk_text).await {
                        if matches!(e, TransportError::StreamInterrupted(_)) {
                            *tab_lock.lock().await = None;
                        }
                        return Err(e);
                    }
                    self.ensure_submitted_fallback(&plugin, &session).await;

                    // 等待当前分段确认收到后再发下一段（不向客户端输出中间确认）
                    let chunk_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                    let mut expected_chunk_seq: u64 = 1;
                    loop {
                        let ev = tokio::select! {
                            _ = cancel.cancelled() => {
                                let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                                return Err(TransportError::Cancelled);
                            }
                            _ = tokio::time::sleep_until(chunk_deadline) => {
                                let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                                *tab_lock.lock().await = None;
                                return Err(TransportError::StreamInterrupted(format!(
                                    "timeout waiting for chunk {}/{total_chunks} ack",
                                    idx + 1
                                )));
                            }
                            recv = chunk_rx.recv() => match recv {
                                Ok(e) => e,
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    return Err(TransportError::StreamInterrupted(format!(
                                        "CDP event buffer lagged by {n} during chunked delivery"
                                    )));
                                }
                                Err(_) => {
                                    *tab_lock.lock().await = None;
                                    return Err(TransportError::StreamInterrupted(
                                        "CDP event channel closed during chunked delivery".into(),
                                    ));
                                }
                            }
                        };

                        if ev.method == "Page.frameNavigated" {
                            if ev.params.pointer("/frame/id").and_then(Value::as_str) == Some(root_frame_id.as_str()) {
                                *tab_lock.lock().await = None;
                                return Err(TransportError::StreamInterrupted(
                                    "main frame navigated during chunked delivery".into(),
                                ));
                            }
                            continue;
                        }
                        if ev.method != "Runtime.bindingCalled"
                            || ev.params.get("name").and_then(Value::as_str) != Some(BINDING_NAME)
                            || ev.params.get("executionContextId").and_then(Value::as_i64) != Some(isolated_ctx_id)
                        {
                            continue;
                        }
                        let Some(payload_str) = ev.params.get("payload").and_then(Value::as_str) else {
                            continue;
                        };
                        let Ok(env) = serde_json::from_str::<BridgeEnvelope>(payload_str) else {
                            continue;
                        };
                        if env.secret != tab_secret || env.turn_id != chunk_turn_id {
                            continue;
                        }
                        if env.seq != expected_chunk_seq {
                            return Err(TransportError::StreamGapDetected {
                                expected: expected_chunk_seq,
                                got: env.seq,
                            });
                        }
                        expected_chunk_seq += 1;
                        match env.kind.as_str() {
                            "done" => {
                                debug!(
                                    provider = %plugin.manifest.id,
                                    turn_id = %turn_id,
                                    chunk = idx + 1,
                                    total_chunks,
                                    "Chunk acknowledged by web provider"
                                );
                                break;
                            }
                            "rate_limited" => {
                                return Err(TransportError::RateLimited {
                                    retry_after_secs: Some(30),
                                    message: env.error,
                                });
                            }
                            "human_check" => {
                                return Err(TransportError::HumanCheckRequired(env.error));
                            }
                            "error" => {
                                return Err(TransportError::StreamInterrupted(env.error));
                            }
                            _ => {}
                        }
                    }
                }
                (last_chunk, None)
            }
            DeliveryPlan::Attachment {
                attachment_filename,
                attachment_content,
                inline_prompt,
            } => {
                let attach_t0 = Instant::now();
                let final_content = if self.options.redact_attachment_secrets {
                    let (redacted, hits) = redact_secrets(&attachment_content);
                    if hits > 0 {
                        warn!(
                            provider = %plugin.manifest.id,
                            filename = %attachment_filename,
                            redacted_secrets = hits,
                            "Redacted potential secrets before uploading context attachment (note: remote platform may retain uploaded attachments)"
                        );
                    }
                    redacted
                } else {
                    attachment_content
                };

                let dir = std::env::temp_dir().join("webbridge_attachments");
                std::fs::create_dir_all(&dir).map_err(|e| {
                    TransportError::Fatal(format!("failed to create attachment temp dir: {e}"))
                })?;
                let file_path = dir.join(&attachment_filename);
                std::fs::write(&file_path, final_content.as_bytes()).map_err(|e| {
                    TransportError::Fatal(format!("failed to write context attachment: {e}"))
                })?;
                let raw_abs = std::fs::canonicalize(&file_path)
                    .unwrap_or_else(|_| file_path.clone())
                    .to_string_lossy()
                    .to_string();
                let abs_path = raw_abs
                    .strip_prefix(r"\\?\")
                    .map(str::to_string)
                    .unwrap_or(raw_abs);

                let selector = plugin.manifest.capabilities.file_input_selector_or_default();
                info!(
                    provider = %plugin.manifest.id,
                    filename = %attachment_filename,
                    chars = final_content.chars().count(),
                    "Prompt exceeded max_turn_inline_chars; uploading context as file attachment"
                );
                if let Err(e) = session.set_file_input_files(selector, &[abs_path]).await {
                    let _ = std::fs::remove_file(&file_path);
                    if matches!(e, TransportError::StreamInterrupted(_)) {
                        *tab_lock.lock().await = None;
                    }
                    return Err(e);
                }
                if let Err(e) = self
                    .wait_attachment_ready(&plugin, &session, &attachment_filename)
                    .await
                {
                    let _ = std::fs::remove_file(&file_path);
                    return Err(e);
                }
                attach_ready_ms = Some(attach_t0.elapsed().as_millis() as u64);
                (inline_prompt, Some(file_path))
            }
            DeliveryPlan::ExceedsLimitNoAttachment {
                prompt_chars,
                max_turn_inline_chars,
            } => {
                return Err(TransportError::ContextOverflow(format!(
                    "prompt length ({prompt_chars} chars) exceeds provider `{}` inline limit ({max_turn_inline_chars} chars) and attachment upload is unavailable",
                    plugin.manifest.id
                )));
            }
        };

        let mut cdp_rx = session.subscribe();
        let _ = session.bring_to_front().await;

        let prep_js = format!(
            "window.__WB_ACTIVE_TURN_ID__ = {}; (function(){{ const ok = window.__wbFocusInput ? Boolean(window.__wbFocusInput()) : true; if (ok && typeof window.__wbClearInput === 'function') {{ try {{ window.__wbClearInput(); }} catch(_) {{}} }} return ok; }})();",
            serde_json::to_string(&turn_id).unwrap()
        );
        let focused = match session.eval_in_context(None, &prep_js).await {
            Ok(v) => v,
            Err(e) => {
                if let Some(p) = temp_attachment_path {
                    let _ = std::fs::remove_file(p);
                }
                if matches!(e, TransportError::StreamInterrupted(_)) {
                    *tab_lock.lock().await = None;
                }
                return Err(e);
            }
        };
        if focused == Value::Bool(false) {
            if let Some(p) = temp_attachment_path {
                let _ = std::fs::remove_file(p);
            }
            return Err(TransportError::Fatal(
                "provider input.js failed to focus chat input".into(),
            ));
        }

        let submit_t0 = Instant::now();
        if let Err(e) = session.insert_text_and_enter(&text_to_type).await {
            if let Some(p) = temp_attachment_path {
                let _ = std::fs::remove_file(p);
            }
            if matches!(e, TransportError::StreamInterrupted(_)) {
                *tab_lock.lock().await = None;
            }
            return Err(e);
        }

        self.ensure_submitted_fallback(&plugin, &session).await;

        let prev_accumulated_tokens = tab_lock
            .lock()
            .await
            .as_ref()
            .map(|st| st.last_accumulated_tokens)
            .unwrap_or(0);
        let (tx, rx) = mpsc::channel::<Result<StreamEvent, TransportError>>(128);
        let msg_count_after = req.messages.len() + 1;
        let tab_lock_bg = Arc::clone(&tab_lock);
        let provider_id = plugin.manifest.id.clone();

        tokio::spawn(async move {
            const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
            let mut expected_seq: u64 = 1;
            let mut finished = false;
            let mut ttft_ms: Option<u64> = None;
            let mut reported_accumulated_tokens: Option<u64> = None;
            let mut reported_input_tokens: Option<u64> = None;
            let mut reported_output_tokens: Option<u64> = None;
            let idle_timer = tokio::time::sleep(STREAM_IDLE_TIMEOUT);
            tokio::pin!(idle_timer);

            loop {
                tokio::select! {
                    _ = &mut idle_timer => {
                        warn!(
                            provider = %provider_id,
                            turn_id = %turn_id,
                            ttft_ms = ?ttft_ms,
                            "Stream idle timeout (120s) reached; aborting stuck turn"
                        );
                        let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                        if ttft_ms.is_none() {
                            *tab_lock_bg.lock().await = None;
                        }
                        let _ = tx.send(Err(TransportError::StreamInterrupted(
                            "stream idle timeout (120s) waiting for provider response".into(),
                        ))).await;
                        break;
                    }
                    _ = cancel.cancelled() => {
                        let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                        let _ = tx.send(Err(TransportError::Cancelled)).await;
                        break;
                    }
                    ev = cdp_rx.recv() => {
                        let ev = match ev {
                            Ok(e) => e,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                let _ = tx.send(Err(TransportError::StreamInterrupted(format!("CDP event buffer lagged by {n}")))).await;
                                break;
                            }
                            Err(_) => {
                                *tab_lock_bg.lock().await = None;
                                let _ = tx.send(Err(TransportError::StreamInterrupted("CDP event channel closed".into()))).await;
                                break;
                            }
                        };

                        if ev.method == "Page.frameNavigated" {
                            if ev.params.pointer("/frame/id").and_then(Value::as_str) == Some(root_frame_id.as_str()) {
                                warn!("main frame navigated mid-turn; invalidating tab");
                                *tab_lock_bg.lock().await = None;
                                let _ = tx.send(Err(TransportError::StreamInterrupted("main frame navigated mid-turn".into()))).await;
                                break;
                            }
                            continue;
                        }

                        if ev.method != "Runtime.bindingCalled" {
                            continue;
                        }
                        if ev.params.get("name").and_then(Value::as_str) != Some(BINDING_NAME) {
                            continue;
                        }
                        if ev.params.get("executionContextId").and_then(Value::as_i64) != Some(isolated_ctx_id) {
                            warn!("dropped binding call from non-main executionContextId");
                            continue;
                        }
                        let Some(payload_str) = ev.params.get("payload").and_then(Value::as_str) else {
                            continue;
                        };
                        let Ok(env) = serde_json::from_str::<BridgeEnvelope>(payload_str) else {
                            continue;
                        };
                        if env.secret != tab_secret || env.turn_id != turn_id {
                            continue;
                        }

                        if env.seq != expected_seq {
                            let _ = tx.send(Err(TransportError::StreamGapDetected {
                                expected: expected_seq,
                                got: env.seq,
                            })).await;
                            break;
                        }
                        expected_seq += 1;
                        idle_timer
                            .as_mut()
                            .reset(tokio::time::Instant::now() + STREAM_IDLE_TIMEOUT);

                        match env.kind.as_str() {
                            "debug_sse" => {
                                debug!(provider = %provider_id, turn_id = %turn_id, sample = %env.text, "Unrecognized SSE payload sample");
                            }
                            "thinking" => {
                                if ttft_ms.is_none() && !env.text.is_empty() {
                                    ttft_ms = Some(submit_t0.elapsed().as_millis() as u64);
                                }
                                if !env.text.is_empty() && tx.send(Ok(StreamEvent::ThinkingDelta(env.text))).await.is_err() {
                                    break;
                                }
                            }
                            "text" => {
                                if ttft_ms.is_none() && !env.text.is_empty() {
                                    ttft_ms = Some(submit_t0.elapsed().as_millis() as u64);
                                }
                                match parser.push(&env.text) {
                                    Ok(out_events) => {
                                        for oe in out_events {
                                            if tx.send(Ok(oe)).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let _ = tx.send(Err(err)).await;
                                        break;
                                    }
                                }
                            }
                            "usage" => {
                                if let Some(acc) = env.accumulated_tokens {
                                    reported_accumulated_tokens = Some(acc);
                                }
                                if let Some(inp) = env.input_tokens {
                                    reported_input_tokens = Some(inp);
                                }
                                if let Some(out) = env.output_tokens {
                                    reported_output_tokens = Some(out);
                                }
                            }
                            "stopped" => {
                                if let Ok(tail) = parser.finish() {
                                    for oe in tail {
                                        let _ = tx.send(Ok(oe)).await;
                                    }
                                }
                                let _ = tx.send(Ok(StreamEvent::Done {
                                    stop_reason: StopReason::Cancelled,
                                })).await;
                                break;
                            }
                            "done" => {
                                match parser.finish() {
                                    Ok(tail) => {
                                        for oe in tail {
                                            let _ = tx.send(Ok(oe)).await;
                                        }
                                        let stop_reason = if parser.tool_call_count() > 0 {
                                            StopReason::ToolUse
                                        } else {
                                            StopReason::EndTurn
                                        };
                                        let approx_in = (prompt_text.len() / 4) as u64;
                                        let usage_ev = if reported_input_tokens.is_some() || reported_output_tokens.is_some() {
                                            StreamEvent::Usage {
                                                input_tokens: reported_input_tokens.unwrap_or(approx_in),
                                                output_tokens: reported_output_tokens.unwrap_or(0),
                                                accuracy: TokenAccuracy::RuntimeReported,
                                            }
                                        } else if let Some(acc) = reported_accumulated_tokens {
                                            let turn_delta = acc.saturating_sub(prev_accumulated_tokens);
                                            let in_tok = approx_in.min(turn_delta);
                                            let out_tok = turn_delta.saturating_sub(in_tok);
                                            StreamEvent::Usage {
                                                input_tokens: in_tok,
                                                output_tokens: out_tok,
                                                accuracy: TokenAccuracy::RuntimeReported,
                                            }
                                        } else {
                                            StreamEvent::Usage {
                                                input_tokens: approx_in,
                                                output_tokens: 0,
                                                accuracy: TokenAccuracy::LocalApproximate,
                                            }
                                        };
                                        let _ = tx.send(Ok(usage_ev)).await;
                                        let _ = tx.send(Ok(StreamEvent::Done { stop_reason })).await;
                                        finished = true;
                                    }
                                    Err(err) => {
                                        let _ = tx.send(Err(err)).await;
                                    }
                                }
                                break;
                            }
                            "rate_limited" => {
                                let _ = tx.send(Err(TransportError::RateLimited {
                                    retry_after_secs: env.retry_after_secs.or(Some(60)),
                                    message: env.error,
                                })).await;
                                break;
                            }
                            "human_check" => {
                                let _ = tx.send(Err(TransportError::HumanCheckRequired(env.error))).await;
                                break;
                            }
                            "error" => {
                                let _ = tx.send(Err(TransportError::StreamInterrupted(env.error))).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }

            let total_ms = submit_t0.elapsed().as_millis() as u64;
            info!(
                provider = %provider_id,
                turn_id = %turn_id,
                tab_init_ms,
                attach_ready_ms = ?attach_ready_ms,
                ttft_ms = ?ttft_ms,
                total_ms,
                finished,
                "WebBridge turn timing summary"
            );

            if let Some(p) = temp_attachment_path {
                let _ = std::fs::remove_file(p);
            }

            if finished {
                if let Some(st) = tab_lock_bg.lock().await.as_mut() {
                    st.seeded_msg_count = msg_count_after;
                    if let Some(acc) = reported_accumulated_tokens {
                        st.last_accumulated_tokens = acc;
                    }
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}
