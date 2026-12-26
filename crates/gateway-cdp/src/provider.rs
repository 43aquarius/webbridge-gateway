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
    /// 启动与探活阶段执行插件完整性校验，尽早暴露损坏的 manifest 或空脚本
    pub fn validate(&self) -> Result<(), TransportError> {
        let id = self.manifest.id.trim();
        if self.manifest.schema_version == 0 {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{}`: schema_version must be >= 1",
                self.dir.display()
            )));
        }
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(TransportError::Fatal(format!(
                "invalid provider id `{}` in {}: must be non-empty ASCII [a-zA-Z0-9_-]",
                self.manifest.id,
                self.dir.display()
            )));
        }
        if self.manifest.name.trim().is_empty() {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: name must be non-empty"
            )));
        }
        let home = self.manifest.home_url.trim();
        if !home.starts_with("https://") && !home.starts_with("http://") {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: home_url `{home}` must start with http:// or https://"
            )));
        }
        if matches!(
            self.manifest.tier,
            ProviderTier::Tier1Dedicated | ProviderTier::Tier2GenericSse
        ) && self
            .manifest
            .url_patterns
            .iter()
            .all(|p| p.trim().is_empty())
        {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: url_patterns must contain at least one pattern"
            )));
        }
        if self.hook_js.trim().is_empty() {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: hook.js is empty"
            )));
        }
        if self.input_js.trim().is_empty() {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: input.js is empty"
            )));
        }
        if self.manifest.capabilities.max_inline_chars == 0
            || self.manifest.capabilities.max_turn_inline_chars == 0
            || self.manifest.capabilities.max_chunks_per_turn == 0
        {
            return Err(TransportError::Fatal(format!(
                "invalid provider `{id}`: max_inline_chars, max_turn_inline_chars, and max_chunks_per_turn must be > 0"
            )));
        }
        Ok(())
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self, TransportError> {
        let manifest_path = dir.join("manifest.json");
        let manifest_raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            TransportError::Fatal(format!("failed to read {}: {e}", manifest_path.display()))
        })?;
        let manifest: ProviderManifest = serde_json::from_str(&manifest_raw).map_err(|e| {
            TransportError::Fatal(format!("invalid manifest {}: {e}", manifest_path.display()))
        })?;

        if manifest.schema_version == 0
            || manifest.id.trim().is_empty()
            || manifest.home_url.trim().is_empty()
        {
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

        let plugin = Self {
            manifest,
            hook_js,
            input_js,
            prompt_template,
            dir: dir.to_path_buf(),
        };
        plugin.validate()?;
        Ok(plugin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plugin() -> ProviderPlugin {
        ProviderPlugin {
            manifest: ProviderManifest {
                schema_version: 1,
                id: "sample".into(),
                name: "Sample Provider".into(),
                tier: ProviderTier::Tier1Dedicated,
                home_url: "https://example.com/".into(),
                url_patterns: vec!["https://example.com/*".into()],
                allow_tool_calling: true,
                allow_iframes: false,
                attach_workers: false,
                capabilities: ProviderCapabilities {
                    supports_attachments: true,
                    max_attachments_per_turn: 5,
                    max_inline_chars: 2500,
                    max_turn_inline_chars: 16000,
                    delivery_mode: DeliveryMode::Chunked,
                    max_chunks_per_turn: 8,
                    supports_thinking_stream: true,
                    preferred_input_mode: "cdp_insert_text".into(),
                    file_input_selector: None,
                    send_button_selector: None,
                    attachment_ready_timeout_secs: 15,
                    new_chat_ready_timeout_ms: 3000,
                    prompt_profile: None,
                    prompt_template_path: None,
                    init_handshake: Some(true),
                },
            },
            hook_js: "(function(){})();".into(),
            input_js: "(function(){})();".into(),
            prompt_template: None,
            dir: PathBuf::from("providers/sample"),
        }
    }

    #[test]
    fn validate_accepts_well_formed_plugin() {
        assert!(sample_plugin().validate().is_ok());
    }

    #[test]
    fn validate_rejects_bad_home_url_and_empty_scripts() {
        let mut p = sample_plugin();
        p.manifest.home_url = "ftp://example.com/".into();
        assert!(p.validate().is_err());

        let mut p2 = sample_plugin();
        p2.hook_js = "   ".into();
        assert!(p2.validate().is_err());

        let mut p3 = sample_plugin();
        p3.manifest.url_patterns.clear();
        assert!(p3.validate().is_err());
    }

    #[test]
    fn validate_all_bundled_providers() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("providers");
        for name in ["deepseek", "doubao", "qwen", "yuanbao", "chatgpt", "claude", "mock"] {
            let dir = root.join(name);
            let plugin = ProviderPlugin::load_from_dir(&dir)
                .unwrap_or_else(|e| panic!("provider `{name}` failed validation: {e}"));
            assert_eq!(plugin.manifest.id, name);
        }
    }
}
