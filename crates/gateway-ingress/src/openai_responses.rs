use crate::{
    capture_golden_fixture, check_auth_and_origin, extract_identity,
    replay::ManagedTurn,
    AppState,
};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, IngressProtocol, ProtocolExtensions,
    ReasoningConfig, ResponseFormat, Role, SamplingParams, StreamEvent, SystemBlock,
    ToolChoice, ToolDef, ToolResultBlock, TransportError,
};
use gateway_session::TurnAuditRecord;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct ResponsesRequest {
    model: String,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_choice: Option<Value>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    store: Option<bool>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    prompt_cache_key: Option<String>,
    #[serde(default)]
    reasoning: Option<Value>,
    #[serde(default)]
    include: Vec<String>,
}

/// Phase 4: OpenAI Responses API (`POST /v1/responses`) for Codex CLI / Codex App
pub async fn create_response(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(raw_body): Json<Value>,
) -> Response {
    let token_scope = match check_auth_and_origin(&headers, &state.config) {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let response_id = format!("resp_{}", Uuid::new_v4().simple());
    capture_golden_fixture(&state.config.capture_dir, &response_id, &headers, &raw_body);

    let parsed: ResponsesRequest = match serde_json::from_value(raw_body.clone()) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "message": format!("invalid responses request body: {e}")
                    }
                })),
            )
                .into_response();
        }
    };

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
        parsed.previous_response_id.clone(),
    );

    // 若携带 previous_response_id，从内存/临时快照还原前序对话消息
    let mut prior_messages: Vec<CanonicalMessage> = Vec::new();
    if let (Some(prev_id), Some(store)) = (&parsed.previous_response_id, &state.store) {
        if let Some((_, snap)) = store.load_response_snapshot(prev_id) {
            if let Some(arr) = snap.get("messages").and_then(Value::as_array) {
                for item in arr {
                    if let Ok(m) = serde_json::from_value::<CanonicalMessage>(item.clone()) {
                        prior_messages.push(m);
                    }
                }
            }
        }
    }

    let mut canonical = match build_canonical_from_responses(
        &response_id,
        idempotency_key,
        identity,
        &parsed,
        raw_body,
    ) {
        Ok(c) => c,
        Err(e) => return error_to_responses_http(&e),
    };
    if !prior_messages.is_empty() {
        prior_messages.extend(canonical.messages);
        canonical.messages = prior_messages;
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

    let provider_key = transport.id().to_string();
    let permit = match state.scheduler.acquire(&provider_key).await {
        Ok(p) => p,
        Err(e) => return error_to_responses_http(&e),
    };

    let cancel = CancellationToken::new();
    let upstream = match transport.send(canonical.clone(), cancel.clone()).await {
        Ok(s) => s,
        Err(e) => {
            state.scheduler.record_error(&provider_key, &e).await;
            return error_to_responses_http(&e);
        }
    };

    let managed = ManagedTurn::spawn(
        response_id.clone(),
        None,
        upstream,
        cancel,
        state.config.max_replay_buffer_bytes,
    );
    state.turns.register(Arc::clone(&managed)).await;

    let snapshot_msgs = canonical.messages.clone();
    let session_id = canonical
        .identity
        .session_id
        .clone()
        .unwrap_or_else(|| response_id.clone());
    let model_name = parsed.model.clone();

    if parsed.stream {
        stream_responses_sse(
            state,
            managed,
            response_id,
            model_name,
            provider_key,
            session_id,
            snapshot_msgs,
            permit,
        )
        .await
    } else {
        collect_responses_json(
            state,
            managed,
            response_id,
            model_name,
            provider_key,
            session_id,
            snapshot_msgs,
            permit,
        )
        .await
    }
}

