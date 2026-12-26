use futures_util::{SinkExt, StreamExt};
use gateway_core::TransportError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Deserialize)]
pub struct CdpTargetInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
    #[serde(default)]
    pub title: String,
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
    /// 获取当前调试浏览器中所有 Target 列表
    pub async fn list_targets(debug_base_url: &str) -> Result<Vec<CdpTargetInfo>, TransportError> {
        let base = debug_base_url.trim_end_matches('/');
        let list_url = format!("{base}/json/list");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| TransportError::Fatal(format!("failed to build HTTP client: {e}")))?;
        let targets: Vec<CdpTargetInfo> = client
            .get(&list_url)
            .send()
            .await
            .map_err(|e| TransportError::Fatal(format!("failed to query CDP {list_url}: {e}")))?
            .json()
            .await
            .map_err(|e| TransportError::Fatal(format!("invalid CDP /json/list JSON: {e}")))?;
        Ok(targets)
    }

    /// 检查指定 target_id 是否仍在 /json/list 中存活
    pub async fn is_target_listed(debug_base_url: &str, target_id: &str) -> bool {
        match Self::list_targets(debug_base_url).await {
            Ok(targets) => targets
                .iter()
                .any(|t| t.id == target_id && t.target_type == "page" && t.ws_url.is_some()),
            Err(_) => false,
        }
    }

    /// 从本地调试端口查找匹配 URL 的页面 Target；若不存在则自动通过 CDP 打开新标签页
    pub async fn discover_or_open_target(
        debug_base_url: &str,
        home_url: &str,
        url_patterns: &[String],
    ) -> Result<CdpTargetInfo, TransportError> {
        Self::discover_or_open_target_with_preference(debug_base_url, home_url, url_patterns, None)
            .await
    }

    /// 支持优先复用指定 target_id；若同源存在多个标签页，按活跃顺序优先复用一个并输出告警
    pub async fn discover_or_open_target_with_preference(
        debug_base_url: &str,
        home_url: &str,
        url_patterns: &[String],
        preferred_target_id: Option<&str>,
    ) -> Result<CdpTargetInfo, TransportError> {
        let base = debug_base_url.trim_end_matches('/');
        let targets = Self::list_targets(debug_base_url).await?;

        let host_part = home_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or(home_url);

        let matching: Vec<CdpTargetInfo> = targets
            .into_iter()
            .filter(|t| {
                t.target_type == "page"
                    && t.ws_url.is_some()
                    && (t.url.contains(host_part)
                        || url_patterns.iter().any(|pat| {
                            let prefix = pat.trim_end_matches('*');
                            !prefix.is_empty() && t.url.starts_with(prefix)
                        }))
            })
            .collect();

        if !matching.is_empty() {
            if let Some(pref_id) = preferred_target_id {
                if let Some(found) = matching.iter().find(|t| t.id == pref_id) {
                    return Ok(found.clone());
                }
            }
            if matching.len() > 1 {
                warn!(
                    home_url,
                    count = matching.len(),
                    selected_id = %matching[0].id,
                    "Multiple tabs matched the same origin; pinning to most recently active tab to prevent cross-talk"
                );
            }
            return Ok(matching.into_iter().next().unwrap());
        }

        info!(
            home_url,
            debug_base_url,
            "No matching tab found; opening new browser tab via CDP"
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| TransportError::Fatal(format!("failed to build HTTP client: {e}")))?;
        let new_url = format!("{base}/json/new?{home_url}");
        let resp = client.put(&new_url).send().await;
        let resp = match resp {
            Ok(r) if r.status().is_success() => r,
            _ => client.get(&new_url).send().await.map_err(|e| {
                TransportError::Fatal(format!("failed to open new tab {new_url}: {e}"))
            })?,
        };
        let created: CdpTargetInfo = resp.json().await.map_err(|e| {
            TransportError::Fatal(format!("invalid CDP /json/new response for {home_url}: {e}"))
        })?;
        Ok(created)
    }

    /// 显式打开一个全新的浏览器标签页（用于多会话并发隔离，不抢占已有会话标签页）
    pub async fn open_new_tab(
        debug_base_url: &str,
        home_url: &str,
    ) -> Result<CdpTargetInfo, TransportError> {
        let base = debug_base_url.trim_end_matches('/');
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| TransportError::Fatal(format!("failed to build HTTP client: {e}")))?;
        let new_url = format!("{base}/json/new?{home_url}");
        let resp = client.put(&new_url).send().await;
        let resp = match resp {
            Ok(r) if r.status().is_success() => r,
            _ => client.get(&new_url).send().await.map_err(|e| {
                TransportError::Fatal(format!("failed to open new tab {new_url}: {e}"))
            })?,
        };
        let created: CdpTargetInfo = resp.json().await.map_err(|e| {
            TransportError::Fatal(format!("invalid CDP /json/new response for {home_url}: {e}"))
        })?;
        Ok(created)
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
        self.call_with_timeout(method, params, Duration::from_secs(15))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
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

        match tokio::time::timeout(timeout, rx).await {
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

    /// 对齐 CDP UA 与 sec-ch-ua Client Hints（保留真实内核/系统版本，去除 HeadlessChrome 痕迹）。
    /// 可通过环境变量 `WEBBRIDGE_UA_OVERRIDE=off` 关闭。
    pub async fn apply_ua_client_hints_override(&self) -> Result<bool, TransportError> {
        if let Ok(v) = std::env::var("WEBBRIDGE_UA_OVERRIDE") {
            let low = v.trim().to_ascii_lowercase();
            if low == "off" || low == "0" || low == "false" {
                return Ok(false);
            }
        }

        let probe_expr = r#"(async function() {
            const rawUa = String(navigator.userAgent || '');
            if (!rawUa || rawUa.includes('Edg/') || !rawUa.includes('Chrome/')) {
                return null;
            }
            const cleanUa = rawUa.replace(/HeadlessChrome\//g, 'Chrome/');
            const m = /Chrome\/(\d+)\.(\d+\.\d+\.\d+)/.exec(cleanUa);
            const major = m ? m[1] : '';
            const fullVer = m ? (m[1] + '.' + m[2]) : '';
            let hints = {};
            try {
                if (navigator.userAgentData && typeof navigator.userAgentData.getHighEntropyValues === 'function') {
                    hints = await navigator.userAgentData.getHighEntropyValues([
                        'architecture', 'bitness', 'fullVersionList', 'model', 'platform', 'platformVersion'
                    ]);
                }
            } catch (_) {}

            const baseBrands = (navigator.userAgentData && Array.isArray(navigator.userAgentData.brands))
                ? navigator.userAgentData.brands.map(b => ({ brand: String(b.brand || ''), version: String(b.version || '') }))
                : [];
            const ensureChromeBrand = (list, ver) => {
                const out = list.filter(b => b.brand && !/headless/i.test(b.brand));
                const hasChrome = out.some(b => b.brand === 'Google Chrome');
                const hasChromium = out.some(b => b.brand === 'Chromium');
                if (!hasChromium && ver) out.push({ brand: 'Chromium', version: ver });
                if (!hasChrome && ver) out.push({ brand: 'Google Chrome', version: ver });
                return out;
            };

            const brands = ensureChromeBrand(baseBrands, major);
            const rawFullList = Array.isArray(hints.fullVersionList)
                ? hints.fullVersionList.map(b => ({ brand: String(b.brand || ''), version: String(b.version || '') }))
                : [];
            const fullVersionList = ensureChromeBrand(rawFullList, fullVer);

            const platform = String(
                hints.platform ||
                (navigator.userAgentData && navigator.userAgentData.platform) ||
                (cleanUa.includes('Windows') ? 'Windows' : cleanUa.includes('Mac OS X') ? 'macOS' : 'Linux')
            );
            const platformVersion = String(hints.platformVersion || (platform === 'Windows' ? '15.0.0' : ''));
            const architecture = String(hints.architecture || 'x86');
            const bitness = String(hints.bitness || '64');
            const model = String(hints.model || '');
            const mobile = Boolean(navigator.userAgentData && navigator.userAgentData.mobile);

            return {
                userAgent: cleanUa,
                userAgentMetadata: {
                    brands,
                    fullVersionList,
                    fullVersion: fullVer,
                    platform,
                    platformVersion,
                    architecture,
                    model,
                    mobile,
                    bitness
                }
            };
        })()"#;

        let info = match self.eval_in_context(None, probe_expr).await {
            Ok(v) if v.is_object() => v,
            _ => return Ok(false),
        };
        let Some(ua) = info.get("userAgent").and_then(Value::as_str) else {
            return Ok(false);
        };
        let Some(meta) = info.get("userAgentMetadata") else {
            return Ok(false);
        };

        let params = json!({
            "userAgent": ua,
            "userAgentMetadata": meta,
        });
        match self
            .call_with_timeout("Emulation.setUserAgentOverride", params, Duration::from_secs(3))
            .await
        {
            Ok(_) => {
                debug!(ua = ua, "Applied CDP Emulation.setUserAgentOverride with aligned Client Hints");
                Ok(true)
            }
            Err(e) => {
                debug!("Emulation.setUserAgentOverride skipped: {e}");
                Ok(false)
            }
        }
    }

    /// 将当前标签页置前，避免新建后台标签页受浏览器节流影响而无法聚焦或提交
    pub async fn bring_to_front(&self) -> Result<(), TransportError> {
        let _ = self
            .call_with_timeout("Page.bringToFront", json!({}), Duration::from_secs(3))
            .await?;
        Ok(())
    }

    /// 轻量健康探活：验证当前 CDP WebSocket 与主 Frame JS 引擎响应正常
    pub async fn is_alive(&self) -> bool {
        let params = json!({
            "expression": "1 + 1",
            "returnByValue": true
        });
        matches!(
            self.call_with_timeout("Runtime.evaluate", params, Duration::from_secs(2))
                .await,
            Ok(v) if v.pointer("/result/value").and_then(Value::as_i64) == Some(2)
        )
    }

    pub async fn wait_document_ready(
        &self,
        expected_url_prefix: Option<&str>,
        timeout: Duration,
    ) -> Result<(), TransportError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let host_part = expected_url_prefix.map(|u| {
            u.trim_start_matches("https://")
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or(u)
                .to_string()
        });
        let expr = match host_part {
            Some(h) if !h.is_empty() => format!(
                "location.href !== 'about:blank' && location.href.includes({}) && document.readyState === 'complete'",
                serde_json::to_string(&h).unwrap()
            ),
            _ => "location.href !== 'about:blank' && document.readyState === 'complete'".to_string(),
        };
        loop {
            if let Ok(val) = self.eval_in_context(None, &expr).await {
                if val == Value::Bool(true) {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub async fn navigate(&self, url: &str) -> Result<(), TransportError> {
        let _ = self.call("Page.navigate", json!({ "url": url })).await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        self.wait_document_ready(Some(url), Duration::from_secs(10))
            .await
    }

    /// 启用或关闭 CDP 系统文件选择器弹窗拦截
    pub async fn set_intercept_file_chooser_dialog(&self, enabled: bool) -> bool {
        match self
            .call(
                "Page.setInterceptFileChooserDialog",
                json!({ "enabled": enabled }),
            )
            .await
        {
            Ok(_) => true,
            Err(e) => {
                debug!("Page.setInterceptFileChooserDialog({enabled}) skipped: {e}");
                false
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
            .ok_or_else(|| {
                TransportError::Fatal("missing root frame id in Page.getFrameTree".into())
            })?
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
                TransportError::Fatal(
                    "missing executionContextId from Page.createIsolatedWorld".into(),
                )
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
            return Err(TransportError::Fatal(format!(
                "JS evaluation exception: {exc}"
            )));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    /// 通过 CDP DOM.setFileInputFiles 向网页文件上传控件注入本地文件（带前置挂载钩子、弹窗拦截与短轮询重试）
    pub async fn set_file_input_files(
        &self,
        selector: &str,
        files: &[String],
    ) -> Result<(), TransportError> {
        self.wait_and_set_file_input_files(selector, files, Duration::from_millis(2000))
            .await
    }

    pub async fn wait_and_set_file_input_files(
        &self,
        selector: &str,
        files: &[String],
        poll_timeout: Duration,
    ) -> Result<(), TransportError> {
        let _ = self.call("DOM.enable", json!({})).await?;
        let cdp_intercepted = self.set_intercept_file_chooser_dialog(true).await;

        // 1) 调用可选的前置准备钩子（兼容同步与 Promise），通知页面已由 CDP 拦截系统文件选择器
        let prepare_js = format!(
            r#"(async () => {{
            window.__WB_CDP_FILE_CHOOSER_INTERCEPTED__ = {cdp_intercepted};
            try {{
                if (typeof window.__wbPrepareAttachmentInput === 'function') {{
                    return Boolean(await window.__wbPrepareAttachmentInput());
                }}
                if (typeof window.__wbEnsureFileInputMounted === 'function') {{
                    return Boolean(await window.__wbEnsureFileInputMounted());
                }}
                return true;
            }} finally {{
                window.__WB_CDP_FILE_CHOOSER_INTERCEPTED__ = false;
            }}
        }})()"#
        );
        if let Err(e) = self.eval_in_context(None, &prepare_js).await {
            warn!("attachment prepare hook returned error (continuing with DOM poll): {e}");
        }

        // 2) 短轮询 DOM.querySelector，兼容 SPA 异步挂载 <input type="file">
        let deadline = tokio::time::Instant::now() + poll_timeout;
        let mut found_node_id: i64 = 0;

        loop {
            if let Ok(doc) = self
                .call("DOM.getDocument", json!({ "depth": -1, "pierce": true }))
                .await
            {
                if let Some(root_node_id) = doc.pointer("/root/nodeId").and_then(Value::as_i64) {
                    if let Ok(found) = self
                        .call(
                            "DOM.querySelector",
                            json!({
                                "nodeId": root_node_id,
                                "selector": selector
                            }),
                        )
                        .await
                    {
                        let node_id = found.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
                        if node_id != 0 {
                            found_node_id = node_id;
                            break;
                        }
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        if found_node_id == 0 {
            self.set_intercept_file_chooser_dialog(false).await;
            return Err(TransportError::ContextOverflow(format!(
                "file upload input `{selector}` not found on page after {}ms",
                poll_timeout.as_millis()
            )));
        }

        let set_res = self
            .call(
                "DOM.setFileInputFiles",
                json!({
                    "nodeId": found_node_id,
                    "files": files
                }),
            )
            .await;
        self.set_intercept_file_chooser_dialog(false).await;
        set_res?;
        Ok(())
    }

    /// 优先使用 CDP Input.insertText + 真实 Enter 键发送文本（超长文本自动分片注入，避免单帧卡顿）
    pub async fn insert_text_and_enter(&self, text: &str) -> Result<(), TransportError> {
        const INSERT_CHUNK_CHARS: usize = 4000;
        if text.chars().count() <= INSERT_CHUNK_CHARS {
            self.call("Input.insertText", json!({ "text": text }))
                .await?;
        } else {
            let mut start = 0usize;
            let mut count = 0usize;
            for (idx, _) in text.char_indices() {
                if count == INSERT_CHUNK_CHARS {
                    let piece = &text[start..idx];
                    self.call("Input.insertText", json!({ "text": piece }))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(12)).await;
                    start = idx;
                    count = 0;
                }
                count += 1;
            }
            if start < text.len() {
                self.call("Input.insertText", json!({ "text": &text[start..] }))
                    .await?;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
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
