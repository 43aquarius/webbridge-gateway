use gateway_core::TransportError;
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
    pub supports_thinking_stream: bool,
    #[serde(default = "default_input_mode")]
    pub preferred_input_mode: String,
    #[serde(default)]
    pub file_input_selector: Option<String>,
    #[serde(default = "default_attachment_ready_timeout_secs")]
    pub attachment_ready_timeout_secs: u64,
}

impl ProviderCapabilities {
    pub fn file_input_selector_or_default(&self) -> &str {
        self.file_input_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("input[type=\"file\"]")
    }
}

fn default_max_attachments() -> usize {
    10
}
fn default_max_inline() -> usize {
    2500
}
fn default_max_turn_inline() -> usize {
    4500
}
fn default_input_mode() -> String {
    "cdp_insert_text".into()
}
fn default_attachment_ready_timeout_secs() -> u64 {
    15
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

        if manifest.tier == ProviderTier::Unsupported {
            return Err(TransportError::UnsupportedCapability(format!(
                "provider `{}` is marked unsupported",
                manifest.id
            )));
        }

        let hook_js = std::fs::read_to_string(dir.join("hook.js")).map_err(|e| {
            TransportError::Fatal(format!("failed to read hook.js in {}: {e}", dir.display()))
        })?;
        let input_js = std::fs::read_to_string(dir.join("input.js")).map_err(|e| {
            TransportError::Fatal(format!("failed to read input.js in {}: {e}", dir.display()))
        })?;

        Ok(Self {
            manifest,
            hook_js,
            input_js,
            dir: dir.to_path_buf(),
        })
    }
}
