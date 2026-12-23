use crate::{
    auxiliary::{detect_title_generation_request, generate_local_title},
    capture_golden_fixture, check_auth_and_origin, extract_identity,
    replay::ManagedTurn,
    AppState,
};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures_core::Stream;
use futures_util::StreamExt;
use gateway_session::TurnAuditRecord;
use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, DisconnectPolicy, IngressProtocol,
    ProtocolExtensions, ReasoningConfig, ResponseFormat, Role, SamplingParams, StopReason,
    StreamEvent, SystemBlock, ToolChoice, ToolDef, ToolResultBlock, TransportError,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct ChatCompletionsRequest {
    model: String,
    messages: Vec<Value>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    stream_options: Option<Value>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    max_completion_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    stop: Option<Value>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    prompt_cache_key: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    enable_thinking: Option<bool>,
}

pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_body): Json<Value>,
) -> Response {
    let token_scope = match check_auth_and_origin(&headers, &state.config) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let request_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    capture_golden_fixture(&state.config.capture_dir, &request_id, &headers, &raw_body);

    let parsed: ChatCompletionsRequest = match serde_json::from_value(raw_body.clone()) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "message": format!("invalid chat completions body: {e}")
                    }
                })),
            )
                .into_response();
        }
    };

    let include_usage = parsed
        .stream_options
        .as_ref()
        .and_then(|v| v.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let idempotency_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let identity = extract_identity(
        &headers,
        &token_scope,
        parsed.user.as_deref(),
        parsed.prompt_cache_key.as_deref(),
        None,
    );

    let mut canonical = match build_canonical(&request_id, idempotency_key.clone(), identity, &parsed, raw_body) {
        Ok(c) => c,
        Err(e) => return error_to_http_response(&e),
    };

    // 后台标题生成/摘要辅助请求：绝不进入浏览器标签页，避免污染主会话上下文
    if detect_title_generation_request(&canonical) {
        let title = generate_local_title(&canonical);
        info!(
            request_id = %request_id,
            model = %parsed.model,
            title = %title,
            "Short-circuited background title generation request locally"
        );
        return build_local_short_circuit_response(
            request_id,
            parsed.model,
            title,
            parsed.stream,
            include_usage,
        );
    }

    let transport = crate::resolve_transport_for_request(&state, &mut canonical);

    let Some(transport) = transport else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "type": "not_found_error",
                    "message": format!("model `{}` not configured", canonical.model)
                }
            })),
        )
            .into_response();
    };

    let turn_key = idempotency_key.map(|k| format!("idem:{token_scope}:{k}"));
    let managed = if let Some(ref k) = turn_key {
        if let Some(existing) = state.turns.find_reusable(k).await {
            existing
        } else {
            match start_new_turn(&state, transport, canonical, turn_key).await {
                Ok(t) => t,
                Err(e) => return error_to_http_response(&e),
            }
        }
    } else {
        match start_new_turn(&state, transport, canonical, None).await {
            Ok(t) => t,
            Err(e) => return error_to_http_response(&e),
        }
    };

    let model_name = parsed.model.clone();
    if parsed.stream {
        stream_chat_sse(state, managed, model_name, include_usage).await
    } else {
        collect_non_streaming(managed, model_name).await
    }
}

fn build_local_short_circuit_response(
    request_id: String,
    model: String,
    content: String,
    stream: bool,
    include_usage: bool,
) -> Response {
    let created = unix_now();
    if !stream {
        return Json(json!({
            "id": request_id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": content
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 0,
                "completion_tokens": content.chars().count(),
                "total_tokens": content.chars().count()
            }
        }))
        .into_response();
    }

    let (tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(8);
    tokio::spawn(async move {
        let init_chunk = json!({
            "id": request_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "" },
                "finish_reason": null
            }]
        });
        let _ = tx.send(Ok(Event::default().data(init_chunk.to_string()))).await;

        let text_chunk = json!({
            "id": request_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "content": content },
                "finish_reason": null
            }]
        });
        let _ = tx.send(Ok(Event::default().data(text_chunk.to_string()))).await;

        let fin_chunk = json!({
            "id": request_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        });
        let _ = tx.send(Ok(Event::default().data(fin_chunk.to_string()))).await;

        if include_usage {
            let ct = content.chars().count();
            let usage_chunk = json!({
                "id": request_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [],
                "usage": {
                    "prompt_tokens": 0,
                    "completion_tokens": ct,
                    "total_tokens": ct
                }
            });
            let _ = tx.send(Ok(Event::default().data(usage_chunk.to_string()))).await;
        }
        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
    });

    let stream: Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(ReceiverStream::new(out_rx));
    Sse::new(stream).into_response()
}

