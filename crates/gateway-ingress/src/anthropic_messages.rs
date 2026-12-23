use crate::{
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
use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, IngressProtocol, ProtocolExtensions,
    ReasoningConfig, ResponseFormat, Role, SamplingParams, StopReason, StreamEvent, SystemBlock,
    ToolChoice, ToolDef, ToolResultBlock, TransportError,
};
use gateway_session::TurnAuditRecord;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct AnthropicMessagesRequest {
    model: String,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    system: Option<Value>,
    #[serde(default)]
    messages: Vec<Value>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    stop_sequences: Vec<String>,
    #[serde(default)]
    thinking: Option<Value>,
    #[serde(default)]
    metadata: Option<Value>,
}

/// Phase 5: Anthropic Messages API (`POST /v1/messages`) for Claude Code
pub async fn create_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_body): Json<Value>,
) -> Response {
    let token_scope = match check_auth_and_origin(&headers, &state.config) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let msg_id = format!("msg_{}", Uuid::new_v4().simple());
    capture_golden_fixture(&state.config.capture_dir, &msg_id, &headers, &raw_body);

    let parsed: AnthropicMessagesRequest = match serde_json::from_value(raw_body.clone()) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                [("x-should-retry", "false")],
                Json(json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": format!("invalid anthropic messages body: {e}")
                    }
                })),
            )
                .into_response();
        }
    };

    let body_user = parsed
        .metadata
        .as_ref()
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str);

    let identity = extract_identity(&headers, &token_scope, body_user, None, None);
    let mut canonical = match build_canonical_from_anthropic(&msg_id, identity, &headers, &parsed, raw_body) {
        Ok(c) => c,
        Err(e) => return error_to_anthropic_http(&e),
    };

    let transport = crate::resolve_transport_for_request(&state, &mut canonical);
    let Some(transport) = transport else {
        return (
            StatusCode::NOT_FOUND,
            [("x-should-retry", "false")],
            Json(json!({
                "type": "error",
                "error": {
                    "type": "not_found_error",
                    "message": format!("model `{}` not configured", canonical.model)
                }
            })),
        )
            .into_response();
    };

    let provider_key = transport.id().to_string();
    let permit = match state.scheduler.acquire(&provider_key).await {
        Ok(p) => p,
        Err(e) => return error_to_anthropic_http(&e),
    };

    let cancel = CancellationToken::new();
    let upstream = match transport.send(canonical.clone(), cancel.clone()).await {
        Ok(s) => s,
        Err(e) => {
            state.scheduler.record_error(&provider_key, &e).await;
            return error_to_anthropic_http(&e);
        }
    };

    let managed = ManagedTurn::spawn(
        msg_id.clone(),
        None,
        upstream,
        cancel,
        state.config.max_replay_buffer_bytes,
    );
    state.turns.register(Arc::clone(&managed)).await;

    let session_id = canonical
        .identity
        .session_id
        .clone()
        .unwrap_or_else(|| msg_id.clone());
    let model_name = parsed.model.clone();

    if parsed.stream {
        stream_anthropic_sse(state, managed, msg_id, model_name, provider_key, session_id, permit).await
    } else {
        collect_anthropic_json(state, managed, msg_id, model_name, provider_key, session_id, permit).await
    }
}

/// Phase 5: `POST /v1/messages/count_tokens`（本地校准估算 + 18% 保守余量）
pub async fn count_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    let serialized = raw_body.to_string();
    let base_est = (serialized.chars().count() as f64 / 3.5).ceil() as u64;
    // v1.2.1 4.3: local_approximate + 15%-20% conservative safety margin
    let conservative = ((base_est as f64) * 1.18).ceil() as u64;
    Json(json!({
        "input_tokens": conservative.max(1),
        "token_accuracy": "local_approximate"
    }))
    .into_response()
}

