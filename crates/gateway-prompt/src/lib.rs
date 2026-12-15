use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, Role, ToolChoice, ToolDef, ToolResultBlock,
};
use serde_json::Value;

/// 将 CanonicalRequest 编译为发送给网页版的提示词文本
///
/// 采用协作式自然语境 + 通用围栏代码块 JSON 工具调用格式（不绑定特定代码块名），
/// 避免与网页端模型自带安全规则冲突，同时保持对 `<wb_call_...>` 与 DSML 的解析兼容。
pub fn compile_full_prompt(req: &CanonicalRequest, nonce: &str) -> String {
    let mut out = String::new();

    if !req.system_blocks.is_empty() {
        out.push_str("## System Instructions\n");
        for block in &req.system_blocks {
            if !block.text.trim().is_empty() {
                out.push_str(block.text.trim());
                out.push_str("\n\n");
            }
        }
    }

    if !req.tools.is_empty() && !matches!(req.tool_choice, ToolChoice::None) {
        out.push_str(&compile_tool_protocol(
            &req.tools,
            &req.tool_choice,
            req.parallel_tool_calls.unwrap_or(true),
            nonce,
        ));
        out.push('\n');
    }

    out.push_str("## Conversation\n");
    for msg in &req.messages {
        out.push_str(&render_message(msg, nonce));
        out.push('\n');
    }

    out
}

/// 仅渲染增量消息（供同 Tab 续写复用；无工具提醒的兼容入口）
pub fn compile_delta_messages(messages: &[CanonicalMessage], nonce: &str) -> String {
    let mut out = String::new();
    for msg in messages {
        out.push_str(&render_message(msg, nonce));
        out.push('\n');
    }
    out
}

/// 渲染增量消息，并在启用工具时附带轻量协作提醒与可用工具名索引，
/// 防止网页版长对话（尤其是首轮走附件后）在第 2 轮起遗忘工具调用格式与工具名。
pub fn compile_delta_messages_with_tools(
    messages: &[CanonicalMessage],
    tools: &[ToolDef],
    allow_tools: bool,
    allow_parallel: bool,
    nonce: &str,
) -> String {
    let mut out = compile_delta_messages(messages, nonce);
    if allow_tools && !tools.is_empty() {
        let tool_names = compile_compact_tool_names(tools, 800);
        let parallel_note = if allow_parallel {
            "如需连续调用多个工具，可输出多个代码块或 JSON 数组。"
        } else {
            "每轮最多调用 1 个工具。"
        };
        out.push_str(&format!(
            "\n（本机工具执行器已就绪：需要操作本机或调用工具时，请直接输出代码块 ```json\\n{{\"name\":\"工具名\",\"arguments\":{{...}}}}\\n```，无参写 `\"arguments\":{{}}`，不要输出多余解释；我会在本机真实执行并立即把结果发回给你。{parallel_note}可用工具：{tool_names}）\n"
        ));
    }
    out
}

/// 生成紧凑工具签名清单（供附件内联引导词直接内嵌，避免网页端漏读附件中的工具定义）
pub fn compile_compact_tool_signatures(tools: &[ToolDef], max_chars: usize) -> String {
    if tools.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let mut included = 0usize;

    for t in tools {
        let strict_note = if t
            .input_schema
            .get("additionalProperties")
            .and_then(Value::as_bool)
            == Some(false)
        {
            " [strict]"
        } else {
            ""
        };
        let raw_note = if t.raw_text_mode { " [raw_text]" } else { "" };
        let sig = compact_schema_signature(&t.input_schema);
        let desc = truncate_single_line(t.description.lines().next().unwrap_or("").trim(), 72);
        let line = if desc.is_empty() {
            format!("- `{name}`({sig}){strict_note}{raw_note}\n", name = t.name)
        } else {
            format!(
                "- `{name}`({sig}){strict_note}{raw_note}: {desc}\n",
                name = t.name
            )
        };
        let line_chars = line.chars().count();
        if used + line_chars > max_chars {
            let remaining = tools.len().saturating_sub(included);
            if remaining > 0 {
                let tail = format!("（其余 {remaining} 个工具见附件）\n");
                if used + tail.chars().count() <= max_chars + 32 {
                    out.push_str(&tail);
                }
            }
            break;
        }
        out.push_str(&line);
        used += line_chars;
        included += 1;
    }

    out
}

/// 生成逗号分隔的紧凑工具名列表（供 delta 续轮轻量提醒）
pub fn compile_compact_tool_names(tools: &[ToolDef], max_chars: usize) -> String {
    if tools.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (idx, t) in tools.iter().enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        let candidate_len = out.chars().count() + sep.chars().count() + t.name.chars().count();
        if candidate_len > max_chars {
            let remaining = tools.len().saturating_sub(idx);
            if remaining > 0 {
                out.push_str(&format!(" 等（共 {} 个）", tools.len()));
            }
            break;
        }
        out.push_str(sep);
        out.push_str(&t.name);
    }
    out
}

