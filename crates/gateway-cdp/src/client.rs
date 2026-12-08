use futures_util::{SinkExt, StreamExt};
use gateway_core::TransportError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

#[derive(Debug, Clone, Deserialize)]
pub struct CdpTargetInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub ws_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Serialize)]
struct CdpCommand<'a> {
    id: u64,
    method: &'a str,
    params: Value,
}

/// 轻量异步 CDP 会话客户端（直连 WebSocket，无重型浏览器封装黑盒）
pub struct CdpSession {
    cmd_tx: mpsc::Sender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, TransportError>>>>>,
    events_tx: broadcast::Sender<CdpEvent>,
    next_id: AtomicU64,
}

impl CdpSession {
    /// 从本地调试端口 (127.0.0.1:PORT) 查找匹配 URL 的页面 Target 或新建页面
    pub async fn discover_target(
        debug_base_url: &str,
        url_hint: &str,
    ) -> Result<CdpTargetInfo, TransportError> {
        let list_url = format!("{}/json/list", debug_base_url.trim_end_matches('/'));
        let targets: Vec<CdpTargetInfo> = reqwest::get(&list_url)
            .await
            .map_err(|e| TransportError::Fatal(format!("failed to query CDP {list_url}: {e}")))?
            .json()
            .await
            .map_err(|e| TransportError::Fatal(format!("invalid CDP /json/list JSON: {e}")))?;

        let host_part = url_hint
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or(url_hint);

        if let Some(found) = targets
            .into_iter()
            .find(|t| t.target_type == "page" && t.url.contains(host_part) && t.ws_url.is_some())
        {
            return Ok(found);
        }

        Err(TransportError::Fatal(format!(
            "no open browser tab matching `{host_part}` found on {debug_base_url}; please open {url_hint} in the debug browser first"
        )))
    }

    pub async fn connect(ws_url: &str) -> Result<Self, TransportError> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| TransportError::Fatal(format!("CDP WebSocket connect failed: {e}")))?;
        let (mut write, mut read) = ws_stream.split();

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<String>(256);
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, TransportError>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel::<CdpEvent>(512);

        tokio::spawn(async move {
            while let Some(msg) = cmd_rx.recv().await {
                if let Err(e) = write.send(Message::Text(msg.into())).await {
                    warn!("CDP write error: {e}");
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let events_reader = events_tx.clone();
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                let text = match frame {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Close(_)) => break,
                    Ok(_) => continue,
                    Err(e) => {
                        warn!("CDP read error: {e}");
                        break;
                    }
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let _ = tx.send(Err(TransportError::Fatal(format!(
                                "CDP command error: {err}"
                            ))));
                        } else {
                            let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    let _ = events_reader.send(CdpEvent {
                        method: method.to_string(),
                        params,
                    });
                }
            }
        });

        Ok(Self {
            cmd_tx,
            pending,
            events_tx,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, TransportError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = serde_json::to_string(&CdpCommand { id, method, params })
            .map_err(|e| TransportError::Fatal(format!("serialize CDP command failed: {e}")))?;
        debug!(cdp_id = id, method, "CDP >>");
        self.cmd_tx
            .send(payload)
            .await
            .map_err(|_| TransportError::StreamInterrupted("CDP writer closed".into()))?;

        match tokio::time::timeout(std::time::Duration::from_secs(15), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(TransportError::StreamInterrupted(
                "CDP response channel dropped".into(),
            )),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(TransportError::StreamInterrupted(format!(
                    "CDP command `{method}` timed out"
                )))
            }
        }
    }

    /// 获取主 Frame ID，仅在主 Frame 上创建独立隔离世界，并按精确 executionContextId 绑定 __wbEmit
    pub async fn setup_main_frame_isolated_binding(
        &self,
        binding_name: &str,
        world_name: &str,
    ) -> Result<(String, i64), TransportError> {
        let _ = self.call("Page.enable", json!({})).await?;
        let _ = self.call("Runtime.enable", json!({})).await?;

        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let root_frame_id = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or_else(|| TransportError::Fatal("missing root frame id in Page.getFrameTree".into()))?
            .to_string();

        let world = self
            .call(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": root_frame_id,
                    "worldName": world_name,
                    "grantUniveralAccess": false
                }),
            )
            .await?;

        let ctx_id = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                TransportError::Fatal("missing executionContextId from Page.createIsolatedWorld".into())
            })?;

        self.call(
            "Runtime.addBinding",
            json!({
                "name": binding_name,
                "executionContextId": ctx_id
            }),
        )
        .await?;

        Ok((root_frame_id, ctx_id))
    }

    pub async fn eval_in_context(
        &self,
        ctx_id: Option<i64>,
        expression: &str,
    ) -> Result<Value, TransportError> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true
        });
        if let Some(id) = ctx_id {
            params["contextId"] = json!(id);
        }
        let res = self.call("Runtime.evaluate", params).await?;
        if let Some(exc) = res.get("exceptionDetails") {
            return Err(TransportError::Fatal(format!("JS evaluation exception: {exc}")));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// 优先使用 CDP Input.insertText + 真实 Enter 键发送文本
    pub async fn insert_text_and_enter(&self, text: &str) -> Result<(), TransportError> {
        self.call("Input.insertText", json!({ "text": text })).await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await?;
        Ok(())
    }
}