/// Phase 4: `POST /v1/responses/{id}/cancel`
pub async fn cancel_response(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_auth_and_origin(&headers, &state.config) {
        return resp;
    }
    if state.turns.explicit_cancel(&id).await {
        Json(json!({
            "id": id,
            "object": "response",
            "status": "cancelled"
        }))
        .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "type": "not_found_error",
                    "message": format!("response `{id}` is not active")
                }
            })),
        )
            .into_response()
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_responses_sse(
    state: AppState,
    turn: Arc<ManagedTurn>,
    response_id: String,
    model: String,
    provider_key: String,
    session_id: String,
    mut snapshot_msgs: Vec<CanonicalMessage>,
    _permit: gateway_scheduler::SchedulePermit,
) -> Response {
    let (replay, mut rx, already_done) = turn.subscribe().await;
    let (tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let created = unix_now();
    let heartbeat = state.config.sse_heartbeat;

    tokio::spawn(async move {
        let _keep_permit = _permit;
        let msg_item_id = format!("msg_{}", Uuid::new_v4().simple());
        let mut msg_item_started = false;
        let mut full_text = String::new();
        let mut tool_calls: Vec<(String, String, String)> = Vec::new();
        let mut active_tools: std::collections::HashMap<usize, (String, String, String)> =
            std::collections::HashMap::new();
        let mut last_seq = 0u64;
        let mut in_tokens = 0u64;
        let mut out_tokens = 0u64;

        let _ = tx
            .send(Ok(Event::default().event("response.created").data(
                json!({
                    "type": "response.created",
                    "response": {
                        "id": response_id,
                        "object": "response",
                        "created_at": created,
                        "status": "in_progress",
                        "model": model,
                        "output": []
                    }
                })
                .to_string(),
            )))
            .await;

        let mut process = |item: Result<StreamEvent, TransportError>| -> Vec<Event> {
            let mut out = Vec::new();
            match item {
                Ok(StreamEvent::ThinkingDelta(delta)) => {
                    out.push(
                        Event::default()
                            .event("response.reasoning_summary_text.delta")
                            .data(
                                json!({
                                    "type": "response.reasoning_summary_text.delta",
                                    "delta": delta
                                })
                                .to_string(),
                            ),
                    );
                }
                Ok(StreamEvent::TextDelta(delta)) => {
                    if !msg_item_started {
                        msg_item_started = true;
                        out.push(
                            Event::default()
                                .event("response.output_item.added")
                                .data(
                                    json!({
                                        "type": "response.output_item.added",
                                        "output_index": 0,
                                        "item": {
                                            "id": msg_item_id,
                                            "type": "message",
                                            "status": "in_progress",
                                            "role": "assistant",
                                            "content": []
                                        }
                                    })
                                    .to_string(),
                                ),
                        );
                    }
                    full_text.push_str(&delta);
                    out_tokens += (delta.chars().count() / 3).max(1) as u64;
                    out.push(
                        Event::default()
                            .event("response.output_text.delta")
                            .data(
                                json!({
                                    "type": "response.output_text.delta",
                                    "item_id": msg_item_id,
                                    "output_index": 0,
                                    "content_index": 0,
                                    "delta": delta
                                })
                                .to_string(),
                            ),
                    );
                }
                Ok(StreamEvent::ToolCallStart { index, id, name }) => {
                    active_tools.insert(index, (id.clone(), name.clone(), String::new()));
                    out.push(
                        Event::default()
                            .event("response.output_item.added")
                            .data(
                                json!({
                                    "type": "response.output_item.added",
                                    "output_index": index + usize::from(msg_item_started),
                                    "item": {
                                        "id": format!("fc_{id}"),
                                        "type": "function_call",
                                        "call_id": id,
                                        "name": name,
                                        "arguments": "",
                                        "status": "in_progress"
                                    }
                                })
                                .to_string(),
                            ),
                    );
                }
                Ok(StreamEvent::ToolCallArgsDelta { index, delta }) => {
                    if let Some((id, _, args)) = active_tools.get_mut(&index) {
                        args.push_str(&delta);
                        out.push(
                            Event::default()
                                .event("response.function_call_arguments.delta")
                                .data(
                                    json!({
                                        "type": "response.function_call_arguments.delta",
                                        "call_id": id,
                                        "delta": delta
                                    })
                                    .to_string(),
                                ),
                        );
                    }
                }
                Ok(StreamEvent::ToolCallEnd { index }) => {
                    if let Some((id, name, args)) = active_tools.remove(&index) {
                        out.push(
                            Event::default()
                                .event("response.output_item.done")
                                .data(
                                    json!({
                                        "type": "response.output_item.done",
                                        "item": {
                                            "id": format!("fc_{id}"),
                                            "type": "function_call",
                                            "call_id": id,
                                            "name": name,
                                            "arguments": args,
                                            "status": "completed"
                                        }
                                    })
                                    .to_string(),
                                ),
                        );
                        tool_calls.push((id, name, args));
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
                Ok(StreamEvent::Done { .. }) => {
                    let mut output_items = Vec::new();
                    if msg_item_started {
                        output_items.push(json!({
                            "id": msg_item_id,
                            "type": "message",
                            "status": "completed",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": full_text }]
                        }));
                    }
                    for (id, name, args) in &tool_calls {
                        output_items.push(json!({
                            "id": format!("fc_{id}"),
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": args,
                            "status": "completed"
                        }));
                    }
                    out.push(
                        Event::default()
                            .event("response.completed")
                            .data(
                                json!({
                                    "type": "response.completed",
                                    "response": {
                                        "id": response_id,
                                        "object": "response",
                                        "created_at": created,
                                        "status": "completed",
                                        "model": model,
                                        "output": output_items,
                                        "usage": {
                                            "input_tokens": in_tokens,
                                            "output_tokens": out_tokens,
                                            "total_tokens": in_tokens + out_tokens
                                        }
                                    }
                                })
                                .to_string(),
                            ),
                    );
                }
                Err(e) => {
                    out.push(
                        Event::default()
                            .event("response.failed")
                            .data(
                                json!({
                                    "type": "response.failed",
                                    "response": {
                                        "id": response_id,
                                        "status": "failed",
                                        "error": { "message": e.to_string() }
                                    }
                                })
                                .to_string(),
                            ),
                    );
                    out.push(
                        Event::default()
                            .event("error")
                            .data(json!({ "type": "error", "message": e.to_string() }).to_string()),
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
            record_audit(&state, &response_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), Some(&err));
        } else {
            state.scheduler.record_success(&provider_key).await;
            save_response_snapshot(&state, &response_id, &session_id, &mut snapshot_msgs, &full_text, &tool_calls);
            record_audit(&state, &response_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), None);
        }
    });

    Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::new().interval(heartbeat).text("keep-alive"))
        .into_response()
}

#[allow(clippy::too_many_arguments)]
async fn collect_responses_json(
    state: AppState,
    turn: Arc<ManagedTurn>,
    response_id: String,
    model: String,
    provider_key: String,
    session_id: String,
    mut snapshot_msgs: Vec<CanonicalMessage>,
    _permit: gateway_scheduler::SchedulePermit,
) -> Response {
    let (replay, mut rx, already_done) = turn.subscribe().await;
    let mut full_text = String::new();
    let mut tool_calls: Vec<(String, String, String)> = Vec::new();
    let mut active: std::collections::HashMap<usize, (String, String, String)> =
        std::collections::HashMap::new();
    let mut in_tokens = 0u64;
    let mut out_tokens = 0u64;
    let mut last_seq = 0u64;

    let mut handle = |item: Result<StreamEvent, TransportError>| -> Result<bool, TransportError> {
        match item? {
            StreamEvent::TextDelta(t) => full_text.push_str(&t),
            StreamEvent::ThinkingDelta(_) => {}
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
            StreamEvent::Done { .. } => return Ok(true),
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
                record_audit(&state, &response_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), Some(&e));
                return error_to_responses_http(&e);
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
                    record_audit(&state, &response_id, &session_id, &model, in_tokens, out_tokens, tool_calls.len(), Some(&e));
                    return error_to_responses_http(&e);
                }
            }
        }
    }

    state.scheduler.record_success(&provider_key).await;
    save_response_snapshot(
        &state,
        &response_id,
        &session_id,
        &mut snapshot_msgs,
        &full_text,
        &tool_calls,
    );
    record_audit(
        &state,
        &response_id,
        &session_id,
        &model,
        in_tokens,
        out_tokens,
        tool_calls.len(),
        None,
    );

    let mut output_items = Vec::new();
    if !full_text.is_empty() {
        output_items.push(json!({
            "id": format!("msg_{}", Uuid::new_v4().simple()),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": full_text }]
        }));
    }
    for (id, name, args) in &tool_calls {
        output_items.push(json!({
            "id": format!("fc_{id}"),
            "type": "function_call",
            "call_id": id,
            "name": name,
            "arguments": args,
            "status": "completed"
        }));
    }

    Json(json!({
        "id": response_id,
        "object": "response",
        "created_at": unix_now(),
        "status": "completed",
        "model": model,
        "output": output_items,
        "output_text": full_text,
        "usage": {
            "input_tokens": in_tokens,
            "output_tokens": out_tokens,
            "total_tokens": in_tokens + out_tokens
        }
    }))
    .into_response()
}