async fn start_new_turn(
    state: &AppState,
    transport: Arc<dyn gateway_core::ModelTransport>,
    canonical: CanonicalRequest,
    turn_key: Option<String>,
) -> Result<Arc<ManagedTurn>, TransportError> {
    let req_id = canonical.request_id.clone();
    let idempotency_key = canonical.idempotency_key.clone();
    let session_id = canonical.identity.session_id.clone();
    let provider_key = transport.id().to_string();

    let permit = state.scheduler.acquire(&provider_key).await?;
    let cancel = CancellationToken::new();
    let mut upstream = match transport.send(canonical, cancel.clone()).await {
        Ok(s) => s,
        Err(e) => {
            state.scheduler.record_error(&provider_key, &e).await;
            return Err(e);
        }
    };

    let scheduler = Arc::clone(&state.scheduler);
    let store = state.store.clone();
    let audit_req_id = req_id.clone();
    let (tx, rx) = mpsc::channel(64);

    tokio::spawn(async move {
        let _permit = permit;
        let started = std::time::Instant::now();
        let mut ttft_ms: Option<i64> = None;
        let mut input_tokens: Option<i64> = None;
        let mut output_tokens: Option<i64> = None;
        let mut tool_call_count: i64 = 0;
        let mut end_state = "completed".to_string();
        let mut err_code: Option<String> = None;
        let mut err_summary: Option<String> = None;
        let mut recorded = false;

        while let Some(item) = upstream.next().await {
            match &item {
                Ok(StreamEvent::TextDelta(_)) | Ok(StreamEvent::ThinkingDelta(_)) => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as i64);
                    }
                }
                Ok(StreamEvent::ToolCallStart { .. }) => {
                    tool_call_count += 1;
                }
                Ok(StreamEvent::Usage {
                    input_tokens: pt,
                    output_tokens: ct,
                    ..
                }) => {
                    input_tokens = Some(*pt as i64);
                    output_tokens = Some(*ct as i64);
                }
                Ok(StreamEvent::Done { stop_reason }) => {
                    if matches!(stop_reason, StopReason::Cancelled) {
                        end_state = "cancelled".into();
                    }
                    scheduler.record_success(&provider_key).await;
                    recorded = true;
                }
                Err(e) => {
                    let (_, code) = e.http_status_and_openai_type();
                    end_state = "failed".into();
                    err_code = Some(code.to_string());
                    err_summary = Some(e.to_string());
                    scheduler.record_error(&provider_key, e).await;
                    recorded = true;
                }
                _ => {}
            }
            if tx.send(item).await.is_err() {
                break;
            }
        }

        if !recorded {
            scheduler.record_success(&provider_key).await;
        }
        if let Some(st) = store {
            let _ = st.record_turn_audit(&TurnAuditRecord {
                request_id: audit_req_id,
                idempotency_key,
                session_id,
                tab_id: None,
                protocol: "openai_chat".into(),
                route_target: provider_key,
                diff_kind: None,
                token_accuracy: "local_approximate".into(),
                input_tokens,
                output_tokens,
                attach_count: 0,
                tool_call_count,
                degraded_features: None,
                ttft_ms,
                total_ms: Some(started.elapsed().as_millis() as i64),
                lifecycle_end_state: end_state,
                error_code: err_code,
                error_summary: err_summary,
            });
        }
    });

    let managed = ManagedTurn::spawn(
        req_id,
        turn_key,
        Box::pin(ReceiverStream::new(rx)),
        cancel,
        state.config.max_replay_buffer_bytes,
    );
    state.turns.register(Arc::clone(&managed)).await;
    Ok(managed)
}

