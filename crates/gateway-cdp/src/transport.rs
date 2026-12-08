use crate::client::CdpSession;
use crate::provider::{ProviderPlugin, ProviderTier};
use async_trait::async_trait;
use gateway_core::{
    generate_128bit_hex, CanonicalRequest, EventStream, ModelTransport, StopReason, StreamEvent,
    TokenAccuracy, ToolChoice, TransportError,
};
use gateway_parser::StreamingToolParser;
use gateway_prompt::{compile_delta_messages, compile_full_prompt};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const BINDING_NAME: &str = "__wbEmit";
const ISOLATED_WORLD_NAME: &str = "wb_main_bridge";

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
}

struct ActiveTabState {
    session: Arc<CdpSession>,
    root_frame_id: String,
    isolated_ctx_id: i64,
    tab_secret: String,
    _channel_event: String,
    nonce: String,
    seeded_msg_count: usize,
}

/// Phase 1 单会话 CDP Web Transport：
/// - 主 Frame 专属 executionContextId 隔离世界 Binding
/// - 严格连续序号 seq == last_seq + 1 校验
/// - 支持同 Tab 增量消息续写与 128-bit Nonce 工具解析
pub struct CdpWebTransport {
    id: String,
    debug_base_url: String,
    plugin: ProviderPlugin,
    tab: Arc<Mutex<Option<ActiveTabState>>>,
}

impl CdpWebTransport {
    pub fn new(debug_base_url: String, plugin: ProviderPlugin) -> Self {
        Self {
            id: format!("web:{}", plugin.manifest.id),
            debug_base_url,
            plugin,
            tab: Arc::new(Mutex::new(None)),
        }
    }

