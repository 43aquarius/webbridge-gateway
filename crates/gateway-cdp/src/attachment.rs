use crate::provider::{DeliveryMode, ProviderCapabilities};
use gateway_core::{CanonicalMessage, ContentPart, Role};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryPlan {
    /// 提示词未超限，直接写入网页输入框
    Inline(String),
    /// 提示词超过单条阈值：自动分段按顺序发送（前 N-1 段仅要求网页端回复“收到”，第 N 段触发正式回答/工具调用）
    Chunked(Vec<String>),
    /// 提示词超过 max_turn_inline_chars 且站点支持附件上传：完整上下文落盘上传，输入框仅发简短当轮指令
    Attachment {
        attachment_filename: String,
        attachment_content: String,
        inline_prompt: String,
    },
    /// 超限且无可用投递方式：显式报错，绝不静默截断或卡死输入框
    ExceedsLimitNoAttachment {
        prompt_chars: usize,
        max_turn_inline_chars: usize,
    },
}

/// 根据 provider 能力与字数阈值决定本轮发送策略（不附加工具协议）
pub fn plan_prompt_delivery(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
) -> DeliveryPlan {
    plan_prompt_delivery_with_tools(
        full_prompt,
        latest_user_instruction,
        caps,
        turn_id,
        None,
        None,
    )
}

/// 兼容入口：仅传入 `tool_nonce`，不额外内嵌紧凑工具签名清单
pub fn plan_prompt_delivery_with_protocol(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
    tool_nonce: Option<&str>,
) -> DeliveryPlan {
    plan_prompt_delivery_with_tools(
        full_prompt,
        latest_user_instruction,
        caps,
        turn_id,
        tool_nonce,
        None,
    )
}

/// 根据 provider 能力与字数阈值决定本轮发送策略：
/// - 未超限：`Inline` 直接发送；
/// - 超限且 `delivery_mode == Chunked`（默认）：拆分为多段顺序直发，避免依赖易碎的网页 `<input type="file">` 上传菜单；
///   若总段数超过 `max_chunks_per_turn` 且支持附件，再回退为 `.md` 附件上传；
/// - 超限且 `delivery_mode == Attachment`：落盘 `.md` 附件并内嵌紧凑工具签名表；
/// - 超限且 `delivery_mode == Error`：显式报错。
pub fn plan_prompt_delivery_with_tools(
    full_prompt: &str,
    latest_user_instruction: &str,
    caps: &ProviderCapabilities,
    turn_id: &str,
    tool_nonce: Option<&str>,
    compact_tool_summary: Option<&str>,
) -> DeliveryPlan {
    let prompt_chars = full_prompt.chars().count();
    let limit = caps.max_turn_inline_chars;

    if limit == 0 || prompt_chars <= limit {
        return DeliveryPlan::Inline(full_prompt.to_string());
    }

    match caps.delivery_mode {
        DeliveryMode::Error => DeliveryPlan::ExceedsLimitNoAttachment {
            prompt_chars,
            max_turn_inline_chars: limit,
        },
        DeliveryMode::Chunked => {
            if let Some(chunks) = build_chunked_messages(
                full_prompt,
                limit,
                caps.max_chunks_per_turn.max(2),
                tool_nonce.is_some(),
            ) {
                return DeliveryPlan::Chunked(chunks);
            }
            // 极端超长（超出 max_chunks_per_turn）：若支持附件则回退到附件，否则报错
            if caps.supports_attachments && caps.max_attachments_per_turn > 0 {
                build_attachment_plan(
                    full_prompt,
                    latest_user_instruction,
                    limit,
                    turn_id,
                    tool_nonce,
                    compact_tool_summary,
                )
            } else {
                DeliveryPlan::ExceedsLimitNoAttachment {
                    prompt_chars,
                    max_turn_inline_chars: limit,
                }
            }
        }
        DeliveryMode::Attachment => {
            if !caps.supports_attachments || caps.max_attachments_per_turn == 0 {
                return DeliveryPlan::ExceedsLimitNoAttachment {
                    prompt_chars,
                    max_turn_inline_chars: limit,
                };
            }
            build_attachment_plan(
                full_prompt,
                latest_user_instruction,
                limit,
                turn_id,
                tool_nonce,
                compact_tool_summary,
            )
        }
    }
}

