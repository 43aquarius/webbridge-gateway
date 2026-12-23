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
use gateway_cdp::{CdpSession, CdpTransportOptions, CdpWebTransport, ProviderPlugin};
use gateway_core::{
    CanonicalRequest, DisconnectPolicy, EventStream, ModelTransport, StopReason, StreamEvent,
    TokenAccuracy, ToolParsePolicy, TransportError,
};
use gateway_ingress::{
    build_router, replay::TurnManager, AppState, IngressConfig, ProviderReloader,
};
use gateway_prompt::PromptProfile;
use gateway_scheduler::{SchedulerConfig, StabilityScheduler};
use gateway_session::{SessionStore, SnapshotMode, StorageConfig};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
    about = "WebBridge Gateway - Bridge AI Web Sessions (DeepSeek / Yuanbao / Qwen / Doubao) to OpenAI/Anthropic API"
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
    /// 抓包探测模式（默认）或本地自检模式（--check：检查浏览器/Profile/CDP/登录态/关键元素）
    Probe {
        /// 执行本地自检（浏览器路径、Profile 锁、CDP 连通性、各 Provider 登录态与关键元素）
        #[arg(long, default_value_t = false)]
        check: bool,
        #[arg(long, default_value = "./gateway.toml")]
        config: PathBuf,
        #[arg(long)]
        browser: Option<PathBuf>,
        #[arg(long)]
        user_data_dir: Option<PathBuf>,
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
    parser: ParserSection,
    #[serde(default)]
    prompt: PromptSection,
    #[serde(default)]
    session: SessionSection,
    #[serde(default)]
    storage: StorageSection,
    #[serde(default)]
    scheduler: SchedulerConfig,
    #[serde(default)]
    models: HashMap<String, ModelSection>,
}

#[derive(Debug, Deserialize)]
struct SessionSection {
    #[serde(default = "default_max_tabs")]
    max_tabs_per_provider: usize,
    #[serde(default = "default_true")]
    redact_attachment_secrets: bool,
}

impl Default for SessionSection {
    fn default() -> Self {
        Self {
            max_tabs_per_provider: default_max_tabs(),
            redact_attachment_secrets: true,
        }
    }
}

#[derive(Debug, Deserialize)]
struct StorageSection {
    #[serde(default = "default_sqlite_path")]
    sqlite_path: String,
    #[serde(default)]
    snapshot_mode: SnapshotMode,
    #[serde(default = "default_snapshot_ttl")]
    snapshot_ttl_secs: u64,
    #[serde(default)]
    hash_session_ids_in_db: bool,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self {
            sqlite_path: default_sqlite_path(),
            snapshot_mode: SnapshotMode::MemoryOnly,
            snapshot_ttl_secs: default_snapshot_ttl(),
            hash_session_ids_in_db: false,
        }
    }
}

fn default_max_tabs() -> usize {
    4
}
fn default_true() -> bool {
    true
}
fn default_sqlite_path() -> String {
    "./data/webbridge.db".into()
}
fn default_snapshot_ttl() -> u64 {
    86_400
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
    #[serde(default)]
    browser_path: Option<PathBuf>,
    #[serde(default)]
    debug_unknown_sse: bool,
}

#[derive(Debug, Default, Deserialize)]
struct ParserSection {
    #[serde(default)]
    tool_parse_policy: ToolParsePolicy,
}

