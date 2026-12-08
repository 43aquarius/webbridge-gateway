use async_trait::async_trait;
use axum::{
    response::{
        sse::{Event, Sse},
        Html,
    },
    routing::{get, post},
    Json, Router,
};
use clap::{Parser, Subcommand};
use gateway_cdp::{CdpWebTransport, ProviderPlugin};
use gateway_core::{
    CanonicalRequest, DisconnectPolicy, EventStream, ModelTransport, StopReason, StreamEvent,
    TokenAccuracy, TransportError,
};
use gateway_ingress::{build_router, replay::TurnManager, AppState, IngressConfig};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::info;

#[derive(Parser)]
#[command(name = "webbridge", about = "WebBridge Gateway - Phase 0/1 CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Phase 0: 启动抓包探测服务，验证 OpenCode 2.x 配置并保存真实 Header/Body 为 Golden Files
    Probe {
        #[arg(long, default_value = "127.0.0.1:18789")]
        bind: SocketAddr,
        #[arg(long, default_value = "./tests/fixtures/captured")]
        capture_dir: PathBuf,
        #[arg(long)]
        token: Option<String>,
    },
    /// Phase 1: 按 gateway.toml 启动网关并连接本地 CDP 调试浏览器
    Serve {
        #[arg(long, default_value = "./gateway.example.toml")]
        config: PathBuf,
        #[arg(long)]
        capture_dir: Option<PathBuf>,
    },
    /// 启动本地 Mock AI 网页靶场（含 SSE 流、工具块输出、同源/跨域/动态 iframe 隔离测试）
    MockWeb {
        #[arg(long, default_value = "127.0.0.1:19999")]
        bind: SocketAddr,
    },
}

#[derive(Debug, Deserialize)]
struct FileConfig {
    server: ServerSection,
    cdp: CdpSection,
    #[serde(default)]
    models: HashMap<String, ModelSection>,
}

#[derive(Debug, Deserialize)]
struct ServerSection {
    bind: String,
    #[serde(default)]
    auth_token_env: Option<String>,
    #[serde(default = "default_heartbeat")]
    sse_heartbeat_secs: u64,
    #[serde(default)]
    on_client_disconnect: DisconnectPolicy,
    #[serde(default = "default_grace")]
    reconnect_grace_secs: u64,
    #[serde(default = "default_ttl")]
    idempotency_ttl_secs: u64,
    #[serde(default = "default_buf")]
    max_replay_buffer_bytes: usize,
}

#[derive(Debug, Deserialize)]
struct CdpSection {
    debug_base_url: String,
    provider_dir: PathBuf,
    default_provider: String,
}

#[derive(Debug, Deserialize)]
struct ModelSection {
    provider: String,
}

fn default_heartbeat() -> u64 {
    10
}
fn default_grace() -> u64 {
    15
}
fn default_ttl() -> u64 {
    60
}
fn default_buf() -> usize {
    4 * 1024 * 1024
}

/// Phase 0 探测用本地回显 Transport：把收到的关键 Identity 头回显给 OpenCode，直观验证配置
struct ProbeEchoTransport;

#[async_trait]
impl ModelTransport for ProbeEchoTransport {
    fn id(&self) -> &str {
        "probe-echo"
    }