async fn stream_anthropic_sse(
    state: AppState,
    turn: Arc<ManagedTurn>,
    msg_id: String,
    model: String,
    provider_key: String,
    session_id: String,
    _permit: gateway_scheduler::SchedulePermit,
) -> Response {
    let (replay, mut rx, already_done) = turn.subscribe().await;
    let (tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let heartbeat = state.config.sse_heartbeat;

    tokio::spawn(async move {
        let _keep_permit = _permit;
        let mut next_block_idx: usize = 0;
        let mut open_thinking_idx: Option<usize> = None;
        let mut open_text_idx: Option<usize> = None;
        let mut tool_block_idx: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        let mut tool_count = 0usize;
        let mut in_tokens = 0u64;
        let mut out_tokens = 0u64;
        let mut last_seq = 0u64;

        let _ = tx
            .send(Ok(Event::default().event("message_start").data(
                json!({
                    "type": "message_start",
                    "message": {
                        "id": msg_id,
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": model,
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": { "input_tokens": 0, "output_tokens": 0 }
                    }
                })
                .to_string(),
            )))
            .await;

        let mut process = |item: Result<StreamEvent, TransportError>| -> Vec<Event> {
            let mut out = Vec::new();
            match item {
                Ok(StreamEvent::ThinkingDelta(delta)) => {
                    if let Some(ti) = open_text_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    let idx = *open_thinking_idx.get_or_insert_with(|| {
                        let i = next_block_idx;
                        next_block_idx += 1;
                        out.push(
                            Event::default().event("content_block_start").data(
                                json!({
                                    "type": "content_block_start",
                                    "index": i,
                                    "content_block": { "type": "thinking", "thinking": "" }
                                })
                                .to_string(),
                            ),
                        );
                        i
                    });
                    out.push(
                        Event::default().event("content_block_delta").data(
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "thinking_delta", "thinking": delta }
                            })
                            .to_string(),
                        ),
                    );
                }
                Ok(StreamEvent::TextDelta(delta)) => {
                    if let Some(ti) = open_thinking_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    let idx = *open_text_idx.get_or_insert_with(|| {
                        let i = next_block_idx;
                        next_block_idx += 1;
                        out.push(
                            Event::default().event("content_block_start").data(
                                json!({
                                    "type": "content_block_start",
                                    "index": i,
                                    "content_block": { "type": "text", "text": "" }
                                })
                                .to_string(),
                            ),
                        );
                        i
                    });
                    out_tokens += (delta.chars().count() / 3).max(1) as u64;
                    out.push(
                        Event::default().event("content_block_delta").data(
                            json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": { "type": "text_delta", "text": delta }
                            })
                            .to_string(),
                        ),
                    );
                }
                Ok(StreamEvent::ToolCallStart { index, id, name }) => {
                    if let Some(ti) = open_thinking_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    if let Some(ti) = open_text_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    let blk_idx = next_block_idx;
                    next_block_idx += 1;
                    tool_block_idx.insert(index, blk_idx);
                    tool_count += 1;
                    out.push(
                        Event::default().event("content_block_start").data(
                            json!({
                                "type": "content_block_start",
                                "index": blk_idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": id,
                                    "name": name,
                                    "input": {}
                                }
                            })
                            .to_string(),
                        ),
                    );
                }
                Ok(StreamEvent::ToolCallArgsDelta { index, delta }) => {
                    if let Some(&blk_idx) = tool_block_idx.get(&index) {
                        out.push(
                            Event::default().event("content_block_delta").data(
                                json!({
                                    "type": "content_block_delta",
                                    "index": blk_idx,
                                    "delta": { "type": "input_json_delta", "partial_json": delta }
                                })
                                .to_string(),
                            ),
                        );
                    }
                }
                Ok(StreamEvent::ToolCallEnd { index }) => {
                    if let Some(blk_idx) = tool_block_idx.remove(&index) {
                        out.push(stop_block_event(blk_idx));
                    }
                }
                Ok(StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                    ..
                }) => {
                    in_tokens = input_tokens;
                    if output_tokens > 0 {
                        out_tokens = output_tokens;
                    }
                }
                Ok(StreamEvent::Done { stop_reason }) => {
                    if let Some(ti) = open_thinking_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    if let Some(ti) = open_text_idx.take() {
                        out.push(stop_block_event(ti));
                    }
                    let sr = match stop_reason {
                        StopReason::ToolUse => "tool_use",
                        StopReason::MaxTokens => "max_tokens",
                        StopReason::EndTurn | StopReason::Cancelled => "end_turn",
                    };
                    out.push(
                        Event::default().event("message_delta").data(
                            json!({
                                "type": "message_delta",
                                "delta": { "stop_reason": sr, "stop_sequence": null },
                                "usage": { "output_tokens": out_tokens }
                            })
                            .to_string(),
                        ),
                    );
                    out.push(
                        Event::default()
                            .event("message_stop")
                            .data(json!({ "type": "message_stop" }).to_string()),
                    );
                }
                Err(e) => {
                    let (_, err_type, _) = classify_anthropic_error(&e);
                    out.push(
                        Event::default().event("error").data(
                            json!({
                                "type": "error",
                                "error": { "type": err_type, "message": e.to_string() }
                            })
                            .to_string(),
                        ),
                    );
                }
            }
            out
        };

        let mut terminal_err: Option<TransportError> = None;
        for ev in replay {
            last_seq = ev.seq;
            let is_term = matches!(ev.item, Ok(StreamEvent::Done { .. }) | Err(_));
            if let Err(ref e) = ev.item {
                terminal_err = Some(e.clone());
            }
            for sse_ev in process(ev.item) {
                if tx.send(Ok(sse_ev)).await.is_err() {
                    return;
                }
            }
            if is_term {
                break;
            }
        }
        if !already_done && terminal_err.is_none() {
            while let Ok(ev) = rx.recv().await {
                if ev.seq <= last_seq {
                    continue;
                }
                last_seq = ev.seq;
                let is_term = matches!(ev.item, Ok(StreamEvent::Done { .. }) | Err(_));
                if let Err(ref e) = ev.item {
                    terminal_err = Some(e.clone());
                }
                for sse_ev in process(ev.item) {
                    if tx.send(Ok(sse_ev)).await.is_err() {
                        return;
                    }
                }
                if is_term {
                    break;
                }
            }
        }

        if let Some(err) = terminal_err {
            state.scheduler.record_error(&provider_key, &err).await;
            record_anthropic_audit(&state, &msg_id, &session_id, &model, in_tokens, out_tokens, tool_count, Some(&err));
        } else {
            state.scheduler.record_success(&provider_key).await;
            record_anthropic_audit(&state, &msg_id, &session_id, &model, in_tokens, out_tokens, tool_count, None);
        }
    });

    Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::new().interval(heartbeat).text("keep-alive"))
        .into_response()
}