    async fn ensure_tab(&self) -> Result<Arc<Mutex<Option<ActiveTabState>>>, TransportError> {
        let mut guard = self.tab.lock().await;
        if guard.is_some() {
            return Ok(Arc::clone(&self.tab));
        }

        let target =
            CdpSession::discover_target(&self.debug_base_url, &self.plugin.manifest.home_url)
                .await?;
        let ws_url = target
            .ws_url
            .ok_or_else(|| TransportError::Fatal("target missing ws_url".into()))?;
        let session = Arc::new(CdpSession::connect(&ws_url).await?);

        let (root_frame_id, isolated_ctx_id) = session
            .setup_main_frame_isolated_binding(BINDING_NAME, ISOLATED_WORLD_NAME)
            .await?;

        let tab_secret = generate_128bit_hex();
        let channel_event = format!("wb-evt-{}", generate_128bit_hex());
        let nonce = generate_128bit_hex();

        // 1) 在主 Frame 专属隔离世界注入中继脚本（仅此上下文拥有 __wbEmit）
        let relay_js = build_isolated_relay_js(&channel_event, &tab_secret);
        session
            .eval_in_context(Some(isolated_ctx_id), &relay_js)
            .await?;

        // 2) 在主 Frame 主世界注入 hook.js 与 input.js
        let main_bootstrap = format!(
            "window.__WB_CHANNEL_EVENT__ = {};\n{}\n{}",
            serde_json::to_string(&channel_event).unwrap(),
            self.plugin.hook_js,
            self.plugin.input_js
        );
        session.eval_in_context(None, &main_bootstrap).await?;

        info!(
            provider = %self.plugin.manifest.id,
            root_frame = %root_frame_id,
            isolated_ctx = isolated_ctx_id,
            "CDP tab initialized with main-frame isolated binding"
        );

        *guard = Some(ActiveTabState {
            session,
            root_frame_id,
            isolated_ctx_id,
            tab_secret,
            _channel_event: channel_event,
            nonce,
            seeded_msg_count: 0,
        });
        drop(guard);
        Ok(Arc::clone(&self.tab))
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
      emit(JSON.stringify({{
        secret,
        turn_id: String(d.turn_id || ''),
        seq: Number(d.seq || 0),
        kind: String(d.kind || ''),
        text: String(d.text || ''),
        error: String(d.error || '')
      }}));
    }} catch (_) {{}}
  }});
}})();"#
    )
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
        let allow_tools = self.plugin.manifest.allow_tool_calling
            && self.plugin.manifest.tier != ProviderTier::Tier3DomFallback
            && !req.tools.is_empty()
            && !matches!(req.tool_choice, ToolChoice::None);

        let tab_lock = self.ensure_tab().await?;
        let (session, isolated_ctx_id, tab_secret, root_frame_id, prompt_text, nonce) = {
            let guard = tab_lock.lock().await;
            let state = guard
                .as_ref()
                .ok_or_else(|| TransportError::Fatal("tab state missing".into()))?;
            let text = if state.seeded_msg_count == 0
                || req.messages.len() <= state.seeded_msg_count
            {
                compile_full_prompt(&req, &state.nonce)
            } else {
                compile_delta_messages(&req.messages[state.seeded_msg_count..], &state.nonce)
            };
            (
                Arc::clone(&state.session),
                state.isolated_ctx_id,
                state.tab_secret.clone(),
                state.root_frame_id.clone(),
                text,
                state.nonce.clone(),
            )
        };

        let mut parser = StreamingToolParser::new(
            &nonce,
            &req.tools,
            req.parallel_tool_calls.unwrap_or(true),
            allow_tools,
        )?;

        let turn_id = req.request_id.clone();
        let mut cdp_rx = session.subscribe();

        // 通知页内 hook 本轮 turn_id 并聚焦输入框
        let prep_js = format!(
            "window.__WB_ACTIVE_TURN_ID__ = {}; (window.__wbFocusInput ? window.__wbFocusInput() : true);",
            serde_json::to_string(&turn_id).unwrap()
        );
        let focused = session.eval_in_context(None, &prep_js).await?;
        if focused == Value::Bool(false) {
            return Err(TransportError::Fatal(
                "provider input.js failed to focus chat input".into(),
            ));
        }

        // 输入提示词并发送
        session.insert_text_and_enter(&prompt_text).await?;

        let (tx, rx) = mpsc::channel::<Result<StreamEvent, TransportError>>(128);
        let msg_count_after = req.messages.len() + 1;
        let tab_lock_bg = Arc::clone(&tab_lock);

        tokio::spawn(async move {
            let mut expected_seq: u64 = 1;
            let mut finished = false;

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = session.eval_in_context(None, "window.__wbClickStop && window.__wbClickStop()").await;
                        let _ = tx.send(Err(TransportError::Cancelled)).await;
                        return;
                    }
                    ev = cdp_rx.recv() => {
                        let ev = match ev {
                            Ok(e) => e,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                let _ = tx.send(Err(TransportError::StreamInterrupted(format!("CDP event buffer lagged by {n}")))).await;
                                return;
                            }
                            Err(_) => {
                                let _ = tx.send(Err(TransportError::StreamInterrupted("CDP event channel closed".into()))).await;
                                return;
                            }
                        };

                        // 主 Frame 导航检测：使旧隔离世界失效
                        if ev.method == "Page.frameNavigated" {
                            if ev.params.pointer("/frame/id").and_then(Value::as_str) == Some(root_frame_id.as_str()) {
                                warn!("main frame navigated mid-turn; invalidating tab");
                                *tab_lock_bg.lock().await = None;
                                let _ = tx.send(Err(TransportError::StreamInterrupted("main frame navigated mid-turn".into()))).await;
                                return;
                            }
                            continue;
                        }

                        if ev.method != "Runtime.bindingCalled" {
                            continue;
                        }
                        if ev.params.get("name").and_then(Value::as_str) != Some(BINDING_NAME) {
                            continue;
                        }
                        // 严格校验事件来自主 Frame 专属隔离世界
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

                        // 严格连续序号校验：防丢帧拼出残缺输出
                        if env.seq != expected_seq {
                            let _ = tx.send(Err(TransportError::StreamGapDetected {
                                expected: expected_seq,
                                got: env.seq,
                            })).await;
                            return;
                        }
                        expected_seq += 1;

                        match env.kind.as_str() {
                            "thinking" => {
                                if !env.text.is_empty() && tx.send(Ok(StreamEvent::ThinkingDelta(env.text))).await.is_err() {
                                    return;
                                }
                            }
                            "text" => {
                                match parser.push(&env.text) {
                                    Ok(out_events) => {
                                        for oe in out_events {
                                            if tx.send(Ok(oe)).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let _ = tx.send(Err(err)).await;
                                        return;
                                    }
                                }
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
                                        let _ = tx.send(Ok(StreamEvent::Usage {
                                            input_tokens: (prompt_text.len() / 4) as u64,
                                            output_tokens: 0,
                                            accuracy: TokenAccuracy::LocalApproximate,
                                        })).await;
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
                                    retry_after_secs: Some(30),
                                    message: env.error,
                                })).await;
                                return;
                            }
                            "human_check" => {
                                let _ = tx.send(Err(TransportError::HumanCheckRequired(env.error))).await;
                                return;
                            }
                            "error" => {
                                let _ = tx.send(Err(TransportError::StreamInterrupted(env.error))).await;
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }

            if finished {
                if let Some(st) = tab_lock_bg.lock().await.as_mut() {
                    st.seeded_msg_count = msg_count_after;
                }
            }
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}
