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
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "webbridge",
    about = "WebBridge Gateway - Bridge AI Web Sessions (DeepSeek / Yuanbao) to OpenAI API"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 一键启动：自动拉起持久化调试浏览器并启动多标签页路由网关（开箱即用推荐）
    Up {
        #[arg(long, default_value = "./gateway.toml")]
        config: PathBuf,
        #[arg(long)]
        browser: Option<PathBuf>,
        #[arg(long)]
        user_data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        no_browser: bool,
        #[arg(long)]
        capture_dir: Option<PathBuf>,
    },
    /// 按配置文件启动网关（连接已打开的本地 CDP 调试浏览器）
    Serve {
        #[arg(long, default_value = "./gateway.toml")]
        config: PathBuf,
        #[arg(long)]
        capture_dir: Option<PathBuf>,
    },
    /// 抓包探测模式：验证 OpenCode 配置并保存脱敏后的真实 Header/Body 为 Golden Files
    Probe {
        #[arg(long, default_value = "127.0.0.1:18789")]
        bind: SocketAddr,
        #[arg(long, default_value = "./tests/fixtures/captured")]
        capture_dir: PathBuf,
        #[arg(long)]
        token: Option<String>,
    },
    /// 启动本地 Mock AI 网页靶场（含 SSE 流、工具块输出、附件上传与 iframe 隔离测试）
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
    #[serde(default)]
    user_data_dir: Option<PathBuf>,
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

fn resolve_config_path(requested: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if requested.exists() {
        return Ok(requested.to_path_buf());
    }
    let fallback = PathBuf::from("./gateway.example.toml");
    if requested == Path::new("./gateway.toml") && fallback.exists() {
        info!("gateway.toml not found; falling back to ./gateway.example.toml");
        return Ok(fallback);
    }
    Err(format!("config file not found: {}", requested.display()).into())
}

fn parse_cdp_port(debug_base_url: &str) -> u16 {
    debug_base_url
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(9222)
}

async fn is_cdp_ready(debug_base_url: &str) -> bool {
    let url = format!("{}/json/version", debug_base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build();
    let Ok(c) = client else {
        return false;
    };
    matches!(c.get(&url).send().await, Ok(r) if r.status().is_success())
}

fn detect_browser_executable(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }

    #[cfg(target_os = "windows")]
    let candidates: Vec<PathBuf> = {
        let mut v = vec![
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            v.push(PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe"));
            v.push(PathBuf::from(&local).join(r"Microsoft\Edge\Application\msedge.exe"));
        }
        v
    };

    #[cfg(target_os = "macos")]
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
    ];

    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from("/usr/bin/google-chrome"),
        PathBuf::from("/usr/bin/google-chrome-stable"),
        PathBuf::from("/usr/bin/chromium"),
        PathBuf::from("/usr/bin/chromium-browser"),
        PathBuf::from("/usr/bin/microsoft-edge"),
    ];

    candidates.into_iter().find(|p| p.exists())
}

