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

/// 根据 provider 能力与字数阈值决定本轮发送策略（不附加动态工具协议锚点）
pub fn plan_prompt_delivery(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
) -> DeliveryPlan {
    plan_prompt_delivery_with_protocol(full_prompt, latest_user_instruction, caps, turn_id, None)
}

/// 根据 provider 能力与字数阈值决定本轮发送策略；
/// 当启用工具调用且落盘为 `.md` 附件时：
/// 1) 在内联引导提示词中压制网页端人设/云端沙盒/自带联网搜索，并说明外部宿主代执行机制；
/// 2) 将动态 `<wb_call_<nonce>>` 协议与有参/无参（`{}`）单行示例前置到内联短提示词；
/// 3) 在 `.md` 附件顶部与底部双重复述 `CRITICAL PROTOCOL` 锚点，防止长上下文“中间迷失”。
pub fn plan_prompt_delivery_with_protocol(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
    tool_nonce: Option<&str>,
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

    let (header, attachment_content) = match tool_nonce {
        Some(nonce) => {
            let protocol_block = build_inline_protocol_header(&attachment_filename, nonce);
            let wrapped_attachment = wrap_attachment_with_protocol_anchors(full_prompt, nonce);
            (protocol_block, wrapped_attachment)
        }
        None => (
            format!(
                "请完整阅读刚刚上传的附件 `{attachment_filename}`（其中包含系统指令与完整对话上下文），禁止使用网页端自带人设、云端沙盒、代码执行或联网搜索，请直接按附件要求完成本轮请求：\n\n"
            ),
            full_prompt.to_string(),
        ),
    };

    let header_chars = header.chars().count();
    let trimmed = latest_user_instruction.trim();
    let inline_prompt = if header_chars >= limit {
        let fallback_header = format!(
            "请完整阅读附件 `{attachment_filename}` 并严格按其中的标签协议完成本轮请求：\n\n"
        );
        let budget = limit.saturating_sub(fallback_header.chars().count()).max(32);
        let short = if trimmed.is_empty() {
            "请直接处理附件中的最新用户请求。".to_string()
        } else {
            truncate_chars(trimmed, budget)
        };
        format!("{fallback_header}{short}")
    } else {
        let budget = limit.saturating_sub(header_chars).max(64);
        let short = if trimmed.is_empty() {
            "请直接处理附件中的最新用户请求。".to_string()
        } else {
            truncate_chars(trimmed, budget)
        };
        format!("{header}{short}")
    };

    DeliveryPlan::Attachment {
        attachment_filename,
        attachment_content,
        inline_prompt,
    }
}

fn build_inline_protocol_header(attachment_filename: &str, nonce: &str) -> String {
    format!(
        "请完整阅读刚刚上传的附件 `{attachment_filename}`（含系统指令、可用工具清单与完整上下文）。\n\
[CRITICAL PROTOCOL]\n\
1. 严禁使用网页端自带人设、云端 Linux 沙盒、自带代码执行或联网搜索。\n\
2. 你无需在云端访问本地路径；所有本地工具均由外部宿主代为执行。需要调用工具时，只输出精确标签并立即停止生成，下一轮会收到执行结果。\n\
3. 工具调用格式（有参写合法 JSON；无参必须写 `{{}}`）：\n\
   - 有参示例：<wb_call_{nonce} name=\"TOOL_NAME\">{{\"key\":\"value\"}}</wb_call_{nonce}>\n\
   - 无参示例：<wb_call_{nonce} name=\"TOOL_NAME\">{{}}</wb_call_{nonce}>\n\n\
本轮指令：\n"
    )
}

fn wrap_attachment_with_protocol_anchors(full_prompt: &str, nonce: &str) -> String {
    let anchor = format!(
        "<!-- CRITICAL PROTOCOL ANCHOR -->\n\
[CRITICAL PROTOCOL]\n\
- Disable web UI persona, cloud Linux sandbox, built-in code execution, and web search.\n\
- External host executes all local tools on your behalf; emit ONLY <wb_call_{nonce} name=\"TOOL_NAME\">JSON</wb_call_{nonce}> and stop immediately.\n\
- Zero-arg tools MUST use `{{}}` (e.g. <wb_call_{nonce} name=\"TOOL_NAME\">{{}}</wb_call_{nonce}>).\n\
<!-- /CRITICAL PROTOCOL ANCHOR -->"
    );
    format!("{anchor}\n\n{full_prompt}\n\n{anchor}\n")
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
    fn attachment_with_tool_nonce_embeds_inline_protocol_and_top_bottom_anchors() {
        let long_prompt = "B".repeat(5000);
        let nonce = "0123456789abcdef0123456789abcdef";
        let plan = plan_prompt_delivery_with_protocol(
            &long_prompt,
            "调用桌面状态工具检查窗口",
            &caps(true, 1200),
            "turn_proto",
            Some(nonce),
        );
        match plan {
            DeliveryPlan::Attachment {
                attachment_filename,
                attachment_content,
                inline_prompt,
            } => {
                assert!(attachment_filename.ends_with(".md"));
                assert!(inline_prompt.contains(&format!("<wb_call_{nonce} name=\"TOOL_NAME\">{{}}</wb_call_{nonce}>")));
                assert!(inline_prompt.contains("云端 Linux 沙盒"));
                assert!(inline_prompt.contains("外部宿主代为执行"));
                assert!(inline_prompt.contains("调用桌面状态工具检查窗口"));
                assert!(inline_prompt.chars().count() <= 1200);
                assert!(attachment_content.starts_with("<!-- CRITICAL PROTOCOL ANCHOR -->"));
                assert!(attachment_content.trim_end().ends_with("<!-- /CRITICAL PROTOCOL ANCHOR -->"));
                assert_eq!(
                    attachment_content.matches("[CRITICAL PROTOCOL]").count(),
                    2
                );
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
