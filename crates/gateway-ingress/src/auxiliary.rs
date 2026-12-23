use gateway_core::{CanonicalRequest, ContentPart, Role};

/// 识别 OpenCode / Coding Harness 发出的后台标题生成或简短摘要辅助请求，
/// 防止此类无工具请求进入网页 AI 主标签页污染整个会话上下文。
pub fn detect_title_generation_request(req: &CanonicalRequest) -> bool {
    // 带工具定义的请求一定是主对话/代理循环，绝不短路
    if !req.tools.is_empty() {
        return false;
    }

    if let Some(cls) = req.identity.request_class.as_deref() {
        let cls_l = cls.to_ascii_lowercase();
        if cls_l.contains("title") || cls_l == "aux_summary" {
            return true;
        }
    }

    let mut sys_text = String::new();
    for b in &req.system_blocks {
        if !b.text.trim().is_empty() {
            sys_text.push_str(&b.text);
            sys_text.push('\n');
        }
    }
    for m in &req.messages {
        if m.role == Role::Developer {
            for p in &m.parts {
                if let ContentPart::Text { text, .. } = p {
                    sys_text.push_str(text);
                    sys_text.push('\n');
                }
            }
        }
    }

    if sys_text.trim().is_empty() {
        return false;
    }

    let lower = sys_text.to_ascii_lowercase();

    let strong_markers = [
        "title generator",
        "generate a title",
        "generate a short title",
        "generate a concise title",
        "thread title",
        "conversation title",
        "session title",
        "title for this conversation",
        "title for the conversation",
        "summarize the conversation into a title",
        "标题生成器",
        "生成对话标题",
        "生成简短标题",
        "会话标题",
    ];
    if strong_markers.iter().any(|m| lower.contains(m)) {
        return true;
    }

    // 组合特征：同时提到 title + 50 字符以内约束（OpenCode 默认 title prompt 特征）
    let has_title = lower.contains("title") || lower.contains("标题");
    let has_short_limit = lower.contains("<= 50 characters")
        || lower.contains("50 characters")
        || lower.contains("under 50")
        || lower.contains("max 50")
        || lower.contains("50字");
    if has_title && has_short_limit {
        return true;
    }

    false
}

/// 在网关本地根据最后一条用户消息提取简短标题（<= 50 字符），不经过浏览器标签页
pub fn generate_local_title(req: &CanonicalRequest) -> String {
    let raw = req
        .messages
        .iter()
        .rev()
        .filter(|m| m.role == Role::User)
        .find_map(|m| {
            let mut joined = String::new();
            for p in &m.parts {
                if let ContentPart::Text { text, .. } = p {
                    let t = text.trim();
                    if !t.is_empty() {
                        if !joined.is_empty() {
                            joined.push(' ');
                        }
                        joined.push_str(t);
                    }
                }
            }
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        })
        .unwrap_or_default();

    // 取第一条有效非空行，清理多余空白与常见前缀
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or("")
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '`' || c == '#' || c == '-');

    let collapsed: String = first_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    if collapsed.is_empty() {
        return "New Conversation".to_string();
    }

    let max_chars = 42;
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::{
        CanonicalMessage, IngressProtocol, ProtocolExtensions, ReasoningConfig, RequestIdentity,
        ResponseFormat, SamplingParams, SystemBlock, ToolChoice, ToolDef,
    };
    use serde_json::json;

    fn make_req(system: &str, user: &str, with_tools: bool) -> CanonicalRequest {
        CanonicalRequest {
            request_id: "req_1".into(),
            idempotency_key: None,
            identity: RequestIdentity::default(),
            protocol: IngressProtocol::OpenAiChat,
            model: "web/deepseek".into(),
            web_model: None,
            stream: false,
            system_blocks: vec![SystemBlock {
                text: system.into(),
                cache_control: None,
            }],
            messages: vec![CanonicalMessage {
                role: Role::User,
                parts: vec![ContentPart::Text {
                    text: user.into(),
                    citations: vec![],
                }],
                item_meta: None,
            }],
            tools: if with_tools {
                vec![ToolDef {
                    name: "read_file".into(),
                    description: "read".into(),
                    input_schema: json!({"type": "object"}),
                    raw_text_mode: false,
                }]
            } else {
                vec![]
            },
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: None,
            response_format: ResponseFormat::Text,
            sampling: SamplingParams::default(),
            reasoning: ReasoningConfig::default(),
            extensions: ProtocolExtensions::default(),
            raw_body_passthrough: None,
        }
    }

    #[test]
    fn detects_opencode_title_generator_prompt() {
        let req = make_req(
            "You are a title generator. Output a concise title in <= 50 characters.",
            "帮我把 Rust 网关改成支持腾讯元宝网页版",
            false,
        );
        assert!(detect_title_generation_request(&req));
        let title = generate_local_title(&req);
        assert!(title.chars().count() <= 50);
        assert!(title.contains("腾讯元宝"));
    }

    #[test]
    fn never_short_circuits_requests_with_tools() {
        let req = make_req(
            "You are a title generator. Output a concise title in <= 50 characters.",
            "hello",
            true,
        );
        assert!(!detect_title_generation_request(&req));
    }

    #[test]
    fn normal_chat_without_title_prompt_is_not_intercepted() {
        let req = make_req("You are a helpful coding assistant.", "Explain Rust lifetimes", false);
        assert!(!detect_title_generation_request(&req));
    }
}