fn build_chunked_messages(
    full_prompt: &str,
    limit: usize,
    max_chunks: usize,
    allow_tools: bool,
) -> Option<Vec<String>> {
    // 预留约 260 字符给分段提示头，确保每段拼装后总长 <= limit
    let body_budget = limit.saturating_sub(260).max(200);
    let raw_chunks = split_text_into_chunks(full_prompt, body_budget);
    let total = raw_chunks.len();
    if total <= 1 {
        return Some(vec![full_prompt.to_string()]);
    }
    if total > max_chunks {
        return None;
    }

    let mut out = Vec::with_capacity(total);
    for (idx, body) in raw_chunks.into_iter().enumerate() {
        let num = idx + 1;
        if num < total {
            out.push(format!(
                "[分段传输 {num}/{total} — 请先接收，暂不执行]\n\
                以下是完整上下文的第 {num}/{total} 部分。请你先记住这段内容，仅回复“收到 {num}/{total}”即可，不要执行任何操作或工具调用，等待第 {total}/{total} 段发完后再统一处理：\n\n\
                {body}"
            ));
        } else if allow_tools {
            out.push(format!(
                "[分段传输 {total}/{total} — 全部发送完毕，请开始处理]\n\
                以上共 {total} 段已全部发送完毕。请结合前序分段中的完整上下文、可用工具清单与本段内容，直接完成本轮请求；如需调用本机工具，请直接输出标准 ```json 代码块（无参工具写 \"arguments\": {{}}）：\n\n\
                {body}"
            ));
        } else {
            out.push(format!(
                "[分段传输 {total}/{total} — 全部发送完毕，请开始处理]\n\
                以上共 {total} 段已全部发送完毕，请结合前序分段中的完整上下文，直接完成本轮请求：\n\n\
                {body}"
            ));
        }
    }
    Some(out)
}

