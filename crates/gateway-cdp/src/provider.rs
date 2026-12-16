use gateway_core::TransportError;
use gateway_prompt::PromptProfile;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTier {
    Tier1Dedicated,
    Tier2GenericSse,
    Tier3DomFallback,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// 超长时优先分段直发（不依赖网页文件上传）
    #[default]
    Chunked,
    /// 超长时打包为 .md 附件上传
    Attachment,
    /// 超长时直接报错
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    #[serde(default)]
    pub supports_attachments: bool,
    #[serde(default = "default_max_attachments")]
    pub max_attachments_per_turn: usize,
    #[serde(default = "default_max_inline")]
    pub max_inline_chars: usize,
    #[serde(default = "default_max_turn_inline")]
    pub max_turn_inline_chars: usize,
    #[serde(default)]
    pub delivery_mode: DeliveryMode,
    #[serde(default = "default_max_chunks")]
    pub max_chunks_per_turn: usize,
    #[serde(default)]
    pub supports_thinking_stream: bool,
    #[serde(default = "default_input_mode")]
    pub preferred_input_mode: String,
    #[serde(default)]
    pub file_input_selector: Option<String>,
    #[serde(default)]
    pub send_button_selector: Option<String>,
    #[serde(default = "default_attachment_ready_timeout_secs")]
    pub attachment_ready_timeout_secs: u64,
    #[serde(default = "default_new_chat_ready_timeout_ms")]
    pub new_chat_ready_timeout_ms: u64,
    #[serde(default)]
    pub prompt_profile: Option<PromptProfile>,
    #[serde(default)]
    pub prompt_template_path: Option<String>,
    /// 是否在新工具会话首轮启用静默握手预热（默认 true，mock 为 false）
    #[serde(default)]
    pub init_handshake: Option<bool>,
}

impl ProviderCapabilities {
    pub fn file_input_selector_or_default(&self) -> &str {
        self.file_input_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("input[type=\"file\"]")
    }

    pub fn send_button_selector_trimmed(&self) -> Option<&str> {
        self.send_button_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

fn default_max_attachments() -> usize {
    10
}
fn default_max_inline() -> usize {
    2500
}
fn default_max_turn_inline() -> usize {
    16000
}
fn default_max_chunks() -> usize {
    12
}
fn default_input_mode() -> String {
    "cdp_insert_text".into()
}
fn default_attachment_ready_timeout_secs() -> u64 {
    15
}
fn default_new_chat_ready_timeout_ms() -> u64 {
    3000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub tier: ProviderTier,
    pub home_url: String,
    #[serde(default)]
    pub url_patterns: Vec<String>,
    #[serde(default)]
    pub allow_tool_calling: bool,
    #[serde(default)]
    pub allow_iframes: bool,
    #[serde(default)]
    pub attach_workers: bool,
    pub capabilities: ProviderCapabilities,
}

#[derive(Debug, Clone)]
pub struct ProviderPlugin {
    pub manifest: ProviderManifest,
    pub hook_js: String,
    pub input_js: String,
    pub prompt_template: Option<String>,
    pub dir: PathBuf,
}

impl ProviderPlugin {
    pub fn load_from_dir(dir: &Path) -> Result<Self, TransportError> {
        let manifest_path = dir.join("manifest.json");
        let manifest_raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            TransportError::Fatal(format!("failed to read {}: {e}", manifest_path.display()))
        })?;
        let manifest: ProviderManifest = serde_json::from_str(&manifest_raw).map_err(|e| {
            TransportError::Fatal(format!("invalid manifest {}: {e}", manifest_path.display()))
        })?;

        if manifest.schema_version == 0 || manifest.id.trim().is_empty() || manifest.home_url.trim().is_empty() {
            return Err(TransportError::Fatal(format!(
                "invalid manifest {}: schema_version, id, and home_url must be non-empty",
                manifest_path.display()
            )));
        }
        if manifest.tier == ProviderTier::Unsupported {
            return Err(TransportError::UnsupportedCapability(format!(
                "provider `{}` is marked unsupported",
                manifest.id
            )));
        }
        let mut manifest = manifest;
        if manifest.tier == ProviderTier::Tier3DomFallback {
            manifest.allow_tool_calling = false;
        }

        let hook_js = std::fs::read_to_string(dir.join("hook.js")).map_err(|e| {
            TransportError::Fatal(format!("failed to read hook.js in {}: {e}", dir.display()))
        })?;
        let input_js = std::fs::read_to_string(dir.join("input.js")).map_err(|e| {
            TransportError::Fatal(format!("failed to read input.js in {}: {e}", dir.display()))
        })?;

        let prompt_template = match manifest
            .capabilities
            .prompt_template_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(rel) => {
                let candidate = Path::new(rel);
                let resolved = if candidate.is_absolute() || candidate.exists() {
                    candidate.to_path_buf()
                } else {
                    dir.join(candidate)
                };
                Some(std::fs::read_to_string(&resolved).map_err(|e| {
                    TransportError::Fatal(format!(
                        "failed to read prompt_template_path {}: {e}",
                        resolved.display()
                    ))
                })?)
            }
            None => None,
        };

        Ok(Self {
            manifest,
            hook_js,
            input_js,
            prompt_template,
            dir: dir.to_path_buf(),
        })
    }
}