async fn collect_anthropic_json(
    state: AppState,
    turn: Arc<ManagedTurn>,
    msg_id: String,
    model: String,
    provider_key: String,
    session_id: String,
    _permit: gateway_scheduler::SchedulePermit,
) -> Response {
    let (replay, mut rx, already_done) = turn.subscribe().await;
    let mut thinking = String::new();
    let mut text = String::new();
    let mut tool_calls: Vec<(String, String, String)> = Vec::new();
    let mut active: std::collections::HashMap<usize, (String, String, String)> =
        std::collections::HashMap::new();
    let mut in_tokens = 0u64;
    let mut out_tokens = 0u64;
    let mut stop_reason = StopReason::EndTurn;
    let mut last_seq = 0u64;

    let mut handle = |item: Result<StreamEvent, TransportError>| -> Result<bool, TransportError> {
        match item? {
            StreamEvent::ThinkingDelta(t) => thinking.push_str(&t),
            StreamEvent::TextDelta(t) => text.push_str(&t),
            StreamEvent::ToolCallStart { index, id, name } => {
                active.insert(index, (id, name, String::new()));
            }
            StreamEvent::ToolCallArgsDelta { index, delta } => {
                if let Some(e) = active.get_mut(&index) {
                    e.2.push_str(&delta);
                }
            }
            StreamEvent::ToolCallEnd { index } => {
                if let Some(e) = active.remove(&index) {
                    tool_calls.push(e);
                }
            }
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => {
                in_tokens = input_tokens;
                if output_tokens > 0 {
                    out_tokens = output_tokens;
                }
            }
            StreamEvent::Done { stop_reason: sr } => {
                stop_reason = sr;
                return Ok(true);
            }
        }
        Ok(false)
    };

    let mut done = false;
    for ev in replay {
        last_seq = ev.seq;
        match handle(ev.item) {
            Ok(true) => {
                done = true;
                break;
            }
            Ok(false) => {}
            Err(e) => {
                state.scheduler.record_error(&provider_key, &e).await;
                record_anthropic_audit(&state, &msg_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), Some(&e));
                return error_to_anthropic_http(&e);
            }
        }
    }
    if !done && !already_done {
        while let Ok(ev) = rx.recv().await {
            if ev.seq <= last_seq {
                continue;
            }
            last_seq = ev.seq;
            match handle(ev.item) {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => {
                    state.scheduler.record_error(&provider_key, &e).await;
                    record_anthropic_audit(&state, &msg_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), Some(&e));
                    return error_to_anthropic_http(&e);
                }
            }
        }
    }

    state.scheduler.record_success(&provider_key).await;
    record_anthropic_audit(&state, &msg_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), None);

    let mut content = Vec::new();
    if !thinking.is_empty() {
        content.push(json!({ "type": "thinking", "thinking": thinking }));
    }
    if !text.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    for (id, name, args) in &tool_calls {
        let input_val: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({ "raw": args }));
        content.push(json!({
            "type": "tool_use",
            "id": id,
            "name": name,
            "input": input_val
        }));
    }
    let sr = match stop_reason {
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::EndTurn | StopReason::Cancelled => "end_turn",
    };

    Json(json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": sr,
        "stop_sequence": null,
        "usage": {
            "input_tokens": in_tokens,
            "output_tokens": out_tokens
        }
    }))
    .into_response()
}