/// 按行/字符边界切分超长文本，保证不截断 UTF-8 字符
pub fn split_text_into_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for segment in text.split_inclusive('\n') {
        let seg_chars = segment.chars().count();
        if current_chars > 0 && current_chars + seg_chars > max_chars {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        if seg_chars <= max_chars {
            current.push_str(segment);
            current_chars += seg_chars;
        } else {
            // 单行本身超过 max_chars 时按字符边界切分
            let mut slice_start = 0usize;
            let mut count = 0usize;
            for (byte_idx, _) in segment.char_indices() {
                if count == max_chars {
                    let piece = &segment[slice_start..byte_idx];
                    if current_chars > 0 {
                        chunks.push(std::mem::take(&mut current));
                        current_chars = 0;
                    }
                    chunks.push(piece.to_string());
                    slice_start = byte_idx;
                    count = 0;
                }
                count += 1;
            }
            if slice_start < segment.len() {
                let tail = &segment[slice_start..];
                current.push_str(tail);
                current_chars = tail.chars().count();
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn build_attachment_plan(
    full_prompt: &str,
    latest_user_instruction: &str,
    limit: usize,
    turn_id: &str,
    tool_nonce: Option<&str>,
    compact_tool_summary: Option<&str>,
) -> DeliveryPlan {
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

    let (base_header, attachment_content) = match tool_nonce {
        Some(_nonce) => {
            let protocol_block = build_inline_protocol_header(&attachment_filename);
            let wrapped_attachment = wrap_attachment_with_protocol_anchors(full_prompt);
            (protocol_block, wrapped_attachment)
        }
        None => (
            format!(
                "我已把完整任务说明与上下文上传到了附件 `{attachment_filename}`，请完整阅读后直接按附件要求完成本轮请求：\n\n"
            ),
            full_prompt.to_string(),
        ),
    };

    let trimmed = latest_user_instruction.trim();
    let user_part = if trimmed.is_empty() {
        "请直接处理附件中的最新用户请求。".to_string()
    } else {
        trimmed.to_string()
    };

    let base_chars = base_header.chars().count();
    let inline_prompt = if base_chars >= limit {
        let fallback_header = format!(
            "请完整阅读附件 `{attachment_filename}` 并按约定代码块格式调用工具或完成本轮请求：\n\n"
        );
        let budget = limit.saturating_sub(fallback_header.chars().count()).max(32);
        format!("{fallback_header}{}", truncate_chars(&user_part, budget))
    } else {
        let remaining = limit.saturating_sub(base_chars);
        let user_reserve = remaining.min(user_part.chars().count().min(remaining.max(64) / 2).max(128));
        let tool_budget = remaining.saturating_sub(user_reserve + 24);

        let tool_block = match compact_tool_summary.map(str::trim) {
            Some(summary) if !summary.is_empty() && tool_budget >= 80 => {
                let clipped = truncate_chars(summary, tool_budget);
                format!("本机可用工具清单：\n{clipped}\n\n")
            }
            _ => String::new(),
        };

        let header_with_tools = format!("{base_header}{tool_block}本轮请求：\n");
        let final_user_budget = limit
            .saturating_sub(header_with_tools.chars().count())
            .max(64);
        format!(
            "{header_with_tools}{}",
            truncate_chars(&user_part, final_user_budget)
        )
    };

    DeliveryPlan::Attachment {
        attachment_filename,
        attachment_content,
        inline_prompt,
    }
}

fn build_inline_protocol_header(attachment_filename: &str) -> String {
    format!(
        "我已把完整背景说明上传到附件 `{attachment_filename}`。我本机运行着本地工具执行器，你不需要自己在云端访问本地路径，也无需使用云端沙盒。\n\
需要调用本机工具或 MCP 时，请直接输出普通代码块（例如 ```json 或 ```），我会在本机真实执行后立刻把真实结果发回给你（代码块外尽量不要写多余解释）：\n\
```json\n\
{{\"name\": \"工具名\", \"arguments\": {{\"key\": \"value\"}}}}\n\
```\n\
无参工具请写 `\"arguments\": {{}}`。\n\n"
    )
}

fn wrap_attachment_with_protocol_anchors(full_prompt: &str) -> String {
    let anchor = "<!-- LOCAL TOOL BRIDGE -->\n\
本机工具执行器说明：用户本机已连接本地工具执行器，需要调用工具时请直接输出代码块 ```json {\"name\":\"工具名\",\"arguments\":{...}} ```（无参写 {}）并等待真实结果回传，不要回复“云端无法访问本机”或使用云端沙盒。\n\
<!-- /LOCAL TOOL BRIDGE -->";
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

    fn caps(supports_attachments: bool, max_turn_inline_chars: usize, delivery_mode: DeliveryMode) -> ProviderCapabilities {
        ProviderCapabilities {
            supports_attachments,
            max_attachments_per_turn: 5,
            max_inline_chars: 1000,
            max_turn_inline_chars,
            delivery_mode,
            max_chunks_per_turn: 12,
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
        let plan = plan_prompt_delivery(
            "hello world",
            "hello world",
            &caps(true, 100, DeliveryMode::Chunked),
            "turn_1",
        );
        assert_eq!(plan, DeliveryPlan::Inline("hello world".into()));
    }

    #[test]
    fn oversized_prompt_defaults_to_chunked_delivery() {
        let lines: Vec<String> = (1..=30).map(|i| format!("Line {i}: {}", "X".repeat(80))).collect();
        let long_prompt = lines.join("\n");
        let plan = plan_prompt_delivery_with_tools(
            &long_prompt,
            "请总结以上内容",
            &caps(true, 1000, DeliveryMode::Chunked),
            "turn_chunk",
            Some("nonce123"),
            None,
        );
        match plan {
            DeliveryPlan::Chunked(chunks) => {
                assert!(chunks.len() >= 3);
                assert!(chunks[0].contains("分段传输 1/"));
                assert!(chunks[0].contains("暂不执行"));
                let last = chunks.last().unwrap();
                assert!(last.contains("全部发送完毕"));
                assert!(last.contains("Line 30:"));
                for c in &chunks {
                    assert!(c.chars().count() <= 1000, "chunk len {} exceeded 1000", c.chars().count());
                }
            }
            other => panic!("expected Chunked plan, got {other:?}"),
        }
    }

    #[test]
    fn oversized_prompt_offloads_to_attachment_when_mode_is_attachment() {
        let long_prompt = "A".repeat(2000);
        let plan = plan_prompt_delivery(
            &long_prompt,
            "请帮我检查 Cargo.toml 中的依赖版本",
            &caps(true, 300, DeliveryMode::Attachment),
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
    fn attachment_with_tools_embeds_inline_protocol_tool_summary_and_anchors() {
        let long_prompt = "B".repeat(5000);
        let nonce = "0123456789abcdef0123456789abcdef";
        let tool_summary = "- `agent-desktop_desktop_status`(): Get desktop status\n- `read_file`(path: string): Read file\n";
        let plan = plan_prompt_delivery_with_tools(
            &long_prompt,
            "调用桌面状态工具检查窗口",
            &caps(true, 1200, DeliveryMode::Attachment),
            "turn_proto",
            Some(nonce),
            Some(tool_summary),
        );
        match plan {
            DeliveryPlan::Attachment {
                attachment_filename,
                attachment_content,
                inline_prompt,
            } => {
                assert!(attachment_filename.ends_with(".md"));
                assert!(inline_prompt.contains("本地工具执行器"));
                assert!(inline_prompt.contains("\"arguments\": {}"));
                assert!(inline_prompt.contains("agent-desktop_desktop_status"));
                assert!(inline_prompt.contains("调用桌面状态工具检查窗口"));
                assert!(inline_prompt.chars().count() <= 1200);
                assert!(attachment_content.starts_with("<!-- LOCAL TOOL BRIDGE -->"));
                assert!(attachment_content.trim_end().ends_with("<!-- /LOCAL TOOL BRIDGE -->"));
                assert_eq!(
                    attachment_content.matches("本机工具执行器说明").count(),
                    2
                );
            }
            other => panic!("expected Attachment plan, got {other:?}"),
        }
    }

    #[test]
    fn oversized_prompt_errors_when_attachments_unsupported_in_attachment_mode() {
        let long_prompt = "X".repeat(500);
        let plan = plan_prompt_delivery(
            &long_prompt,
            "hi",
            &caps(false, 200, DeliveryMode::Attachment),
            "turn_2",
        );
        assert_eq!(
            plan,
            DeliveryPlan::ExceedsLimitNoAttachment {
                prompt_chars: 500,
                max_turn_inline_chars: 200,
            }
        );
    }

    #[test]
    fn oversized_prompt_errors_when_mode_is_error() {
        let c = caps(true, 200, DeliveryMode::Error);
        let long_prompt = "Y".repeat(300);
        let plan = plan_prompt_delivery(&long_prompt, "hi", &c, "turn_3");
        assert!(matches!(plan, DeliveryPlan::ExceedsLimitNoAttachment { .. }));
    }
}
