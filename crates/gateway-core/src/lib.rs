use async_trait::async_trait;
use futures_core::Stream;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressProtocol {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenAccuracy {
    ProviderEstimated,
    LocalApproximate,
    RuntimeReported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectPolicy {
    GraceWindow,
    ImmediateAbort,
}

impl Default for DisconnectPolicy {
    fn default() -> Self {
        Self::GraceWindow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolParsePolicy {
    /// 严格校验：未知工具名、非法参数或未闭合工具块立即返回错误
    #[default]
    Strict,
    /// 容错降级：遇到未知工具名或无法解析的伪工具调用时降级为普通文本 content 返回
    FallbackToText,
}

/// 三层无损包络 IR：核心路由 + 完整规范载荷 + 协议专有扩展与透传体
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalRequest {
    pub request_id: String,
    pub idempotency_key: Option<String>,
    pub identity: RequestIdentity,
    pub protocol: IngressProtocol,
    pub model: String,
    /// 可选：在网页版 UI 内切换的目标模型名（如 DeepSeek / Hunyuan / Qwen3-Max）
    #[serde(default)]
    pub web_model: Option<String>,
    pub stream: bool,

    pub system_blocks: Vec<SystemBlock>,
    pub messages: Vec<CanonicalMessage>,
    pub tools: Vec<ToolDef>,
    pub tool_choice: ToolChoice,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: ResponseFormat,
    pub sampling: SamplingParams,
    pub reasoning: ReasoningConfig,

    pub extensions: ProtocolExtensions,
    pub raw_body_passthrough: Option<Value>,
}

/// 严格分离会话、代理、父子血缘、缓存亲和与用户作用域，禁止混用
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestIdentity {
    /// 独立会话/线程 ID (x-opencode-session-id / thread-id / x-claude-code-session-id / x-webbridge-session)
    pub session_id: Option<String>,
    /// 同会话内子代理 ID (x-claude-code-agent-id；主代理为 None，路由时归一为 "main")
    pub agent_id: Option<String>,
    /// 父代理 ID (x-claude-code-parent-agent-id)
    pub parent_agent_id: Option<String>,
    /// 直接父会话/父线程 ID (x-opencode-parent-session-id / x-codex-parent-thread-id)
    pub parent_session_id: Option<String>,
    /// 缓存亲和键 (X-Session-Id / x-session-affinity / Codex session-id / prompt_cache_key)
    pub cache_affinity_key: Option<String>,
    /// 请求类别提示 (x-claude-code-request-class)
    pub request_class: Option<String>,
    /// 用户/租户/工作区作用域
    pub user_scope: String,
    /// OpenAI Responses API 上一轮响应 ID
    pub previous_response_id: Option<String>,
    /// 客户端标识
    pub client_kind: Option<String>,
}

impl RequestIdentity {
    /// 规范化路由键：当存在原生 session_id 时，按 (user_scope, session_id, agent_id|"main") 唯一确定
    pub fn explicit_route_key(&self) -> Option<String> {
        let sid = self.session_id.as_deref()?.trim();
        if sid.is_empty() {
            return None;
        }
        let agent = self
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main");
        let mut hasher = Sha256::new();
        hasher.update(self.user_scope.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(sid.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(agent.as_bytes());
        Some(hex::encode(hasher.finalize()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    pub cache_control: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub role: Role,
    pub parts: Vec<ContentPart>,
    pub item_meta: Option<ItemMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemMetadata {
    pub item_id: Option<String>,
    pub status: Option<String>,
    pub raw_item: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
        #[serde(default)]
        citations: Vec<Value>,
    },
    Refusal {
        text: String,
    },
    Thinking {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ReasoningItem {
        id: Option<String>,
        summary: Vec<String>,
        encrypted_content: Option<String>,
    },
    CompactionBlock {
        raw: Value,
    },
    ImageBase64 {
        mime: String,
        data_b64: String,
        detail: Option<String>,
    },
    ImageUrl {
        url: String,
        detail: Option<String>,
    },
    Document {
        mime: String,
        filename: Option<String>,
        source: DocumentSource,
    },
    ToolCall {
        id: String,
        name: String,
        arguments_raw: String,
        #[serde(default)]
        raw_text_mode: bool,
    },
    ToolResult {
        call_id: String,
        name: Option<String>,
        content_blocks: Vec<ToolResultBlock>,
        #[serde(default)]
        is_error: bool,
    },
    Opaque {
        protocol: IngressProtocol,
        raw: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentSource {
    Base64 { data: String },
    Url { url: String },
    FileId { file_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultBlock {
    Text { text: String },
    ImageBase64 { mime: String, data_b64: String },
    Opaque { raw: Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// 原始 JSON Schema（内存中完整保留，用于严格校验）
    pub input_schema: Value,
    #[serde(default)]
    pub raw_text_mode: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Named { name: String },
    AllowedSet { names: Vec<String> },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        strict: Option<bool>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SamplingParams {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop_sequences: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReasoningConfig {
    pub enabled: Option<bool>,
    pub effort: Option<String>,
    pub budget_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProtocolExtensions {
    pub anthropic_version: Option<String>,
    #[serde(default)]
    pub anthropic_betas: Vec<String>,
    pub openai_store: Option<bool>,
    #[serde(default)]
    pub openai_include: Vec<String>,
    pub openai_background: Option<bool>,
    #[serde(default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StreamEvent {
    ThinkingDelta(String),
    TextDelta(String),
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    ToolCallEnd {
        index: usize,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        accuracy: TokenAccuracy,
    },
    Done {
        stop_reason: StopReason,
    },
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TransportError {
    #[error("rate limited (retry_after={retry_after_secs:?}s): {message}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },
    #[error("upstream overloaded: {0}")]
    UpstreamOverloaded(String),
    #[error("authentication required: {0}")]
    AuthRequired(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("manual verification required: {0}")]
    HumanCheckRequired(String),
    #[error("unsupported capability: {0}")]
    UnsupportedCapability(String),
    #[error("context limit reached: {0}")]
    ContextOverflow(String),
    #[error("stream interrupted: {0}")]
    StreamInterrupted(String),
    #[error("stream sequence gap detected: expected {expected}, got {got}")]
    StreamGapDetected { expected: u64, got: u64 },
    #[error("protocol parse failed: {0}")]
    ParseFailed(String),
    #[error("tool schema violation for `{tool}`: {reason}")]
    SchemaViolation { tool: String, reason: String },
    #[error("cancelled")]
    Cancelled,
    #[error("fatal transport error: {0}")]
    Fatal(String),
}

impl TransportError {
    pub fn should_retry_header(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::UpstreamOverloaded(_)
                | Self::StreamInterrupted(_)
                | Self::StreamGapDetected { .. }
        )
    }

    pub fn http_status_and_openai_type(&self) -> (u16, &'static str) {
        match self {
            Self::RateLimited { .. } => (429, "rate_limit_error"),
            Self::UpstreamOverloaded(_) => (503, "server_error"),
            Self::AuthRequired(_) => (401, "authentication_error"),
            Self::PermissionDenied(_) => (403, "permission_error"),
            Self::HumanCheckRequired(_) => (503, "service_unavailable"),
            Self::UnsupportedCapability(_) => (400, "invalid_request_error"),
            Self::ContextOverflow(_) => (400, "context_length_exceeded"),
            Self::StreamInterrupted(_) | Self::StreamGapDetected { .. } => (502, "server_error"),
            Self::ParseFailed(_) | Self::SchemaViolation { .. } => (502, "invalid_response_error"),
            Self::Cancelled => (499, "request_cancelled"),
            Self::Fatal(_) => (500, "server_error"),
        }
    }
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, TransportError>> + Send>>;

#[async_trait]
pub trait ModelTransport: Send + Sync {
    fn id(&self) -> &str;
    async fn send(
        &self,
        req: CanonicalRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream, TransportError>;
}


/// 归一化推理强度字符串（兼容 OpenAI reasoning_effort / Claude thinking / 中文习惯）
pub fn normalize_reasoning_effort(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "false" | "0" | "disabled" | "fast" | "instant" => "none".to_string(),
        "minimal" | "low" | "light" => "low".to_string(),
        "med" | "medium" | "balanced" | "normal" => "medium".to_string(),
        "high" | "deep" | "think" | "thinking" | "on" | "true" | "1" | "enabled" => "high".to_string(),
        "xhigh" | "max" | "ultra" => "max".to_string(),
        other => other.to_string(),
    }
}

/// 解析动态模型标识：`web/<provider>[/<web_model>][@<effort>]`
/// 返回 `(base_model, optional_web_model, optional_normalized_effort)`
pub fn parse_web_model_spec(raw: &str) -> (String, Option<String>, Option<String>) {
    let trimmed = raw.trim();
    let (model_part, effort) = match trimmed.rsplit_once('@') {
        Some((left, right)) if !left.is_empty() && !right.trim().is_empty() => {
            (left.trim(), Some(normalize_reasoning_effort(right)))
        }
        _ => (trimmed, None),
    };

    let parts: Vec<&str> = model_part.splitn(3, '/').collect();
    if parts.len() == 3 && parts[0] == "web" && !parts[1].is_empty() && !parts[2].trim().is_empty() {
        let base = format!("web/{}", parts[1]);
        let web_model = Some(parts[2].trim().to_string());
        (base, web_model, effort)
    } else {
        (model_part.to_string(), None, effort)
    }
}

/// 生成 128-bit (32 hex chars) 随机标识符，用于标签防碰撞分隔符或绑定辅助 secret
pub fn generate_128bit_hex() -> String {
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_main_and_subagent_produce_distinct_route_keys() {
        let main = RequestIdentity {
            session_id: Some("sess_123".into()),
            agent_id: None,
            user_scope: "user_a".into(),
            ..Default::default()
        };
        let sub = RequestIdentity {
            session_id: Some("sess_123".into()),
            agent_id: Some("agent_sub_1".into()),
            parent_agent_id: Some("main".into()),
            user_scope: "user_a".into(),
            ..Default::default()
        };
        assert_ne!(main.explicit_route_key(), sub.explicit_route_key());
    }

    #[test]
    fn nonce_is_128_bit_hex() {
        let n = generate_128bit_hex();
        assert_eq!(n.len(), 32);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn parses_web_model_and_effort_specs() {
        assert_eq!(
            parse_web_model_spec("web/yuanbao"),
            ("web/yuanbao".into(), None, None)
        );
        assert_eq!(
            parse_web_model_spec("web/deepseek@high"),
            ("web/deepseek".into(), None, Some("high".into()))
        );
        assert_eq!(
            parse_web_model_spec("web/yuanbao/deepseek@off"),
            ("web/yuanbao".into(), Some("deepseek".into()), Some("none".into()))
        );
        assert_eq!(
            parse_web_model_spec("web/qwen/qwen3-235b@max"),
            ("web/qwen".into(), Some("qwen3-235b".into()), Some("max".into()))
        );
    }
}