#[derive(Debug, Default, Deserialize)]
struct ProviderPromptOverride {
    #[serde(default)]
    profile: Option<PromptProfile>,
    #[serde(default)]
    template_path: Option<PathBuf>,
    #[serde(default)]
    init_handshake: Option<bool>,
    #[serde(default)]
    handshake_max_retries: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptSection {
    /// 全局提示词风格覆盖（留空则尊重各 Provider manifest.json 的默认预设，如 yuanbao=scenario、deepseek=standard）
    #[serde(default)]
    profile: Option<PromptProfile>,
    /// 全局自定义提示词模板文件路径（可选）
    #[serde(default)]
    template_path: Option<PathBuf>,
    /// 是否在新工具会话首轮启用静默握手预热（留空默认跟随 Provider manifest，yuanbao/deepseek 为 true）
    #[serde(default)]
    init_handshake: Option<bool>,
    /// 握手预热未输出合规 JSON 代码块时的最大自动纠偏次数（默认 1）
    #[serde(default)]
    handshake_max_retries: Option<usize>,
    /// 按 Provider ID 细粒度覆盖，例如 [prompt.providers.yuanbao]
    #[serde(default)]
    providers: HashMap<String, ProviderPromptOverride>,
}

#[derive(Debug, Deserialize)]
struct ModelSection {
    provider: String,
    #[serde(default)]
    web_model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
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

fn find_profile_lock_files(profile_dir: &Path) -> Vec<String> {
    let lock_names = ["SingletonLock", "SingletonSocket", "SingletonCookie", "lockfile"];
    let mut found = Vec::new();
    for name in lock_names {
        if profile_dir.join(name).exists() {
            found.push(name.to_string());
        }
    }
    found
}


fn expand_path_vars(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    let mut expanded = trimmed.to_string();
    for var in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME", "XDG_DATA_HOME"] {
        if let Ok(val) = std::env::var(var) {
            expanded = expanded
                .replace(&format!("%{var}%"), &val)
                .replace(&format!("${var}"), &val)
                .replace(&format!("${{{var}}}"), &val);
        }
    }
    PathBuf::from(expanded)
}

/// 系统级固定全局默认浏览器 Profile 路径（避免每次换版本或工作目录重复生成 `.webbridge-profile`）
fn default_global_user_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("webbridge-gateway").join("profile");
            }
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(".webbridge-gateway").join("profile");
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("webbridge-gateway")
                    .join("profile");
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("webbridge-gateway").join("profile");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("webbridge-gateway")
                    .join("profile");
            }
        }
    }
    PathBuf::from("./.webbridge-profile")
}

/// 解析最终生效的浏览器 Profile 目录，优先级：
/// 1. CLI `--user-data-dir`
/// 2. 环境变量 `WEBBRIDGE_USER_DATA_DIR`
/// 3. `gateway.toml` 中 `[cdp].user_data_dir`
/// 4. 系统级固定全局默认路径（`%LOCALAPPDATA%\webbridge-gateway\profile` 等）
fn resolve_user_data_dir(cli_override: Option<&Path>, cfg_override: Option<&Path>) -> PathBuf {
    if let Some(p) = cli_override {
        let s = p.to_string_lossy();
        if !s.trim().is_empty() {
            return expand_path_vars(&s);
        }
    }
    if let Ok(env_dir) = std::env::var("WEBBRIDGE_USER_DATA_DIR") {
        if !env_dir.trim().is_empty() {
            return expand_path_vars(&env_dir);
        }
    }
    if let Some(p) = cfg_override {
        let s = p.to_string_lossy();
        if !s.trim().is_empty() {
            return expand_path_vars(&s);
        }
    }
    default_global_user_data_dir()
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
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
            "No Chrome/Edge/Chromium executable found automatically; pass `--browser <path>` or set `cdp.browser_path` in gateway.toml"
        );
        return Ok(());
    };

    std::fs::create_dir_all(user_data_dir)?;
    let abs_profile = strip_windows_verbatim_prefix(
        std::fs::canonicalize(user_data_dir).unwrap_or_else(|_| user_data_dir.to_path_buf()),
    );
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