fn stop_block_event(index: usize) -> Event {
    Event::default()
        .event("content_block_stop")
        .data(json!({ "type": "content_block_stop", "index": index }).to_string())
}

#[allow(clippy::too_many_arguments)]
fn record_anthropic_audit(
    state: &AppState,
    msg_id: &str,
    session_id: &str,
    model: &str,
    in_tokens: u64,
    out_tokens: u64,
    tool_count: usize,
    err: Option<&TransportError>,
) {
    let Some(store) = &state.store else {
        return;
    };
    let _ = store.record_turn_audit(&TurnAuditRecord {
        request_id: msg_id.to_string(),
        idempotency_key: None,
        session_id: Some(session_id.to_string()),
        tab_id: None,
        protocol: "anthropic_messages".into(),
        route_target: model.to_string(),
        diff_kind: None,
        token_accuracy: "local_approximate".into(),
        input_tokens: Some(in_tokens as i64),
        output_tokens: Some(out_tokens as i64),
        attach_count: 0,
        tool_call_count: tool_count as i64,
        degraded_features: None,
        ttft_ms: None,
        total_ms: None,
        lifecycle_end_state: if err.is_some() { "error" } else { "completed" }.into(),
        error_code: err.map(|e| format!("{e:?}").chars().take(32).collect()),
        error_summary: err.map(ToString::to_string),
    });
}

