use crate::provider::ProviderCapabilities;
use gateway_core::{CanonicalMessage, ContentPart, Role};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryPlan {
    /// 提示词未超限，直接写入网页输入框
    Inline(String),
    /// 提示词超过 max_turn_inline_chars 且站点支持附件上传：完整上下文落盘上传，输入框仅发简短当轮指令
    Attachment {
        attachment_filename: String,
        attachment_content: String,
        inline_prompt: String,
    },
    /// 超限且站点不支持附件上传：显式报错，绝不静默截断或卡死输入框
    ExceedsLimitNoAttachment {
        prompt_chars: usize,
        max_turn_inline_chars: usize,
    },
}

/// 根据 provider 能力与字数阈值决定本轮发送策略
pub fn plan_prompt_delivery(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
) -> DeliveryPlan {
    let prompt_chars = full_prompt.chars().count();
    let limit = caps.max_turn_inline_chars;

    if limit == 0 || prompt_chars <= limit {
        return DeliveryPlan::Inline(full_prompt.to_string());
    }

    if !caps.supports_attachments || caps.max_attachments_per_turn == 0 {
        return DeliveryPlan::ExceedsLimitNoAttachment {
            prompt_chars,
            max_turn_inline_chars: limit,
        };
    }

    let safe_id: String = turn_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(24)
        .collect();
    let suffix = if safe_id.is_empty() {
        "turn".to_string()
    } else {
        safe_id
    };
    let attachment_filename = format!("webbridge_context_{suffix}.md");

    let header = format!(
        "请完整阅读刚刚上传的附件 `{attachment_filename}`（其中包含系统指令、工具调用协议及完整对话上下文），并严格按附件中的标签格式完成本轮请求：\n\n"
    );
    let header_chars = header.chars().count();
    let budget = limit.saturating_sub(header_chars).max(64);
    let trimmed = latest_user_instruction.trim();
    let short_instruction = if trimmed.is_empty() {
        "请直接处理附件中的最新用户请求。".to_string()
    } else {
        truncate_chars(trimmed, budget)
    };

    let inline_prompt = format!("{header}{short_instruction}");

    DeliveryPlan::Attachment {
        attachment_filename,
        attachment_content: full_prompt.to_string(),
        inline_prompt,
    }
}

/// 提取最近一条用户消息或工具结果摘要，作为附件上传后的简短内联指令
pub fn extract_latest_turn_instruction(messages: &[CanonicalMessage]) -> String {
    for msg in messages.iter().rev() {
        if msg.role == Role::User {
            let mut buf = String::new();
            for p in &msg.parts {
                if let ContentPart::Text { text, .. } = p {
                    if !text.trim().is_empty() {
                        if !buf.is_empty() {
                            buf.push('\n');
                        }
                        buf.push_str(text.trim());
                    }
                }
            }
            if !buf.is_empty() {
                return buf;
            }
        }
    }
    if messages.last().map(|m| m.role) == Some(Role::Tool) {
        return "工具执行结果已写入附件，请继续根据附件中的工具结果完成下一步。".to_string();
    }
    String::new()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let take_n = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(take_n).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(supports_attachments: bool, max_turn_inline_chars: usize) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_attachments,
            max_attachments_per_turn: 5,
            max_inline_chars: 1000,
            max_turn_inline_chars,
            supports_thinking_stream: true,
            preferred_input_mode: "cdp_insert_text".into(),
            file_input_selector: Some("input[type=\"file\"]".into()),
            send_button_selector: None,
            attachment_ready_timeout_secs: 15,
            new_chat_ready_timeout_ms: 3000,
        }
    }

    #[test]
    fn short_prompt_stays_inline() {
        let plan = plan_prompt_delivery("hello world", "hello world", &caps(true, 100), "turn_1");
        assert_eq!(plan, DeliveryPlan::Inline("hello world".into()));
    }

    #[test]
    fn oversized_prompt_offloads_to_attachment_when_supported() {
        let long_prompt = "A".repeat(2000);
        let plan = plan_prompt_delivery(
            &long_prompt,
            "请帮我检查 Cargo.toml 中的依赖版本",
            &caps(true, 300),
            "chatcmpl-abc123",
        );
        match plan {
            DeliveryPlan::Attachment {
                attachment_filename,
                attachment_content,
                inline_prompt,
            } => {
                assert!(attachment_filename.ends_with(".md"));
                assert!(attachment_filename.contains("chatcmpl-abc123"));
                assert_eq!(attachment_content, long_prompt);
                assert!(inline_prompt.chars().count() <= 300);
                assert!(inline_prompt.contains(&attachment_filename));
                assert!(inline_prompt.contains("Cargo.toml"));
            }
            other => panic!("expected Attachment plan, got {other:?}"),
        }
    }

    #[test]
    fn oversized_prompt_errors_when_attachments_unsupported() {
        let long_prompt = "X".repeat(500);
        let plan = plan_prompt_delivery(&long_prompt, "hi", &caps(false, 200), "turn_2");
        assert_eq!(
            plan,
            DeliveryPlan::ExceedsLimitNoAttachment {
                prompt_chars: 500,
                max_turn_inline_chars: 200,
            }
        );
    }

    #[test]
    fn oversized_prompt_errors_when_max_attachments_is_zero() {
        let mut c = caps(true, 200);
        c.max_attachments_per_turn = 0;
        let long_prompt = "Y".repeat(300);
        let plan = plan_prompt_delivery(&long_prompt, "hi", &c, "turn_3");
        assert!(matches!(plan, DeliveryPlan::ExceedsLimitNoAttachment { .. }));
    }
}