/// 生成协作式工具调用说明（采用普通围栏代码块 JSON，不要求特定代码块名称）
pub fn compile_tool_protocol(
    tools: &[ToolDef],
    tool_choice: &ToolChoice,
    allow_parallel: bool,
    _nonce: &str,
) -> String {
    let mut s = String::new();
    s.push_str("## 本地工具执行环境说明\n");
    s.push_str("我本机运行着一个本地工具执行器，可以直接执行下方列出的全部本机工具和 MCP 工具。\n");
    s.push_str("你不需要自己在云端尝试访问本地文件或命令行；凡是需要调用本机工具时，请直接输出一个代码块（例如 ```json 或 ```），我会在本机真实执行，并在下一轮立刻把真实执行结果发回给你。\n\n");
    s.push_str("调用格式示例（代码块内放合法 JSON；无参工具写 `\"arguments\": {}`）：\n");
    s.push_str("```json\n{\"name\": \"TOOL_NAME\", \"arguments\": {\"key\": \"value\"}}\n```\n");
    s.push_str("无参工具示例：\n");
    s.push_str("```json\n{\"name\": \"TOOL_NAME\", \"arguments\": {}}\n```\n\n");
    s.push_str("协作规则：\n");
    s.push_str("- 需要调用工具时，直接输出代码块并等待我回传结果，代码块外尽量不要写多余说明，也不要编造工具输出。\n");
    s.push_str("- 请勿回复“云端无法访问本机”或使用网页端自带云端沙盒；你输出的调用代码块会由我的本地客户端真实执行。\n");
    s.push_str("- 标注 [strict: no extra keys] 的工具请严格按参数列表传参，不要添加额外字段。\n");
    if allow_parallel {
        s.push_str("- 可在同一次回复中输出多个代码块或 JSON 数组来批量调用独立工具。\n");
    } else {
        s.push_str("- 每次回复最多调用 1 个工具。\n");
    }

    match tool_choice {
        ToolChoice::Required => s.push_str("- 本轮必须至少调用 1 个工具。\n"),
        ToolChoice::Named { name } => {
            s.push_str(&format!("- 本轮必须调用工具 `{name}`。\n"));
        }
        ToolChoice::AllowedSet { names } => {
            s.push_str(&format!(
                "- 本轮仅允许调用以下工具：{}。\n",
                names.join(", ")
            ));
        }
        ToolChoice::Auto | ToolChoice::None => {}
    }

    s.push_str("\n可用工具列表：\n");
    for t in tools {
        let strict_note = if t
            .input_schema
            .get("additionalProperties")
            .and_then(Value::as_bool)
            == Some(false)
        {
            " [strict: no extra keys]"
        } else {
            ""
        };
        let raw_note = if t.raw_text_mode { " [raw_text]" } else { "" };
        let sig = compact_schema_signature(&t.input_schema);
        let desc = t.description.lines().next().unwrap_or("").trim();
        s.push_str(&format!(
            "- `{name}`({sig}){strict_note}{raw_note}: {desc}\n",
            name = t.name
        ));
    }
    s
}