async fn stream_chat_sse(
    state: AppState,
    managed: Arc<ManagedTurn>,
    model: String,
    include_usage: bool,
) -> Response {
    let (replay, mut rx, already_done) = managed.subscribe().await;
    let req_id = managed.request_id.clone();
    let created = unix_now();
    let grace = match state.config.disconnect_policy {
        DisconnectPolicy::GraceWindow => state.config.reconnect_grace,
        DisconnectPolicy::ImmediateAbort => Duration::from_millis(500),
    };

    let (tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(128);
    let managed_drop = Arc::clone(&managed);

    tokio::spawn(async move {
        let mut last_seq: u64 = 0;

        // 首包立即发 role: assistant 空 delta，避免长思考触发客户端 headerTimeout
        let init_chunk = json!({
            "id": req_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "" },
                "finish_reason": null
            }]
        });
        if tx
            .send(Ok(Event::default().data(init_chunk.to_string())))
            .await
            .is_err()
        {
            managed_drop.on_client_disconnect(grace).await;
            return;
        }

        let mut last_usage: Option<(u64, u64)> = None;
        let mut saw_terminal = false;

        for ev in replay {
            last_seq = ev.seq;
            if !emit_sse_item(&tx, &req_id, created, &model, include_usage, &mut last_usage, ev.item).await {
                managed_drop.on_client_disconnect(grace).await;
                return;
            }
            if already_done {
                saw_terminal = true;
            }
        }

        if !saw_terminal {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if ev.seq <= last_seq {
                            continue;
                        }
                        last_seq = ev.seq;
                        let is_term = matches!(ev.item, Ok(StreamEvent::Done { .. }) | Err(_));
                        if !emit_sse_item(
                            &tx,
                            &req_id,
                            created,
                            &model,
                            include_usage,
                            &mut last_usage,
                            ev.item,
                        )
                        .await
                        {
                            managed_drop.on_client_disconnect(grace).await;
                            return;
                        }
                        if is_term {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let err_chunk = json!({
                            "error": {
                                "type": "server_error",
                                "message": "replay stream lagged behind"
                            }
                        });
                        let _ = tx.send(Ok(Event::default().data(err_chunk.to_string()))).await;
                        break;
                    }
                }
            }
        }
    });

    let stream: Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(ReceiverStream::new(out_rx));

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(state.config.sse_heartbeat)
                .text("keep-alive"),
        )
        .into_response()
}

async fn emit_sse_item(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    req_id: &str,
    created: u64,
    model: &str,
    include_usage: bool,
    last_usage: &mut Option<(u64, u64)>,
    item: Result<StreamEvent, TransportError>,
) -> bool {
    match item {
        Ok(StreamEvent::ThinkingDelta(text)) => {
            let chunk = json!({
                "id": req_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": { "reasoning_content": text },
                    "finish_reason": null
                }]
            });
            tx.send(Ok(Event::default().data(chunk.to_string()))).await.is_ok()
        }
        Ok(StreamEvent::TextDelta(text)) => {
            let chunk = json!({
                "id": req_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": { "content": text },
                    "finish_reason": null
                }]
            });
            tx.send(Ok(Event::default().data(chunk.to_string()))).await.is_ok()
        }
        Ok(StreamEvent::ToolCallStart { index, id, name }) => {
            let chunk = json!({
                "id": req_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": index,
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": "" }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            tx.send(Ok(Event::default().data(chunk.to_string()))).await.is_ok()
        }
        Ok(StreamEvent::ToolCallArgsDelta { index, delta }) => {
            let chunk = json!({
                "id": req_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": index,
                            "function": { "arguments": delta }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            tx.send(Ok(Event::default().data(chunk.to_string()))).await.is_ok()
        }
        Ok(StreamEvent::ToolCallEnd { .. }) => true,
        Ok(StreamEvent::Usage {
            input_tokens,
            output_tokens,
            ..
        }) => {
            *last_usage = Some((input_tokens, output_tokens));
            true
        }
        Ok(StreamEvent::Done { stop_reason }) => {
            let reason = match stop_reason {
                StopReason::ToolUse => "tool_calls",
                StopReason::MaxTokens => "length",
                StopReason::EndTurn | StopReason::Cancelled => "stop",
            };
            let fin = json!({
                "id": req_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": reason
                }]
            });
            if tx.send(Ok(Event::default().data(fin.to_string()))).await.is_err() {
                return false;
            }
            if include_usage {
                let (pt, ct) = last_usage.unwrap_or((0, 0));
                let usage_chunk = json!({
                    "id": req_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [],
                    "usage": {
                        "prompt_tokens": pt,
                        "completion_tokens": ct,
                        "total_tokens": pt + ct
                    }
                });
                if tx.send(Ok(Event::default().data(usage_chunk.to_string()))).await.is_err() {
                    return false;
                }
            }
            tx.send(Ok(Event::default().data("[DONE]"))).await.is_ok()
        }
        Err(err) => {
            // HTTP 200 SSE 已发出后的流内错误事件（不伪造正常 finish_reason: stop）
            let (_, err_type) = err.http_status_and_openai_type();
            let err_chunk = json!({
                "error": {
                    "type": err_type,
                    "message": err.to_string()
                }
            });
            let _ = tx.send(Ok(Event::default().data(err_chunk.to_string()))).await;
            true
        }
    }
}

