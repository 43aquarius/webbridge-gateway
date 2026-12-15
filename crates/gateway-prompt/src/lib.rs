use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, Role, ToolChoice, ToolDef, ToolResultBlock,
};
use serde_json::Value;

/// 将 CanonicalRequest 编译为发送给网页版的提示词文本（含 128-bit Nonce 工具协议）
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

/// 仅渲染增量消息（供同 Tab 续写复用）
pub fn compile_delta_messages(messages: &[CanonicalMessage], nonce: &str) -> String {
    let mut out = String::new();
    for msg in messages {
        out.push_str(&render_message(msg, nonce));
        out.push('\n');
    }
    out
}

/// 生成紧凑工具协议说明（原始 JSON Schema 仍完整保存在 ToolDef 中供解析后严格校验）
pub fn compile_tool_protocol(
    tools: &[ToolDef],
    tool_choice: &ToolChoice,
    allow_parallel: bool,
    nonce: &str,
) -> String {
    let open_tag = format!("<wb_call_{nonce} name=\"TOOL_NAME\">");
    let close_tag = format!("</wb_call_{nonce}>");

    let mut s = String::new();
    s.push_str("## Tool Calling Protocol\n");
    s.push_str("When you need to invoke a tool, emit one or more blocks using this EXACT tag format:\n");
    s.push_str(&format!("{open_tag}\n{{\"arg\": \"value\"}}\n{close_tag}\n"));
    s.push_str(&format!("For zero-argument tools, emit `{{}}` inside the tag: {open_tag}{{}}{close_tag}\n"));
    s.push_str("Rules:\n");
    s.push_str("- Do NOT use the web UI's built-in persona, cloud Linux sandbox, code interpreter, or web search; all local tools are executed by the external host on your behalf.\n");
    s.push_str("- Output ONLY valid JSON inside the tag (use `{}` for zero-argument tools, unless marked [raw_text]).\n");
    s.push_str("- Do NOT add extra keys when a tool is marked [strict: no extra keys].\n");
    if allow_parallel {
        s.push_str("- Batch independent read/search tool calls into multiple consecutive blocks in a single reply.\n");
    } else {
        s.push_str("- Emit AT MOST ONE tool call block per reply.\n");
    }
    s.push_str("- After emitting tool call blocks, stop immediately and wait for tool results; never fabricate tool output.\n");

    match tool_choice {
        ToolChoice::Required => s.push_str("- You MUST invoke at least one tool in this turn.\n"),
        ToolChoice::Named { name } => {
            s.push_str(&format!("- You MUST invoke the tool `{name}` in this turn.\n"));
        }
        ToolChoice::AllowedSet { names } => {
            s.push_str(&format!(
                "- Only these tools are allowed in this turn: {}.\n",
                names.join(", ")
            ));
        }
        ToolChoice::Auto | ToolChoice::None => {}
    }

    s.push_str("\nAvailable Tools:\n");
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

fn render_message(msg: &CanonicalMessage, nonce: &str) -> String {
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
                out.push_str(&format!(
                    "<wb_call_{nonce} name=\"{name}\">\n{arguments_raw}\n</wb_call_{nonce}>\n"
                ));
            }
            ContentPart::ToolResult {
                call_id,
                name,
                content_blocks,
                is_error,
            } => {
                let status = if *is_error { "error" } else { "ok" };
                let tool_name = name.as_deref().unwrap_or("unknown");
                out.push_str(&format!(
                    "<wb_result call_id=\"{call_id}\" name=\"{tool_name}\" status=\"{status}\">\n"
                ));
                for blk in content_blocks {
                    match blk {
                        ToolResultBlock::Text { text } => {
                            out.push_str(text);
                            out.push('\n');
                        }
                        ToolResultBlock::ImageBase64 { mime, .. } => {
                            out.push_str(&format!("[image attachment: {mime}]\n"));
                        }
                        ToolResultBlock::Opaque { raw } => {
                            out.push_str(&raw.to_string());
                            out.push('\n');
                        }
                    }
                }
                out.push_str("</wb_result>\n");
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

    #[test]
    fn preserves_strict_no_extra_keys_hint() {
        let tools = vec![ToolDef {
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
        }];
        let prompt = compile_tool_protocol(&tools, &ToolChoice::Auto, true, "0123456789abcdef0123456789abcdef");
        assert!(prompt.contains("[strict: no extra keys]"));
        assert!(prompt.contains("path: string"));
        assert!(prompt.contains("offset?: integer"));
        assert!(prompt.contains("wb_call_0123456789abcdef0123456789abcdef"));
    }
}