async fn ensure_debug_browser(
    debug_base_url: &str,
    browser_override: Option<&Path>,
    user_data_dir: &Path,
    initial_urls: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    if is_cdp_ready(debug_base_url).await {
        info!(cdp = %debug_base_url, "Detected running debug browser; reusing existing CDP session");
        return Ok(());
    }

    let Some(browser) = detect_browser_executable(browser_override) else {
        warn!(
            cdp = %debug_base_url,
            "No Chrome/Edge/Chromium executable found automatically; please start a debug browser manually on this port"
        );
        return Ok(());
    };

    std::fs::create_dir_all(user_data_dir)?;
    let abs_profile = std::fs::canonicalize(user_data_dir).unwrap_or_else(|_| user_data_dir.to_path_buf());
    let port = parse_cdp_port(debug_base_url);

    let mut cmd = Command::new(&browser);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", abs_profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check");
    for url in initial_urls {
        cmd.arg(url);
    }

    info!(
        browser = %browser.display(),
        port,
        profile = %abs_profile.display(),
        urls = ?initial_urls,
        "Launching persistent debug browser"
    );
    cmd.spawn()?;

    for _ in 0..30 {
        if is_cdp_ready(debug_base_url).await {
            info!(cdp = %debug_base_url, "Debug browser CDP port is ready");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    warn!(
        cdp = %debug_base_url,
        "Browser launched but CDP port did not respond within 15s; gateway will retry on first request"
    );
    Ok(())
}

/// 探测用本地回显 Transport：把收到的关键 Identity 头回显给 OpenCode，直观验证配置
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
            "[WebBridge Probe OK]\nmodel={}\nsession_id={:?}\nparent_session_id={:?}\nagent_id={:?}\ncache_affinity_key={:?}\nclient_kind={:?}\ntools_count={}\nmessages_count={}",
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

async fn run_gateway(
    cfg: FileConfig,
    capture_dir: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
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

    let registered_models: Vec<String> = {
        let mut keys: Vec<String> = transports.keys().cloned().collect();
        keys.sort();
        keys
    };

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
        default_model: default_model.clone(),
        turns: Arc::new(TurnManager::new(Duration::from_secs(
            cfg.server.idempotency_ttl_secs,
        ))),
    };

    let addr: SocketAddr = cfg.server.bind.parse()?;
    info!(
        %addr,
        cdp = %cfg.cdp.debug_base_url,
        default_model = %default_model,
        models = ?registered_models,
        "Starting WebBridge Gateway"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, build_router(state)).await?;
    Ok(())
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
        Commands::Up {
            config,
            browser,
            user_data_dir,
            no_browser,
            capture_dir,
        } => {
            let cfg_path = resolve_config_path(&config)?;
            let raw = std::fs::read_to_string(&cfg_path)?;
            let cfg: FileConfig = toml::from_str(&raw)?;

            if !no_browser {
                let mut urls = Vec::new();
                for m in cfg.models.values() {
                    if m.provider == "mock" {
                        continue;
                    }
                    let pdir = cfg.cdp.provider_dir.join(&m.provider);
                    if let Ok(plugin) = ProviderPlugin::load_from_dir(&pdir) {
                        if !urls.contains(&plugin.manifest.home_url) {
                            urls.push(plugin.manifest.home_url);
                        }
                    }
                }
                let profile_dir = user_data_dir
                    .or_else(|| cfg.cdp.user_data_dir.clone())
                    .unwrap_or_else(|| PathBuf::from("./.webbridge-profile"));
                ensure_debug_browser(
                    &cfg.cdp.debug_base_url,
                    browser.as_deref(),
                    &profile_dir,
                    &urls,
                )
                .await?;
            }

            run_gateway(cfg, capture_dir).await?;
        }
        Commands::Serve {
            config,
            capture_dir,
        } => {
            let cfg_path = resolve_config_path(&config)?;
            let raw = std::fs::read_to_string(&cfg_path)?;
            let cfg: FileConfig = toml::from_str(&raw)?;
            run_gateway(cfg, capture_dir).await?;
        }
        Commands::Probe {
            bind,
            capture_dir,
            token,
        } => {
            let env_token = token.or_else(|| std::env::var("WEBBRIDGE_TOKEN").ok());
            let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
            let echo: Arc<dyn ModelTransport> = Arc::new(ProbeEchoTransport);
            transports.insert("web/deepseek".into(), Arc::clone(&echo));
            transports.insert("web/yuanbao".into(), Arc::clone(&echo));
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

            info!(%bind, capture_dir = %capture_dir.display(), "Starting WebBridge Probe server");
            let listener = tokio::net::TcpListener::bind(bind).await?;
            axum::serve(listener, build_router(state)).await?;
        }
        Commands::MockWeb { bind } => {
            let app = Router::new()
                .route("/", get(mock_web_page))
                .route("/same-origin-frame", get(mock_same_origin_iframe))
                .route("/api/mock/completion", post(mock_completion_sse));
            info!(%bind, "Starting Mock Web Target (SSE + attachments + iframe isolation)");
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
    let attachment_name = body
        .get("attachment_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let attachment_text = body
        .get("attachment_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let combined = if attachment_text.is_empty() {
        prompt.clone()
    } else {
        format!("{attachment_text}\n{prompt}")
    };

    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        let nonce = extract_nonce(&combined);
        let reply = if let (Some(n), false) = (nonce, combined.contains("<wb_result")) {
            let prefix = if !attachment_name.is_empty() {
                format!("[attachment_received:{attachment_name}] 我先读取 `Cargo.toml` 确认配置。\n")
            } else {
                "我先读取 `Cargo.toml` 确认配置。\n".to_string()
            };
            format!(
                "{prefix}<wb_call_{n} name=\"read_file\">\n{{\"path\": \"Cargo.toml\"}}\n</wb_call_{n}>"
            )
        } else if combined.contains("<wb_result") {
            "已收到工具结果，Mock 网页端到端闭环验证成功！".to_string()
        } else {
            "你好！Mock 网页普通对话响应正常。".to_string()
        };

        let chars: Vec<char> = reply.chars().collect();
        for chunk in chars.chunks(6) {
            let s: String = chunk.iter().collect();
            let ev = Event::default().data(json!({ "type": "delta", "text": s }).to_string());
            if tx.send(Ok(ev)).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(12)).await;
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