async fn collect_non_streaming(managed: Arc<ManagedTurn>, model: String) -> Response {
    let (replay, mut rx, already_done) = managed.subscribe().await;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<(String, String, String)> = Vec::new();
    let mut finish_reason = "stop";
    let mut last_seq = 0;

    let mut apply = |item: Result<StreamEvent, TransportError>| -> Result<bool, TransportError> {
        match item? {
            StreamEvent::TextDelta(t) => content.push_str(&t),
            StreamEvent::ThinkingDelta(t) => reasoning.push_str(&t),
            StreamEvent::ToolCallStart { id, name, .. } => {
                tool_calls.push((id, name, String::new()));
            }
            StreamEvent::ToolCallArgsDelta { index, delta } => {
                if let Some(entry) = tool_calls.get_mut(index) {
                    entry.2.push_str(&delta);
                }
            }
            StreamEvent::Done { stop_reason } => {
                finish_reason = match stop_reason {
                    StopReason::ToolUse => "tool_calls",
                    StopReason::MaxTokens => "length",
                    _ => "stop",
                };
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    };

    for ev in replay {
        last_seq = ev.seq;
        match apply(ev.item) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => return error_to_http_response(&e),
        }
    }

    if !already_done {
        while let Ok(ev) = rx.recv().await {
            if ev.seq <= last_seq {
                continue;
            }
            last_seq = ev.seq;
            match apply(ev.item) {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => return error_to_http_response(&e),
            }
        }
    }

    let mut msg = json!({
        "role": "assistant",
        "content": if content.is_empty() && !tool_calls.is_empty() { Value::Null } else { Value::String(content) }
    });
    if !reasoning.is_empty() {
        msg["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        msg["tool_calls"] = Value::Array(
            tool_calls
                .into_iter()
                .map(|(id, name, args)| {
                    json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": args }
                    })
                })
                .collect(),
        );
    }

    Json(json!({
        "id": managed.request_id,
        "object": "chat.completion",
        "created": unix_now(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": msg,
            "finish_reason": finish_reason
        }]
    }))
    .into_response()
}