fn save_response_snapshot(
    state: &AppState,
    response_id: &str,
    session_id: &str,
    snapshot_msgs: &mut Vec<CanonicalMessage>,
    full_text: &str,
    tool_calls: &[(String, String, String)],
) {
    let Some(store) = &state.store else {
        return;
    };
    let mut parts = Vec::new();
    if !full_text.is_empty() {
        parts.push(ContentPart::Text {
            text: full_text.to_string(),
            citations: Vec::new(),
        });
    }
    for (id, name, args) in tool_calls {
        parts.push(ContentPart::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments_raw: args.clone(),
            raw_text_mode: false,
        });
    }
    if !parts.is_empty() {
        snapshot_msgs.push(CanonicalMessage {
            role: Role::Assistant,
            parts,
            item_meta: None,
        });
    }
    let _ = store.save_response_snapshot(
        response_id,
        session_id,
        json!({ "messages": snapshot_msgs }),
    );
}

#[allow(clippy::too_many_arguments)]
fn record_audit(
    state: &AppState,
    response_id: &str,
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
        request_id: response_id.to_string(),
        idempotency_key: None,
        session_id: Some(session_id.to_string()),
        tab_id: None,
        protocol: "openai_responses".into(),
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

fn build_canonical_from_responses(
    request_id: &str,
    idempotency_key: Option<String>,
    identity: gateway_core::RequestIdentity,
    req: &ResponsesRequest,
    raw_body: Value,
) -> Result<CanonicalRequest, TransportError> {
    let mut system_blocks = Vec::new();
    if let Some(inst) = &req.instructions {
        if !inst.trim().is_empty() {
            system_blocks.push(SystemBlock {
                text: inst.clone(),
                cache_control: None,
            });
        }
    }

    let mut messages = Vec::new();
    match &req.input {
        Value::String(s) => {
            messages.push(CanonicalMessage {
                role: Role::User,
                parts: vec![ContentPart::Text {
                    text: s.clone(),
                    citations: Vec::new(),
                }],
                item_meta: None,
            });
        }
        Value::Array(items) => {
            for item in items {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("message");
                match item_type {
                    "function_call" => {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("call_0")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_string();
                        let args = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string();
                        messages.push(CanonicalMessage {
                            role: Role::Assistant,
                            parts: vec![ContentPart::ToolCall {
                                id,
                                name,
                                arguments_raw: args,
                                raw_text_mode: false,
                            }],
                            item_meta: None,
                        });
                    }
                    "function_call_output" => {
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("call_0")
                            .to_string();
                        let out = item
                            .get("output")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| {
                                item.get("output")
                                    .map(|v| v.to_string())
                                    .unwrap_or_default()
                            });
                        messages.push(CanonicalMessage {
                            role: Role::Tool,
                            parts: vec![ContentPart::ToolResult {
                                call_id,
                                name: None,
                                content_blocks: vec![ToolResultBlock::Text { text: out }],
                                is_error: false,
                            }],
                            item_meta: None,
                        });
                    }
                    "reasoning" => {
                        let summary: Vec<String> = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| {
                                        v.get("text").and_then(Value::as_str).map(ToString::to_string)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        messages.push(CanonicalMessage {
                            role: Role::Assistant,
                            parts: vec![ContentPart::ReasoningItem {
                                id: item.get("id").and_then(Value::as_str).map(ToString::to_string),
                                summary,
                                encrypted_content: item
                                    .get("encrypted_content")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                            }],
                            item_meta: None,
                        });
                    }
                    _ => {
                        let role_str = item.get("role").and_then(Value::as_str).unwrap_or("user");
                        let text = extract_item_content_text(item.get("content"));
                        if role_str == "system" || role_str == "developer" {
                            if !text.is_empty() {
                                system_blocks.push(SystemBlock {
                                    text,
                                    cache_control: None,
                                });
                            }
                        } else {
                            let role = if role_str == "assistant" {
                                Role::Assistant
                            } else {
                                Role::User
                            };
                            messages.push(CanonicalMessage {
                                role,
                                parts: vec![ContentPart::Text {
                                    text,
                                    citations: Vec::new(),
                                }],
                                item_meta: None,
                            });
                        }
                    }
                }
            }
        }
        _ => {}
    }

    let mut tools = Vec::new();
    for t in &req.tools {
        let t_type = t.get("type").and_then(Value::as_str).unwrap_or("function");
        let name = t
            .get("name")
            .or_else(|| t.pointer("/function/name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let description = t
            .get("description")
            .or_else(|| t.pointer("/function/description"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = t
            .get("parameters")
            .or_else(|| t.pointer("/function/parameters"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let raw_text_mode = t_type == "custom" || name == "apply_patch";
        tools.push(ToolDef {
            name,
            description,
            input_schema,
            raw_text_mode,
        });
    }

    let tool_choice = match &req.tool_choice {
        None => ToolChoice::Auto,
        Some(Value::String(s)) if s == "none" => ToolChoice::None,
        Some(Value::String(s)) if s == "required" => ToolChoice::Required,
        Some(Value::Object(obj)) => obj
            .get("name")
            .and_then(Value::as_str)
            .map(|n| ToolChoice::Named { name: n.to_string() })
            .unwrap_or(ToolChoice::Auto),
        _ => ToolChoice::Auto,
    };

    let reasoning_effort = req
        .reasoning
        .as_ref()
        .and_then(|v| v.get("effort"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(CanonicalRequest {
        request_id: request_id.to_string(),
        idempotency_key,
        identity,
        protocol: IngressProtocol::OpenAiResponses,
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
            max_tokens: req.max_output_tokens,
            temperature: req.temperature,
            top_p: req.top_p,
            stop_sequences: Vec::new(),
        },
        reasoning: {
            let norm = reasoning_effort
                .as_deref()
                .map(gateway_core::normalize_reasoning_effort);
            ReasoningConfig {
                enabled: norm.as_deref().map(|e| e != "none"),
                effort: norm,
                budget_tokens: None,
            }
        },
        extensions: ProtocolExtensions {
            openai_store: req.store,
            openai_include: req.include.clone(),
            openai_background: req.background,
            ..Default::default()
        },
        raw_body_passthrough: Some(raw_body),
    })
}

fn extract_item_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| {
                p.get("text")
                    .or_else(|| p.get("input_text"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn error_to_responses_http(err: &TransportError) -> Response {
    let (status, err_type, retry) = match err {
        TransportError::RateLimited { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", "true"),
        TransportError::UpstreamOverloaded(_) => (StatusCode::SERVICE_UNAVAILABLE, "server_error", "true"),
        TransportError::AuthRequired(_) => (StatusCode::UNAUTHORIZED, "authentication_error", "false"),
        TransportError::PermissionDenied(_) => (StatusCode::FORBIDDEN, "permission_error", "false"),
        TransportError::HumanCheckRequired(_) => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable", "false"),
        TransportError::UnsupportedCapability(_) => (StatusCode::BAD_REQUEST, "invalid_request_error", "false"),
        TransportError::ContextOverflow(_) => (StatusCode::BAD_REQUEST, "context_length_exceeded", "false"),
        TransportError::StreamInterrupted(_) | TransportError::StreamGapDetected { .. } => {
            (StatusCode::BAD_GATEWAY, "server_error", "true")
        }
        TransportError::ParseFailed(_) | TransportError::SchemaViolation { .. } => {
            (StatusCode::BAD_GATEWAY, "invalid_response_error", "false")
        }
        TransportError::Cancelled | TransportError::Fatal(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "server_error", "false")
        }
    };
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
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::StopReason;
    use std::time::Duration;
    use crate::{build_router, replay::TurnManager, IngressConfig};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use gateway_core::{EventStream, ModelTransport, TokenAccuracy};
    use gateway_scheduler::{SchedulerConfig, StabilityScheduler};
    use gateway_session::{SessionStore, SnapshotMode, StorageConfig};
    use std::collections::HashMap;
    use tower::ServiceExt;

    struct EchoResponsesTransport;

    #[async_trait]
    impl ModelTransport for EchoResponsesTransport {
        fn id(&self) -> &str {
            "mock-codex"
        }

        async fn send(
            &self,
            req: CanonicalRequest,
            _cancel: CancellationToken,
        ) -> Result<EventStream, TransportError> {
            let msg_count = req.messages.len();
            let raw_mode = req.tools.iter().any(|t| t.name == "apply_patch" && t.raw_text_mode);
            let sid = req.identity.session_id.unwrap_or_default();
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta(format!(
                        "msgs={msg_count};raw_patch={raw_mode};thread={sid}"
                    ))))
                    .await;
                let _ = tx
                    .send(Ok(StreamEvent::Usage {
                        input_tokens: 10,
                        output_tokens: 5,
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
    async fn responses_api_handles_thread_id_raw_patch_and_previous_response_id() {
        let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
        transports.insert("web/deepseek".into(), Arc::new(EchoResponsesTransport));
        let store = Arc::new(
            SessionStore::open(StorageConfig {
                sqlite_path: ":memory:".into(),
                snapshot_mode: SnapshotMode::MemoryOnly,
                ..Default::default()
            })
            .unwrap(),
        );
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
            store: Some(store),
            reloader: None,
        };
        let app = build_router(state);

        // Turn 1 with thread-id + apply_patch custom tool
        let req1 = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("thread-id", "codex-thread-42")
            .body(Body::from(
                json!({
                    "model": "web/deepseek",
                    "input": "请修复 bug",
                    "tools": [{ "type": "custom", "name": "apply_patch" }]
                })
                .to_string(),
            ))
            .unwrap();
        let resp1 = app.clone().oneshot(req1).await.unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let body1 = axum::body::to_bytes(resp1.into_body(), 1024 * 64).await.unwrap();
        let v1: Value = serde_json::from_slice(&body1).unwrap();
        assert_eq!(
            v1["output_text"],
            "msgs=1;raw_patch=true;thread=codex-thread-42"
        );
        let prev_id = v1["id"].as_str().unwrap().to_string();

        // Turn 2 with previous_response_id restores prior messages (1 user + 1 assistant + 1 new user = 3)
        let req2 = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("thread-id", "codex-thread-42")
            .body(Body::from(
                json!({
                    "model": "web/deepseek",
                    "previous_response_id": prev_id,
                    "input": "再运行测试"
                })
                .to_string(),
            ))
            .unwrap();
        let resp2 = app.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2 = axum::body::to_bytes(resp2.into_body(), 1024 * 64).await.unwrap();
        let v2: Value = serde_json::from_slice(&body2).unwrap();
        assert_eq!(
            v2["output_text"],
            "msgs=3;raw_patch=false;thread=codex-thread-42"
        );
    }
}