fn build_canonical_from_anthropic(
    request_id: &str,
    identity: gateway_core::RequestIdentity,
    headers: &HeaderMap,
    req: &AnthropicMessagesRequest,
    raw_body: Value,
) -> Result<CanonicalRequest, TransportError> {
    let mut system_blocks = Vec::new();
    match &req.system {
        Some(Value::String(s)) => system_blocks.push(SystemBlock {
            text: s.clone(),
            cache_control: None,
        }),
        Some(Value::Array(arr)) => {
            for b in arr {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    system_blocks.push(SystemBlock {
                        text: t.to_string(),
                        cache_control: b.get("cache_control").cloned(),
                    });
                }
            }
        }
        _ => {}
    }

    let mut messages = Vec::new();
    for m in &req.messages {
        let role_str = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let role = if role_str == "assistant" {
            Role::Assistant
        } else {
            Role::User
        };
        let mut parts = Vec::new();
        match m.get("content") {
            Some(Value::String(s)) => parts.push(ContentPart::Text {
                text: s.clone(),
                citations: Vec::new(),
            }),
            Some(Value::Array(arr)) => {
                for blk in arr {
                    let btype = blk.get("type").and_then(Value::as_str).unwrap_or("text");
                    match btype {
                        "text" => {
                            if let Some(t) = blk.get("text").and_then(Value::as_str) {
                                parts.push(ContentPart::Text {
                                    text: t.to_string(),
                                    citations: Vec::new(),
                                });
                            }
                        }
                        "thinking" => {
                            if let Some(t) = blk.get("thinking").and_then(Value::as_str) {
                                parts.push(ContentPart::Thinking {
                                    text: t.to_string(),
                                    signature: blk
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string),
                                });
                            }
                        }
                        "redacted_thinking" => {
                            if let Some(d) = blk.get("data").and_then(Value::as_str) {
                                parts.push(ContentPart::RedactedThinking {
                                    data: d.to_string(),
                                });
                            }
                        }
                        "tool_use" => {
                            let id = blk
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("toolu_0")
                                .to_string();
                            let name = blk
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_string();
                            let input_raw = blk
                                .get("input")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".into());
                            parts.push(ContentPart::ToolCall {
                                id,
                                name,
                                arguments_raw: input_raw,
                                raw_text_mode: false,
                            });
                        }
                        "tool_result" => {
                            let call_id = blk
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("toolu_0")
                                .to_string();
                            let is_error = blk
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let txt = match blk.get("content") {
                                Some(Value::String(s)) => s.clone(),
                                Some(Value::Array(items)) => items
                                    .iter()
                                    .filter_map(|i| i.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                Some(other) => other.to_string(),
                                None => String::new(),
                            };
                            parts.push(ContentPart::ToolResult {
                                call_id,
                                name: None,
                                content_blocks: vec![ToolResultBlock::Text { text: txt }],
                                is_error,
                            });
                        }
                        _ => parts.push(ContentPart::Opaque {
                            protocol: IngressProtocol::AnthropicMessages,
                            raw: blk.clone(),
                        }),
                    }
                }
            }
            _ => {}
        }
        messages.push(CanonicalMessage {
            role,
            parts,
            item_meta: None,
        });
    }

    let mut tools = Vec::new();
    for t in &req.tools {
        let Some(name) = t.get("name").and_then(Value::as_str) else {
            continue;
        };
        let description = t
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = t
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        tools.push(ToolDef {
            name: name.to_string(),
            description,
            input_schema,
            raw_text_mode: false,
        });
    }

    let tool_choice = match &req.tool_choice {
        None => ToolChoice::Auto,
        Some(Value::Object(obj)) => match obj.get("type").and_then(Value::as_str) {
            Some("none") => ToolChoice::None,
            Some("any") => ToolChoice::Required,
            Some("tool") => obj
                .get("name")
                .and_then(Value::as_str)
                .map(|n| ToolChoice::Named { name: n.to_string() })
                .unwrap_or(ToolChoice::Auto),
            _ => ToolChoice::Auto,
        },
        _ => ToolChoice::Auto,
    };

    let thinking_enabled = req
        .thinking
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        .map(|t| t == "enabled");
    let budget_tokens = req
        .thinking
        .as_ref()
        .and_then(|v| v.get("budget_tokens"))
        .and_then(Value::as_u64)
        .map(|n| n as u32);

    let anthropic_version = headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let anthropic_betas = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_default();

    Ok(CanonicalRequest {
        request_id: request_id.to_string(),
        idempotency_key: None,
        identity,
        protocol: IngressProtocol::AnthropicMessages,
        model: req.model.clone(),
        web_model: None,
        stream: req.stream,
        system_blocks,
        messages,
        tools,
        tool_choice,
        parallel_tool_calls: Some(true),
        response_format: ResponseFormat::Text,
        sampling: SamplingParams {
            max_tokens: req.max_tokens,
            temperature: req.temperature,
            top_p: req.top_p,
            stop_sequences: req.stop_sequences.clone(),
        },
        reasoning: ReasoningConfig {
            enabled: thinking_enabled,
            effort: match (thinking_enabled, budget_tokens) {
                (Some(false), _) => Some("none".to_string()),
                (Some(true), Some(b)) if b < 4000 => Some("low".to_string()),
                (Some(true), Some(b)) if b < 12000 => Some("medium".to_string()),
                (Some(true), _) => Some("high".to_string()),
                _ => None,
            },
            budget_tokens,
        },
        extensions: ProtocolExtensions {
            anthropic_version,
            anthropic_betas,
            ..Default::default()
        },
        raw_body_passthrough: Some(raw_body),
    })
}

fn classify_anthropic_error(err: &TransportError) -> (StatusCode, &'static str, &'static str) {
    match err {
        TransportError::RateLimited { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", "true"),
        TransportError::UpstreamOverloaded(_) => (
            StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            "overloaded_error",
            "true",
        ),
        TransportError::AuthRequired(_) => (StatusCode::UNAUTHORIZED, "authentication_error", "false"),
        TransportError::PermissionDenied(_) => (StatusCode::FORBIDDEN, "permission_error", "false"),
        // 关键：HumanCheckRequired 返回 api_error 且 x-should-retry: false，防止 Claude Code SDK 无限重试死循环
        TransportError::HumanCheckRequired(_) => (StatusCode::SERVICE_UNAVAILABLE, "api_error", "false"),
        TransportError::UnsupportedCapability(_) | TransportError::ContextOverflow(_) => {
            (StatusCode::BAD_REQUEST, "invalid_request_error", "false")
        }
        TransportError::StreamInterrupted(_) | TransportError::StreamGapDetected { .. } => {
            (StatusCode::BAD_GATEWAY, "api_error", "true")
        }
        TransportError::ParseFailed(_) | TransportError::SchemaViolation { .. } => {
            (StatusCode::BAD_GATEWAY, "api_error", "false")
        }
        TransportError::Cancelled | TransportError::Fatal(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "api_error", "false")
        }
    }
}