fn build_canonical(
    request_id: &str,
    idempotency_key: Option<String>,
    identity: gateway_core::RequestIdentity,
    req: &ChatCompletionsRequest,
    raw_body: Value,
) -> Result<CanonicalRequest, TransportError> {
    let mut system_blocks = Vec::new();
    let mut messages = Vec::new();

    for m in &req.messages {
        let role_str = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role_str {
            "system" => {
                if let Some(txt) = extract_text_content(m.get("content")) {
                    system_blocks.push(SystemBlock {
                        text: txt,
                        cache_control: None,
                    });
                }
            }
            "developer" => {
                let mut parts = Vec::new();
                if let Some(txt) = extract_text_content(m.get("content")) {
                    parts.push(ContentPart::Text {
                        text: txt,
                        citations: Vec::new(),
                    });
                }
                messages.push(CanonicalMessage {
                    role: Role::Developer,
                    parts,
                    item_meta: None,
                });
            }
            "user" => {
                let parts = parse_openai_content_parts(m.get("content"));
                messages.push(CanonicalMessage {
                    role: Role::User,
                    parts,
                    item_meta: None,
                });
            }
            "assistant" => {
                let mut parts = parse_openai_content_parts(m.get("content"));
                if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let id = tc.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args = tc
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string();
                        parts.push(ContentPart::ToolCall {
                            id,
                            name,
                            arguments_raw: args,
                            raw_text_mode: false,
                        });
                    }
                }
                messages.push(CanonicalMessage {
                    role: Role::Assistant,
                    parts,
                    item_meta: None,
                });
            }
            "tool" => {
                let call_id = m
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = m.get("name").and_then(Value::as_str).map(ToString::to_string);
                let text = extract_text_content(m.get("content")).unwrap_or_default();
                messages.push(CanonicalMessage {
                    role: Role::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id,
                        name,
                        content_blocks: vec![ToolResultBlock::Text { text }],
                        is_error: false,
                    }],
                    item_meta: None,
                });
            }
            _ => {
                messages.push(CanonicalMessage {
                    role: Role::User,
                    parts: vec![ContentPart::Opaque {
                        protocol: IngressProtocol::OpenAiChat,
                        raw: m.clone(),
                    }],
                    item_meta: None,
                });
            }
        }
    }

    let mut tools = Vec::new();
    for t in &req.tools {
        if let Some(func) = t.get("function") {
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let description = func
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let input_schema = func
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));
            if !name.is_empty() {
                tools.push(ToolDef {
                    name,
                    description,
                    input_schema,
                    raw_text_mode: false,
                });
            }
        }
    }

    let tool_choice = match &req.tool_choice {
        Some(Value::String(s)) if s == "none" => ToolChoice::None,
        Some(Value::String(s)) if s == "required" => ToolChoice::Required,
        Some(obj @ Value::Object(_)) => obj
            .pointer("/function/name")
            .and_then(Value::as_str)
            .map(|n| ToolChoice::Named { name: n.to_string() })
            .unwrap_or(ToolChoice::Auto),
        _ => ToolChoice::Auto,
    };

    let stop_sequences = match &req.stop {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    };

    Ok(CanonicalRequest {
        request_id: request_id.to_string(),
        idempotency_key,
        identity,
        protocol: IngressProtocol::OpenAiChat,
        model: req.model.clone(),
        web_model: None,
        stream: req.stream,
        system_blocks,
        messages,
        tools,
        tool_choice,
        parallel_tool_calls: req.parallel_tool_calls,
        response_format: ResponseFormat::Text,
        sampling: SamplingParams {
            max_tokens: req.max_completion_tokens.or(req.max_tokens),
            temperature: req.temperature,
            top_p: req.top_p,
            stop_sequences,
        },
        reasoning: {
            let norm_effort = req
                .reasoning_effort
                .as_deref()
                .map(gateway_core::normalize_reasoning_effort);
            let enabled = norm_effort
                .as_deref()
                .map(|e| e != "none")
                .or(req.enable_thinking);
            let effort = norm_effort.or_else(|| {
                req.enable_thinking
                    .map(|b| if b { "high".to_string() } else { "none".to_string() })
            });
            ReasoningConfig {
                enabled,
                effort,
                budget_tokens: None,
            }
        },
        extensions: ProtocolExtensions::default(),
        raw_body_passthrough: Some(raw_body),
    })
}