    async fn send(
        &self,
        req: CanonicalRequest,
        _cancel: CancellationToken,
    ) -> Result<EventStream, TransportError> {
        let summary = format!(
            "[WebBridge Phase 0 Probe OK]\nmodel={}\nsession_id={:?}\nparent_session_id={:?}\nagent_id={:?}\ncache_affinity_key={:?}\nclient_kind={:?}\ntools_count={}\nmessages_count={}",
            req.model,
            req.identity.session_id,
            req.identity.parent_session_id,
            req.identity.agent_id,
            req.identity.cache_affinity_key,
            req.identity.client_kind,
            req.tools.len(),
            req.messages.len(),
        );
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let _ = tx.send(Ok(StreamEvent::TextDelta(summary))).await;
            let _ = tx
                .send(Ok(StreamEvent::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,gateway_cdp=debug,gateway_ingress=debug".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Probe {
            bind,
            capture_dir,
            token,
        } => {
            let env_token = token.or_else(|| std::env::var("WEBBRIDGE_TOKEN").ok());
            let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
            let echo: Arc<dyn ModelTransport> = Arc::new(ProbeEchoTransport);
            transports.insert("web/deepseek".into(), Arc::clone(&echo));
            transports.insert("web/mock".into(), Arc::clone(&echo));

            let state = AppState {
                config: IngressConfig {
                    expected_bearer_token: env_token,
                    capture_dir: Some(capture_dir.clone()),
                    ..Default::default()
                },
                transports: Arc::new(transports),
                default_model: "web/deepseek".into(),
                turns: Arc::new(TurnManager::new(Duration::from_secs(60))),
            };

            info!(%bind, capture_dir = %capture_dir.display(), "Starting Phase 0 Probe server");
            let listener = tokio::net::TcpListener::bind(bind).await?;
            axum::serve(listener, build_router(state)).await?;
        }
        Commands::Serve {
            config,
            capture_dir,
        } => {
            let raw = std::fs::read_to_string(&config)?;
            let cfg: FileConfig = toml::from_str(&raw)?;
            let expected_token = cfg
                .server
                .auth_token_env
                .as_deref()
                .and_then(|k| std::env::var(k).ok())
                .filter(|v| !v.is_empty());

            let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
            for (model_id, m) in &cfg.models {
                let pdir = cfg.cdp.provider_dir.join(&m.provider);
                let plugin = ProviderPlugin::load_from_dir(&pdir)?;
                let tr = Arc::new(CdpWebTransport::new(
                    cfg.cdp.debug_base_url.clone(),
                    plugin,
                ));
                transports.insert(model_id.clone(), tr);
            }

            let default_model = cfg
                .models
                .keys()
                .find(|k| cfg.models[*k].provider == cfg.cdp.default_provider)
                .cloned()
                .or_else(|| cfg.models.keys().next().cloned())
                .unwrap_or_else(|| "web/deepseek".into());

            let state = AppState {
                config: IngressConfig {
                    expected_bearer_token: expected_token,
                    sse_heartbeat: Duration::from_secs(cfg.server.sse_heartbeat_secs),
                    disconnect_policy: cfg.server.on_client_disconnect,
                    reconnect_grace: Duration::from_secs(cfg.server.reconnect_grace_secs),
                    idempotency_ttl: Duration::from_secs(cfg.server.idempotency_ttl_secs),
                    max_replay_buffer_bytes: cfg.server.max_replay_buffer_bytes,
                    capture_dir,
                },
                transports: Arc::new(transports),
                default_model,
                turns: Arc::new(TurnManager::new(Duration::from_secs(
                    cfg.server.idempotency_ttl_secs,
                ))),
            };

            let addr: SocketAddr = cfg.server.bind.parse()?;
            info!(%addr, cdp = %cfg.cdp.debug_base_url, "Starting WebBridge Gateway (Phase 1)");
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, build_router(state)).await?;
        }
        Commands::MockWeb { bind } => {
            let app = Router::new()
                .route("/", get(mock_web_page))
                .route("/same-origin-frame", get(mock_same_origin_iframe))
                .route("/api/mock/completion", post(mock_completion_sse));
            info!(%bind, "Starting Mock Web Target (with SSE + 3 iframe isolation tests)");
            let listener = tokio::net::TcpListener::bind(bind).await?;
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}

async fn mock_web_page() -> Html<&'static str> {
    Html(include_str!("../../../tests/mock_web_server/index.html"))
}

async fn mock_same_origin_iframe() -> Html<&'static str> {
    Html(
        r#"<!doctype html><html><body>
        <p>Same-Origin Iframe</p>
        <script>
          window.__iframeHasBinding = typeof window.__wbEmit === 'function';
          parent.postMessage({ type: 'same-origin-check', hasBinding: window.__iframeHasBinding }, '*');
        </script>
        </body></html>"#,
    )
}

async fn mock_completion_sse(
    Json(body): Json<Value>,
) -> Sse<ReceiverStream<Result<Event, Infallible>>> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        // 如果 prompt 包含工具协议 nonce 且还没有 tool result，则模拟输出一个 read_file 工具调用
        let nonce = extract_nonce(&prompt);
        let reply = if let (Some(n), false) = (nonce, prompt.contains("<wb_result")) {
            format!(
                "我先读取 `Cargo.toml` 确认配置。\n<wb_call_{n} name=\"read_file\">\n{{\"path\": \"Cargo.toml\"}}\n</wb_call_{n}>"
            )
        } else {
            "已收到工具结果，Mock 网页端到端闭环验证成功！".to_string()
        };

        let chars: Vec<char> = reply.chars().collect();
        for chunk in chars.chunks(4) {
            let s: String = chunk.iter().collect();
            let ev = Event::default().data(json!({ "type": "delta", "text": s }).to_string());
            if tx.send(Ok(ev)).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = tx
            .send(Ok(Event::default().data(json!({ "type": "done" }).to_string())))
            .await;
    });
    Sse::new(ReceiverStream::new(rx))
}

fn extract_nonce(prompt: &str) -> Option<String> {
    let marker = "<wb_call_";
    let start = prompt.find(marker)? + marker.len();
    let rest = &prompt[start..];
    let token: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if token.len() == 32 {
        Some(token)
    } else {
        None
    }
}