fn error_to_anthropic_http(err: &TransportError) -> Response {
    let (status, err_type, retry) = classify_anthropic_error(err);
    (
        status,
        [("x-should-retry", retry)],
        Json(json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": err.to_string()
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, replay::TurnManager, IngressConfig};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use gateway_core::{EventStream, ModelTransport, TokenAccuracy};
    use gateway_scheduler::{SchedulerConfig, StabilityScheduler};
    use std::collections::HashMap;
    use std::time::Duration;
    use tower::ServiceExt;

    struct HumanCheckTransport;

    #[async_trait]
    impl ModelTransport for HumanCheckTransport {
        fn id(&self) -> &str {
            "mock-claude-check"
        }

        async fn send(
            &self,
            _req: CanonicalRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, TransportError> {
            Err(TransportError::HumanCheckRequired(
                "captcha required on web page".into(),
            ))
        }
    }

    struct EchoClaudeTransport;

    #[async_trait]
    impl ModelTransport for EchoClaudeTransport {
        fn id(&self) -> &str {
            "mock-claude"
        }

        async fn send(
            &self,
            req: CanonicalRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, TransportError> {
            let sid = req.identity.session_id.unwrap_or_default();
            let aid = req.identity.agent_id.unwrap_or_else(|| "main".into());
            let rcls = req.identity.request_class.unwrap_or_default();
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                let _ = tx.send(Ok(StreamEvent::ThinkingDelta("思考中".into()))).await;
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta(format!(
                        "sid={sid};agent={aid};class={rcls}"
                    ))))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Usage {
                        input_tokens: 12,
                        output_tokens: 6,
                        accuracy: TokenAccuracy::LocalApproximate,
                    }))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }))
                    .await;
            });
            Ok(Box::pin(ReceiverStream::new(rx)))
        }
    }

    #[tokio::test]
    async fn claude_messages_isolates_agent_id_and_counts_tokens() {
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert("web/deepseek".into(), Arc::new(EchoClaudeTransport));
        let state = AppState {
            config: IngressConfig::default(),
            transports: Arc::new(transports),
            default_model: "web/deepseek".into(),
            turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            scheduler: Arc::new(StabilityScheduler::new(SchedulerConfig {
                default_min_interval_ms: 0,
                default_jitter_ms: 0,
                ..Default::default()
            })),
            store: None,
            reloader: None,
        };
        let app = build_router(state);

        let req = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .header("x-claude-code-session-id", "cc-sess-1")
            .header("x-claude-code-agent-id", "subagent-7")
            .header("x-claude-code-request-class", "subagent")
            .body(Body::from(
                json!({
                    "model": "web/deepseek",
                    "max_tokens": 512,
                    "messages": [{ "role": "user", "content": "hello" }]
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["content"][0]["type"], "thinking");
        assert_eq!(
            v["content"][1]["text"],
            "sid=cc-sess-1;agent=subagent-7;class=subagent"
        );

        let cnt_req = Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "model": "web/deepseek",
                    "messages": [{ "role": "user", "content": "hello world" }]
                })
                .to_string(),
            ))
            .unwrap();
        let cnt_resp = app.oneshot(cnt_req).await.unwrap();
        assert_eq!(cnt_resp.status(), StatusCode::OK);
        let cnt_body = axum::body::to_bytes(cnt_resp.into_body(), 16 * 1024).await.unwrap();
        let cnt_v: Value = serde_json::from_slice(&cnt_body).unwrap();
        assert_eq!(cnt_v["token_accuracy"], "local_approximate");
        assert!(cnt_v["input_tokens"].as_u64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn human_check_returns_503_with_should_retry_false() {
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert("web/deepseek".into(), Arc::new(HumanCheckTransport));
        let state = AppState {
            config: IngressConfig::default(),
            transports: Arc::new(transports),
            default_model: "web/deepseek".into(),
            turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            scheduler: Arc::new(StabilityScheduler::new(SchedulerConfig {
                default_min_interval_ms: 0,
                default_jitter_ms: 0,
                ..Default::default()
            })),
            store: None,
            reloader: None,
        };
        let app = build_router(state);

        let req = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "model": "web/deepseek",
                    "max_tokens": 128,
                    "messages": [{ "role": "user", "content": "hi" }]
                })
                .to_string(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers()
                .get("x-should-retry")
                .and_then(|v| v.to_str().ok()),
            Some("false")
        );
    }
}