fn compact_schema_signature(schema: &Value) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut parts = Vec::with_capacity(props.len());
    for (k, v) in props {
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("any");
        let opt = if required.contains(&k.as_str()) {
            ""
        } else {
            "?"
        };
        if let Some(en) = v.get("enum").and_then(Value::as_array) {
            let vals: Vec<String> = en.iter().map(|x| x.to_string()).collect();
            parts.push(format!("{k}{opt}: {}", vals.join("|")));
        } else {
            parts.push(format!("{k}{opt}: {ty}"));
        }
    }
    parts.join(", ")
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn render_message(msg: &CanonicalMessage, _nonce: &str) -> String {
    if msg.role == Role::Tool {
        let mut out = String::new();
        for part in &msg.parts {
            match part {
                ContentPart::ToolResult {
                    name,
                    content_blocks,
                    is_error,
                    ..
                } => {
                    let status = if *is_error { "失败" } else { "成功" };
                    let tool_name = name.as_deref().unwrap_or("tool");
                    out.push_str(&format!(
                        "我已在本地执行了工具 `{tool_name}`（{status}），真实返回结果如下：\n"
                    ));
                    for blk in content_blocks {
                        match blk {
                            ToolResultBlock::Text { text } => {
                                out.push_str(text);
                                out.push('\n');
                            }
                            ToolResultBlock::ImageBase64 { mime, .. } => {
                                out.push_str(&format!("[图片结果: {mime}]\n"));
                            }
                            ToolResultBlock::Opaque { raw } => {
                                out.push_str(&raw.to_string());
                                out.push('\n');
                            }
                        }
                    }
                    out.push_str("请基于以上真实结果继续。\n");
                }
                ContentPart::Text { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                _ => {}
            }
        }
        return out;
    }

    let role_tag = match msg.role {
        Role::Developer => "[DEVELOPER]",
        Role::User => "[USER]",
        Role::Assistant => "[ASSISTANT]",
        Role::Tool => "[TOOL]",
    };
    let mut out = format!("{role_tag}\n");
    for part in &msg.parts {
        match part {
            ContentPart::Text { text, .. } => {
                out.push_str(text);
                out.push('\n');
            }
            ContentPart::Refusal { text } => {
                out.push_str("[REFUSAL] ");
                out.push_str(text);
                out.push('\n');
            }
            ContentPart::ToolCall {
                name,
                arguments_raw,
                ..
            } => {
                let args_val: Value = serde_json::from_str(arguments_raw)
                    .unwrap_or_else(|_| Value::String(arguments_raw.clone()));
                let payload = serde_json::json!({
                    "name": name,
                    "arguments": args_val,
                });
                out.push_str(&format!("```json\n{}\n```\n", payload));
            }
            ContentPart::ToolResult {
                name,
                content_blocks,
                is_error,
                ..
            } => {
                let status = if *is_error { "失败" } else { "成功" };
                let tool_name = name.as_deref().unwrap_or("tool");
                out.push_str(&format!(
                    "本地工具 `{tool_name}` 执行结果（{status}）：\n"
                ));
                for blk in content_blocks {
                    match blk {
                        ToolResultBlock::Text { text } => {
                            out.push_str(text);
                            out.push('\n');
                        }
                        ToolResultBlock::ImageBase64 { mime, .. } => {
                            out.push_str(&format!("[图片结果: {mime}]\n"));
                        }
                        ToolResultBlock::Opaque { raw } => {
                            out.push_str(&raw.to_string());
                            out.push('\n');
                        }
                    }
                }
            }
            ContentPart::Thinking { .. }
            | ContentPart::RedactedThinking { .. }
            | ContentPart::ReasoningItem { .. }
            | ContentPart::CompactionBlock { .. } => {}
            ContentPart::ImageBase64 { mime, .. } => {
                out.push_str(&format!("[image: {mime}]\n"));
            }
            ContentPart::ImageUrl { url, .. } => {
                out.push_str(&format!("[image_url: {url}]\n"));
            }
            ContentPart::Document { mime, filename, .. } => {
                let fname = filename.as_deref().unwrap_or("document");
                out.push_str(&format!("[document: {fname} ({mime})]\n"));
            }
            ContentPart::Opaque { raw, .. } => {
                out.push_str(&raw.to_string());
                out.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tools() -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "read_file".into(),
                description: "Read a file from disk".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "offset": { "type": "integer" }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
                raw_text_mode: false,
            },
            ToolDef {
                name: "agent-desktop_desktop_status".into(),
                description: "Get desktop status".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
                raw_text_mode: false,
            },
        ]
    }

    #[test]
    fn preserves_strict_no_extra_keys_hint() {
        let tools = sample_tools();
        let prompt = compile_tool_protocol(
            &tools,
            &ToolChoice::Auto,
            true,
            "0123456789abcdef0123456789abcdef",
        );
        assert!(prompt.contains("[strict: no extra keys]"));
        assert!(prompt.contains("path: string"));
        assert!(prompt.contains("offset?: integer"));
        assert!(prompt.contains("\"name\": \"TOOL_NAME\""));
        assert!(prompt.contains("\"arguments\": {}"));
    }

    #[test]
    fn delta_messages_include_tool_reminder_and_natural_tool_result() {
        let tools = sample_tools();
        let msgs = vec![
            CanonicalMessage {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: "call_1".into(),
                    name: Some("agent-desktop_desktop_status".into()),
                    content_blocks: vec![ToolResultBlock::Text {
                        text: "{\"ok\":true}".into(),
                    }],
                    is_error: false,
                }],
                item_meta: None,
            },
            CanonicalMessage {
                role: Role::User,
                parts: vec![ContentPart::Text {
                    text: "继续检查桌面窗口".into(),
                    citations: Vec::new(),
                }],
                item_meta: None,
            },
        ];
        let delta = compile_delta_messages_with_tools(&msgs, &tools, true, true, "abc");
        assert!(delta.contains("我已在本地执行了工具 `agent-desktop_desktop_status`（成功）"));
        assert!(delta.contains("继续检查桌面窗口"));
        assert!(delta.contains("本机工具执行器已就绪"));
        assert!(delta.contains("read_file, agent-desktop_desktop_status"));
    }

    #[test]
    fn compact_tool_signatures_respects_budget() {
        let tools = sample_tools();
        let sigs = compile_compact_tool_signatures(&tools, 200);
        assert!(sigs.contains("`read_file`(") && sigs.contains("path: string") && sigs.contains("offset?: integer"));
        assert!(sigs.contains("`agent-desktop_desktop_status`()"));
    }
}