fn extract_text_content(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let mut out = String::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn parse_openai_content_parts(val: Option<&Value>) -> Vec<ContentPart> {
    let Some(v) = val else {
        return Vec::new();
    };
    match v {
        Value::String(s) => vec![ContentPart::Text {
            text: s.clone(),
            citations: Vec::new(),
        }],
        Value::Array(arr) => arr
            .iter()
            .map(|item| {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "text" {
                    ContentPart::Text {
                        text: item
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        citations: Vec::new(),
                    }
                } else if kind == "image_url" {
                    let url = item
                        .pointer("/image_url/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let detail = item
                        .pointer("/image_url/detail")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    ContentPart::ImageUrl { url, detail }
                } else {
                    ContentPart::Opaque {
                        protocol: IngressProtocol::OpenAiChat,
                        raw: item.clone(),
                    }
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn error_to_http_response(err: &TransportError) -> Response {
    let (status_code, err_type) = err.http_status_and_openai_type();
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let retry = if err.should_retry_header() { "true" } else { "false" };
    (
        status,
        [("x-should-retry", retry)],
        Json(json!({
            "error": {
                "type": err_type,
                "message": err.to_string()
            }
        })),
    )
        .into_response()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, replay::TurnManager, IngressConfig};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
        use gateway_core::{EventStream, ModelTransport, TokenAccuracy};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    struct DummyTransport {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ModelTransport for DummyTransport {
        fn id(&self) -> &str {
            "dummy"
        }

        async fn send(
            &self,
            _req: CanonicalRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                let _ = tx.send(Ok(StreamEvent::TextDelta("Checking file...".into()))).await;
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallStart {
                        index: 0,
                        id: "call_1".into(),
                        name: "read_file".into(),
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::ToolCallArgsDelta {
                        index: 0,
                        delta: "{\"path\":\"Cargo.toml\"}".into(),
                    }))
                    .await;
                let _ = tx.send(Ok(StreamEvent::ToolCallEnd { index: 0 })).await;
                let _ = tx
                    .send(Ok(StreamEvent::Usage {
                        input_tokens: 12,
                        output_tokens: 8,
                        accuracy: TokenAccuracy::LocalApproximate,
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }))
                    .await;
            });
            Ok(Box::pin(ReceiverStream::new(rx)))
        }
    }

    #[tokio::test]
    async fn single_flight_idempotency_replays_without_calling_upstream_twice() {
        let dummy = Arc::new(DummyTransport {
            calls: AtomicUsize::new(0),
        });
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert("web/mock".into(), dummy.clone());

        let state = AppState {
            config: IngressConfig {
                expected_bearer_token: Some("secret".into()),
                ..Default::default()
            },
            transports: Arc::new(transports),
            default_model: "web/mock".into(),
            turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            scheduler: Arc::new(gateway_scheduler::StabilityScheduler::new(Default::default())),
            store: None,
            reloader: None,
        };
        let app = build_router(state);

        let body_json = json!({
            "model": "web/mock",
            "stream": false,
            "messages": [{"role": "user", "content": "read Cargo.toml"}]
        })
        .to_string();

        for _ in 0..2 {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer secret")
                .header("idempotency-key", "retry-1")
                .header("x-opencode-session-id", "ses_abc")
                .body(Body::from(body_json.clone()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        assert_eq!(dummy.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn background_title_request_short_circuits_without_touching_transport() {
        let dummy = Arc::new(DummyTransport {
            calls: AtomicUsize::new(0),
        });
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert("web/mock".into(), dummy.clone());

        let state = AppState {
            config: IngressConfig::default(),
            transports: Arc::new(transports),
            default_model: "web/mock".into(),
            turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            scheduler: Arc::new(gateway_scheduler::StabilityScheduler::new(Default::default())),
            store: None,
            reloader: None,
        };
        let app = build_router(state);

        // 1) 非流式标题请求
        let body_non_stream = json!({
            "model": "web/mock",
            "stream": false,
            "messages": [
                {"role": "system", "content": "You are a title generator. Generate a concise title <= 50 characters."},
                {"role": "user", "content": "帮我修复 DeepSeek XHR 拦截问题"}
            ]
        })
        .to_string();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(body_non_stream))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = collect_body_bytes(resp.into_body()).await;
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        let title = val.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap();
        assert!(title.contains("DeepSeek"));

        // 2) 流式标题请求
        let body_stream = json!({
            "model": "web/mock",
            "stream": true,
            "messages": [
                {"role": "system", "content": "Generate a short thread title (<= 50 characters)."},
                {"role": "user", "content": "Add Yuanbao adapter"}
            ]
        })
        .to_string();
        let req2 = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(body_stream))
            .unwrap();
        let resp2 = app.clone().oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let sse_text = String::from_utf8(collect_body_bytes(resp2.into_body()).await).unwrap();
        assert!(sse_text.contains("Add Yuanbao adapter"));
        assert!(sse_text.contains("[DONE]"));

        // 两次标题请求均未触发浏览器 Transport
        assert_eq!(dummy.calls.load(Ordering::SeqCst), 0);
    }

    async fn collect_body_bytes(body: Body) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            if let Ok(b) = chunk {
                out.extend_from_slice(&b);
            }
        }
        out
    }

    #[tokio::test]
    async fn rejects_cross_origin_requests() {
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert(
            "web/mock".into(),
            Arc::new(DummyTransport {
                calls: AtomicUsize::new(0),
            }),
        );
        let state = AppState {
            config: IngressConfig::default(),
            transports: Arc::new(transports),
            default_model: "web/mock".into(),
            turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            scheduler: Arc::new(gateway_scheduler::StabilityScheduler::new(Default::default())),
            store: None,
            reloader: None,
        };
        let app = build_router(state);

        let req = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