/// 本地自检模式：检测浏览器路径、Profile 锁状态、CDP 连通性及各 Provider 登录态与关键 DOM/钩子状态
async fn run_probe_check(
    config_path: &Path,
    browser_cli: Option<&Path>,
    user_data_dir_cli: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("=== WebBridge Gateway 本地自检 (probe --check) ===");

    let cfg_path = resolve_config_path(config_path)?;
    let raw = std::fs::read_to_string(&cfg_path)?;
    let cfg: FileConfig = toml::from_str(&raw)?;
    println!("[INFO] 配置文件: {}", cfg_path.display());

    // 1) 浏览器可执行文件检查
    let browser_override = browser_cli.or(cfg.cdp.browser_path.as_deref());
    match detect_browser_executable(browser_override) {
        Some(path) => println!("[OK]   浏览器可执行文件: {}", path.display()),
        None => {
            if let Some(explicit) = browser_override {
                println!(
                    "[FAIL] 显式指定的浏览器路径不存在: {}（请检查 --browser 或 cdp.browser_path）",
                    explicit.display()
                );
            } else {
                println!(
                    "[WARN] 未在默认路径找到 Chrome/Edge/Chromium；请使用 `--browser <path>` 或在 gateway.toml 中配置 `cdp.browser_path`"
                );
            }
        }
    }

    // 2) Profile 目录与锁冲突检查
    let profile_dir = resolve_user_data_dir(user_data_dir_cli, cfg.cdp.user_data_dir.as_deref());
    let cdp_ready = is_cdp_ready(&cfg.cdp.debug_base_url).await;
    let lock_files = find_profile_lock_files(&profile_dir);
    if !profile_dir.exists() {
        println!(
            "[INFO] Profile 目录尚未创建（首次启动 `webbridge up` 时会自动创建）: {}",
            profile_dir.display()
        );
    } else if !lock_files.is_empty() && !cdp_ready {
        println!(
            "[WARN] Profile 目录存在锁文件 {:?}，但 CDP 端口 {} 未监听；可能有未带调试参数的浏览器进程占用了该目录: {}",
            lock_files,
            cfg.cdp.debug_base_url,
            profile_dir.display()
        );
    } else {
        println!(
            "[OK]   Profile 目录正常: {} (locks={:?})",
            profile_dir.display(),
            lock_files
        );
    }

    // 3) CDP 端口与标签页连通性检查
    if !cdp_ready {
        println!(
            "[FAIL] CDP 调试端口不可达: {}（请先运行 `webbridge up` 或启动带 `--remote-debugging-port` 的浏览器）",
            cfg.cdp.debug_base_url
        );
        return Ok(());
    }
    let targets = CdpSession::list_targets(&cfg.cdp.debug_base_url).await?;
    let page_targets: Vec<_> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.ws_url.is_some())
        .collect();
    println!(
        "[OK]   CDP 端口连通: {} (当前 page 标签页数: {})",
        cfg.cdp.debug_base_url,
        page_targets.len()
    );

    // 4) 逐一检查已配置 Provider 的登录态与关键元素连通性
    let mut seen_providers = HashSet::new();
    let mut provider_ids: Vec<String> = cfg.models.values().map(|m| m.provider.clone()).collect();
    provider_ids.sort();

    for pid in provider_ids {
        if !seen_providers.insert(pid.clone()) {
            continue;
        }
        let pdir = cfg.cdp.provider_dir.join(&pid);
        let plugin = match ProviderPlugin::load_from_dir(&pdir) {
            Ok(p) => p,
            Err(e) => {
                println!("[FAIL] Provider `{pid}` 加载失败: {e}");
                continue;
            }
        };

        let host_part = plugin
            .manifest
            .home_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or(&plugin.manifest.home_url);

        let matched: Vec<_> = page_targets
            .iter()
            .filter(|t| {
                t.url.contains(host_part)
                    || plugin.manifest.url_patterns.iter().any(|pat| {
                        let prefix = pat.trim_end_matches('*');
                        !prefix.is_empty() && t.url.starts_with(prefix)
                    })
            })
            .collect();

        if matched.is_empty() {
            println!(
                "[WARN] Provider `{pid}`: 当前浏览器未打开匹配标签页（home_url={}，首次请求时会自动打开）",
                plugin.manifest.home_url
            );
            continue;
        }
        if matched.len() > 1 {
            println!(
                "[WARN] Provider `{pid}`: 检测到 {} 个同源标签页，建议仅保留 1 个（将优先检查活跃页 id={}）",
                matched.len(),
                matched[0].id
            );
        }

        let target = matched[0];
        let Some(ws_url) = target.ws_url.as_deref() else {
            println!("[FAIL] Provider `{pid}`: 目标标签页缺少 webSocketDebuggerUrl");
            continue;
        };
        let session = match CdpSession::connect(ws_url).await {
            Ok(s) => s,
            Err(e) => {
                println!("[FAIL] Provider `{pid}`: CDP WebSocket 连接失败: {e}");
                continue;
            }
        };

        let file_sel = plugin.manifest.capabilities.file_input_selector_or_default();
        let send_sel = plugin
            .manifest
            .capabilities
            .send_button_selector_trimmed()
            .unwrap_or("");
        let probe_js = format!(
            r#"(function() {{
                const isVis = (el) => !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
                const href = String(location.href || '');
                const bodyText = String((document.body && document.body.innerText) || '').slice(0, 2000);
                const editorSels = ['.ql-editor[contenteditable="true"]', '#chat-input', 'textarea', 'div[contenteditable="true"]', '[role="textbox"]'];
                let editorFound = false;
                for (const s of editorSels) {{
                    if (isVis(document.querySelector(s))) {{ editorFound = true; break; }}
                }}
                const sendSel = {send_sel_json};
                let sendFound = false;
                if (sendSel) {{
                    sendFound = isVis(document.querySelector(sendSel));
                }}
                if (!sendFound) {{
                    for (const el of document.querySelectorAll('button, div[role="button"]')) {{
                        if (!isVis(el)) continue;
                        const lb = (el.getAttribute('aria-label') || el.getAttribute('title') || el.textContent || '').trim().toLowerCase();
                        if (lb === '发送' || lb === 'send') {{ sendFound = true; break; }}
                    }}
                }}
                const fileSel = {file_sel_json};
                const fileInputPresent = Boolean(document.querySelector(fileSel));
                let newChatFound = isVis(document.getElementById('new-chat-btn'));
                if (!newChatFound) {{
                    for (const el of document.querySelectorAll('button, div[role="button"], a')) {{
                        if (!isVis(el)) continue;
                        const lb = (el.getAttribute('aria-label') || el.getAttribute('title') || el.textContent || '').trim().toLowerCase();
                        if (lb === '新建对话' || lb === '开启新对话' || lb === '新对话' || lb === 'new chat') {{
                            newChatFound = true;
                            break;
                        }}
                    }}
                }}
                const loginUrlPattern = /\/(sign_in|signin|login|passport|auth)(\/|\?|$)/i.test(href);
                const loginTextHint = !editorFound && /(登录|扫码登录|手机号登录|sign in|log in)/i.test(bodyText);
                return {{
                    href,
                    is_login_page: loginUrlPattern || loginTextHint,
                    editor_found: editorFound,
                    send_button_found: sendFound,
                    file_input_present: fileInputPresent,
                    new_chat_button_found: newChatFound,
                    hooks: {{
                        focus: typeof window.__wbFocusInput === 'function',
                        submit: typeof window.__wbSubmitInput === 'function',
                        prepare_attach: typeof window.__wbPrepareAttachmentInput === 'function' || typeof window.__wbEnsureFileInputMounted === 'function',
                        wait_attach: typeof window.__wbWaitAttachmentReady === 'function',
                        new_chat: typeof window.__wbNewChat === 'function'
                    }}
                }};
            }})()"#,
            send_sel_json = serde_json::to_string(send_sel).unwrap(),
            file_sel_json = serde_json::to_string(file_sel).unwrap(),
        );

        match session.eval_in_context(None, &probe_js).await {
            Ok(val) => {
                let href = val.get("href").and_then(Value::as_str).unwrap_or("");
                let is_login = val
                    .get("is_login_page")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let editor = val
                    .get("editor_found")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let send_btn = val
                    .get("send_button_found")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let file_input = val
                    .get("file_input_present")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let new_chat_btn = val
                    .get("new_chat_button_found")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let hooks_ready = val
                    .pointer("/hooks/focus")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let status = if is_login {
                    "FAIL (处于登录页，请先手动登录)"
                } else if !editor {
                    "WARN (未检测到可见输入框)"
                } else {
                    "OK"
                };
                println!(
                    "[{status}] Provider `{pid}` | url={href} | editor={editor} | send_btn={send_btn} | file_input={file_input} | new_chat_btn={new_chat_btn} | hooks_injected={hooks_ready}"
                );
            }
            Err(e) => {
                println!("[FAIL] Provider `{pid}`: 页面探针执行失败: {e}");
            }
        }
    }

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

    let debug_sse_env = std::env::var("WEBBRIDGE_DEBUG_SSE")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let global_prompt_template = match cfg.prompt.template_path.as_ref() {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
            format!(
                "failed to read [prompt].template_path {}: {e}",
                path.display()
            )
        })?),
        None => None,
    };

    let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
    let mut reload_targets: Vec<Arc<CdpWebTransport>> = Vec::new();
    for (model_id, m) in &cfg.models {
        let pdir = cfg.cdp.provider_dir.join(&m.provider);
        let plugin = ProviderPlugin::load_from_dir(&pdir)?;
        let prov_override = cfg.prompt.providers.get(&m.provider);
        let provider_prompt_template = match prov_override.and_then(|o| o.template_path.as_ref()) {
            Some(path) => Some(std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "failed to read [prompt.providers.{}].template_path {}: {e}",
                    m.provider,
                    path.display()
                )
            })?),
            None => global_prompt_template.clone(),
        };
        let transport_opts = CdpTransportOptions {
            tool_parse_policy: cfg.parser.tool_parse_policy,
            debug_unknown_sse: cfg.cdp.debug_unknown_sse || debug_sse_env,
            redact_attachment_secrets: cfg.session.redact_attachment_secrets,
            max_tabs_per_provider: cfg.session.max_tabs_per_provider.max(1),
            prompt_profile_override: prov_override
                .and_then(|o| o.profile)
                .or(cfg.prompt.profile),
            prompt_template_override: provider_prompt_template,
            init_handshake_override: prov_override
                .and_then(|o| o.init_handshake)
                .or(cfg.prompt.init_handshake),
            handshake_max_retries: prov_override
                .and_then(|o| o.handshake_max_retries)
                .or(cfg.prompt.handshake_max_retries)
                .unwrap_or(1),
            default_web_model: m.web_model.clone(),
            default_reasoning_effort: m
                .reasoning_effort
                .as_deref()
                .map(gateway_core::normalize_reasoning_effort),
        };
        let tr = Arc::new(CdpWebTransport::new_with_options(
            cfg.cdp.debug_base_url.clone(),
            plugin,
            transport_opts,
        ));
        reload_targets.push(Arc::clone(&tr));
        transports.insert(model_id.clone(), tr);
    }

    struct CdpProviderReloader {
        targets: Vec<Arc<CdpWebTransport>>,
    }

    #[async_trait]
    impl ProviderReloader for CdpProviderReloader {
        async fn reload_all(&self) -> Result<Vec<String>, String> {
            let mut reloaded = Vec::new();
            for tr in &self.targets {
                let id = tr.reload_plugin().await.map_err(|e| e.to_string())?;
                if !reloaded.contains(&id) {
                    reloaded.push(id);
                }
            }
            Ok(reloaded)
        }
    }

    let store = match SessionStore::open(StorageConfig {
        sqlite_path: cfg.storage.sqlite_path.clone(),
        snapshot_mode: cfg.storage.snapshot_mode,
        snapshot_ttl_secs: cfg.storage.snapshot_ttl_secs,
        hash_session_ids_in_db: cfg.storage.hash_session_ids_in_db,
    }) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            warn!(error = %e, "Failed to open SQLite audit store; continuing without persistence");
            None
        }
    };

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
        scheduler: Arc::new(StabilityScheduler::new(cfg.scheduler.clone())),
        store,
        reloader: Some(Arc::new(CdpProviderReloader {
            targets: reload_targets,
        })),
    };

    let addr: SocketAddr = cfg.server.bind.parse()?;
    info!(
        %addr,
        cdp = %cfg.cdp.debug_base_url,
        default_model = %default_model,
        models = ?registered_models,
        tool_parse_policy = ?cfg.parser.tool_parse_policy,
        debug_unknown_sse = cfg.cdp.debug_unknown_sse || debug_sse_env,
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
                let profile_dir =
                    resolve_user_data_dir(user_data_dir.as_deref(), cfg.cdp.user_data_dir.as_deref());
                let browser_override = browser.as_deref().or(cfg.cdp.browser_path.as_deref());
                ensure_debug_browser(&cfg.cdp.debug_base_url, browser_override, &profile_dir, &urls)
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
            check,
            config,
            browser,
            user_data_dir,
            bind,
            capture_dir,
            token,
        } => {
            if check {
                run_probe_check(&config, browser.as_deref(), user_data_dir.as_deref()).await?;
                return Ok(());
            }

            let env_token = token.or_else(|| std::env::var("WEBBRIDGE_TOKEN").ok());
            let mut transports: HashMap<String, Arc<dyn ModelTransport>> = HashMap::new();
            let echo: Arc<dyn ModelTransport> = Arc::new(ProbeEchoTransport);
            transports.insert("web/deepseek".into(), Arc::clone(&echo));
            transports.insert("web/yuanbao".into(), Arc::clone(&echo));
            transports.insert("web/qwen".into(), Arc::clone(&echo));
            transports.insert("web/doubao".into(), Arc::clone(&echo));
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
                scheduler: Arc::new(StabilityScheduler::new(SchedulerConfig::default())),
                store: None,
                reloader: None,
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


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_user_data_dir_respects_cli_and_cfg_overrides() {
        let cli_dir = PathBuf::from("/custom/cli/profile");
        let cfg_dir = PathBuf::from("/custom/cfg/profile");
        assert_eq!(
            resolve_user_data_dir(Some(&cli_dir), Some(&cfg_dir)),
            cli_dir
        );
        if std::env::var_os("WEBBRIDGE_USER_DATA_DIR").is_none() {
            assert_eq!(resolve_user_data_dir(None, Some(&cfg_dir)), cfg_dir);
            let default_dir = resolve_user_data_dir(None, None);
            assert!(
                default_dir.to_string_lossy().contains("webbridge-gateway")
                    || default_dir.to_string_lossy().contains(".webbridge-profile")
            );
        }
    }
}
