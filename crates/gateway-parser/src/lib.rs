use gateway_core::{StreamEvent, ToolDef, ToolParsePolicy, TransportError};
use jsonschema::Validator;
use serde_json::Value;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParserState {
    Prose,
    TagHeader,
    TagPayload {
        name: String,
        call_id: String,
        index: usize,
        raw_header: String,
    },
}

struct CompiledTool {
    raw_text_mode: bool,
    validator: Option<Validator>,
}

/// 四态流式增量工具调用解析器：
/// - 128-bit Nonce 分隔标签 `<wb_call_<nonce> name="...">...</wb_call_<nonce>>`
/// - Prose 尾部做动态前缀 holdback，绝不把半截标签泄露到正文流
/// - 闭合后使用原始 JSON Schema 严格校验（严禁擅自增删字段）
/// - 支持 `ToolParsePolicy::FallbackToText`：对未知工具名或异常伪工具调用降级为普通文本
pub struct StreamingToolParser {
    open_prefix: String,
    close_tag: String,
    state: ParserState,
    buf: String,
    tools: HashMap<String, CompiledTool>,
    allow_parallel: bool,
    enabled: bool,
    policy: ToolParsePolicy,
    next_tool_index: usize,
}

impl StreamingToolParser {
    pub fn new(
        nonce: &str,
        tool_defs: &[ToolDef],
        allow_parallel: bool,
        enabled: bool,
    ) -> Result<Self, TransportError> {
        Self::with_policy(
            nonce,
            tool_defs,
            allow_parallel,
            enabled,
            ToolParsePolicy::Strict,
        )
    }

    pub fn with_policy(
        nonce: &str,
        tool_defs: &[ToolDef],
        allow_parallel: bool,
        enabled: bool,
        policy: ToolParsePolicy,
    ) -> Result<Self, TransportError> {
        let mut tools = HashMap::with_capacity(tool_defs.len());
        for def in tool_defs {
            let validator = if def.raw_text_mode {
                None
            } else {
                let v = jsonschema::validator_for(&def.input_schema).map_err(|e| {
                    TransportError::Fatal(format!("invalid tool schema for `{}`: {e}", def.name))
                })?;
                Some(v)
            };
            tools.insert(
                def.name.clone(),
                CompiledTool {
                    raw_text_mode: def.raw_text_mode,
                    validator,
                },
            );
        }

        Ok(Self {
            open_prefix: format!("<wb_call_{nonce}"),
            close_tag: format!("</wb_call_{nonce}>"),
            state: ParserState::Prose,
            buf: String::new(),
            tools,
            allow_parallel,
            enabled,
            policy,
            next_tool_index: 0,
        })
    }

    pub fn tool_call_count(&self) -> usize {
        self.next_tool_index
    }

    /// 喂入任意长度的 UTF-8 增量片段，返回可立即向上游发射的事件
    pub fn push(&mut self, chunk: &str) -> Result<Vec<StreamEvent>, TransportError> {
        if !self.enabled {
            if chunk.is_empty() {
                return Ok(Vec::new());
            }
            return Ok(vec![StreamEvent::TextDelta(chunk.to_string())]);
        }

        self.buf.push_str(chunk);
        let mut events = Vec::new();

        loop {
            match &self.state {
                ParserState::Prose => {
                    if let Some(pos) = self.buf.find(&self.open_prefix) {
                        if pos > 0 {
                            let prose = self.buf[..pos].to_string();
                            events.push(StreamEvent::TextDelta(prose));
                        }
                        self.buf.drain(..pos);
                        self.state = ParserState::TagHeader;
                    } else {
                        let hold = trailing_prefix_len(&self.buf, &self.open_prefix);
                        let emit_len = self.buf.len() - hold;
                        if emit_len > 0 {
                            let prose = self.buf[..emit_len].to_string();
                            self.buf.drain(..emit_len);
                            events.push(StreamEvent::TextDelta(prose));
                        }
                        break;
                    }
                }
                ParserState::TagHeader => {
                    if let Some(gt) = self.buf.find('>') {
                        let header = self.buf[..=gt].to_string();
                        self.buf.drain(..=gt);
                        let Some(name) = parse_attr(&header, "name") else {
                            if self.policy == ToolParsePolicy::FallbackToText {
                                events.push(StreamEvent::TextDelta(header));
                                self.state = ParserState::Prose;
                                continue;
                            }
                            return Err(TransportError::ParseFailed(format!(
                                "missing `name` attribute in tool tag header: {header}"
                            )));
                        };
                        if !self.tools.contains_key(&name) {
                            if self.policy == ToolParsePolicy::FallbackToText {
                                events.push(StreamEvent::TextDelta(header));
                                self.state = ParserState::Prose;
                                continue;
                            }
                            return Err(TransportError::SchemaViolation {
                                tool: name,
                                reason: "unknown tool name".into(),
                            });
                        }
                        if !self.allow_parallel && self.next_tool_index >= 1 {
                            if self.policy == ToolParsePolicy::FallbackToText {
                                events.push(StreamEvent::TextDelta(header));
                                self.state = ParserState::Prose;
                                continue;
                            }
                            return Err(TransportError::ParseFailed(
                                "parallel_tool_calls is disabled, but model emitted multiple calls"
                                    .into(),
                            ));
                        }
                        let call_id = parse_attr(&header, "id")
                            .unwrap_or_else(|| format!("call_{}", Uuid::new_v4().simple()));
                        let index = self.next_tool_index;
                        self.next_tool_index += 1;
                        self.state = ParserState::TagPayload {
                            name,
                            call_id,
                            index,
                            raw_header: header,
                        };
                    } else {
                        if self.buf.len() > 2048 {
                            if self.policy == ToolParsePolicy::FallbackToText {
                                let raw = std::mem::take(&mut self.buf);
                                events.push(StreamEvent::TextDelta(raw));
                                self.state = ParserState::Prose;
                                continue;
                            }
                            return Err(TransportError::ParseFailed(
                                "unterminated tool tag header".into(),
                            ));
                        }
                        break;
                    }
                }
                ParserState::TagPayload {
                    name,
                    call_id,
                    index,
                    raw_header,
                } => {
                    if let Some(close_pos) = self.buf.find(&self.close_tag) {
                        let raw_payload = self.buf[..close_pos].to_string();
                        self.buf.drain(..close_pos + self.close_tag.len());

                        let name = name.clone();
                        let call_id = call_id.clone();
                        let index = *index;
                        let raw_header = raw_header.clone();
                        self.state = ParserState::Prose;

                        match self.validate_payload(&name, &raw_payload) {
                            Ok(validated_args) => {
                                events.push(StreamEvent::ToolCallStart {
                                    index,
                                    id: call_id,
                                    name,
                                });
                                events.push(StreamEvent::ToolCallArgsDelta {
                                    index,
                                    delta: validated_args,
                                });
                                events.push(StreamEvent::ToolCallEnd { index });
                            }
                            Err(err) => {
                                if self.policy == ToolParsePolicy::FallbackToText {
                                    self.next_tool_index = self.next_tool_index.saturating_sub(1);
                                    events.push(StreamEvent::TextDelta(format!(
                                        "{raw_header}{raw_payload}{}",
                                        self.close_tag
                                    )));
                                } else {
                                    return Err(err);
                                }
                            }
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        Ok(events)
    }

    /// 流正常结束时冲刷剩余缓冲区；Strict 模式下若处于未闭合工具块则显式报错，
    /// FallbackToText 模式下将未闭合缓冲降级为普通文本。
    pub fn finish(&mut self) -> Result<Vec<StreamEvent>, TransportError> {
        let mut events = Vec::new();
        let state = std::mem::replace(&mut self.state, ParserState::Prose);
        match state {
            ParserState::Prose => {
                if !self.buf.is_empty() {
                    events.push(StreamEvent::TextDelta(std::mem::take(&mut self.buf)));
                }
                Ok(events)
            }
            ParserState::TagHeader => {
                if self.policy == ToolParsePolicy::FallbackToText {
                    if !self.buf.is_empty() {
                        events.push(StreamEvent::TextDelta(std::mem::take(&mut self.buf)));
                    }
                    Ok(events)
                } else {
                    Err(TransportError::ParseFailed(
                        "stream ended with unterminated tool tag header".into(),
                    ))
                }
            }
            ParserState::TagPayload {
                name, raw_header, ..
            } => {
                if self.policy == ToolParsePolicy::FallbackToText {
                    self.next_tool_index = self.next_tool_index.saturating_sub(1);
                    let tail = std::mem::take(&mut self.buf);
                    events.push(StreamEvent::TextDelta(format!("{raw_header}{tail}")));
                    Ok(events)
                } else {
                    Err(TransportError::ParseFailed(format!(
                        "stream ended with unterminated tool call payload for `{name}`"
                    )))
                }
            }
        }
    }

    fn validate_payload(&self, tool_name: &str, raw: &str) -> Result<String, TransportError> {
        let compiled = self.tools.get(tool_name).ok_or_else(|| {
            TransportError::SchemaViolation {
                tool: tool_name.into(),
                reason: "tool not registered".into(),
            }
        })?;

        let trimmed = raw.trim();
        if compiled.raw_text_mode {
            return Ok(trimmed.to_string());
        }

        let cleaned = strip_accidental_code_fence(trimmed);
        let parsed: Value = serde_json::from_str(&cleaned)
            .or_else(|_| {
                let repaired = minimal_syntax_repair(&cleaned);
                serde_json::from_str(&repaired)
            })
            .map_err(|e| {
                TransportError::ParseFailed(format!(
                    "invalid JSON arguments for tool `{tool_name}`: {e}"
                ))
            })?;

        if let Some(validator) = &compiled.validator {
            if let Err(err) = validator.validate(&parsed) {
                return Err(TransportError::SchemaViolation {
                    tool: tool_name.into(),
                    reason: err.to_string(),
                });
            }
        }

        serde_json::to_string(&parsed)
            .map_err(|e| TransportError::ParseFailed(format!("re-serialize failed: {e}")))
    }
}

/// 计算 `text` 末尾与 `target` 开头重叠的最长字节长度（严格落在 UTF-8 字符边界）
fn trailing_prefix_len(text: &str, target: &str) -> usize {
    let max_check = text.len().min(target.len().saturating_sub(1));
    let start_bound = text.len() - max_check;
    for (idx, _) in text.char_indices() {
        if idx < start_bound {
            continue;
        }
        let suffix = &text[idx..];
        if target.starts_with(suffix) {
            return suffix.len();
        }
    }
    0
}

fn parse_attr(header: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = header.find(&needle)? + needle.len();
    let rest = &header[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn strip_accidental_code_fence(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        if let Some(nl) = rest.find('\n') {
            let body = &rest[nl + 1..];
            if let Some(stripped) = body.trim_end().strip_suffix("```") {
                return stripped.trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

/// 仅执行极简白名单语法修复：去除对象/数组末尾多余逗号、转义字符串内部裸换行。
/// 严禁添加、删除或修改任何字段名。
fn minimal_syntax_repair(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut escape = false;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            if escape {
                out.push(ch);
                escape = false;
            } else if ch == '\\' {
                out.push(ch);
                escape = true;
            } else if ch == '"' {
                out.push(ch);
                in_str = false;
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                // skip bare CR inside string
            } else {
                out.push(ch);
            }
        } else {
            if ch == '"' {
                in_str = true;
                out.push(ch);
            } else if ch == ',' {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                    // drop trailing comma
                } else {
                    out.push(ch);
                }
            } else {
                out.push(ch);
            }
        }
        i += 1;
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
                description: "Read file".into(),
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
                name: "grep".into(),
                description: "Search files".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
                raw_text_mode: false,
            },
        ]
    }

    #[test]
    fn fuzz_random_chunk_splits_never_leak_tags_or_break_utf8() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let full = format!(
            "我先同时读取两个文件并搜索关键字：\n```markdown\n示例围栏\n```\n\
             <wb_call_{nonce} name=\"read_file\">\n{{\"path\": \"Cargo.toml\"}}\n</wb_call_{nonce}>\n\
             <wb_call_{nonce} name=\"grep\">\n{{\"pattern\": \"tokio\",}}\n</wb_call_{nonce}>\n完成。"
        );

        let char_boundaries: Vec<usize> = full.char_indices().map(|(i, _)| i).collect();

        for step in 1..=7 {
            let mut parser = StreamingToolParser::new(nonce, &sample_tools(), true, true).unwrap();
            let mut all_events = Vec::new();
            let mut idx = 0;
            while idx < char_boundaries.len() {
                let start = char_boundaries[idx];
                let next_idx = (idx + step).min(char_boundaries.len());
                let end = if next_idx < char_boundaries.len() {
                    char_boundaries[next_idx]
                } else {
                    full.len()
                };
                all_events.extend(parser.push(&full[start..end]).unwrap());
                idx = next_idx;
            }
            all_events.extend(parser.finish().unwrap());

            let prose: String = all_events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::TextDelta(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            assert!(!prose.contains("<wb_call_"), "leaked tag into prose: {prose}");
            assert!(prose.contains("示例围栏"));
            assert!(prose.contains("完成。"));
            assert_eq!(parser.tool_call_count(), 2);
        }
    }

    #[test]
    fn rejects_additional_properties_violation() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let mut parser = StreamingToolParser::new(nonce, &sample_tools(), true, true).unwrap();
        let bad = format!(
            "<wb_call_{nonce} name=\"read_file\">{{\"path\":\"a.rs\",\"evil_extra\":true}}</wb_call_{nonce}>"
        );
        let err = parser.push(&bad).unwrap_err();
        assert!(matches!(err, TransportError::SchemaViolation { .. }));
    }

    #[test]
    fn rejects_missing_required_field() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let mut parser = StreamingToolParser::new(nonce, &sample_tools(), true, true).unwrap();
        let bad = format!("<wb_call_{nonce} name=\"read_file\">{{}}</wb_call_{nonce}>");
        let err = parser.push(&bad).unwrap_err();
        assert!(matches!(err, TransportError::SchemaViolation { .. }));
    }

    #[test]
    fn fallback_to_text_downgrades_unknown_tool_and_invalid_json_without_aborting() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let mut parser = StreamingToolParser::with_policy(
            nonce,
            &sample_tools(),
            true,
            true,
            ToolParsePolicy::FallbackToText,
        )
        .unwrap();

        let input = format!(
            "前置文本\n<wb_call_{nonce} name=\"unknown_tool\">{{\"a\":1}}</wb_call_{nonce}>\n\
             <wb_call_{nonce} name=\"read_file\">{{not valid json}}</wb_call_{nonce}>\n\
             <wb_call_{nonce} name=\"grep\">{{\"pattern\":\"ok\"}}</wb_call_{nonce}>"
        );

        let mut events = parser.push(&input).unwrap();
        events.extend(parser.finish().unwrap());

        assert_eq!(parser.tool_call_count(), 1);
        let prose: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(prose.contains("前置文本"));
        assert!(prose.contains("unknown_tool"));
        assert!(prose.contains("{not valid json}"));

        let tool_names: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCallStart { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_names, vec!["grep"]);
    }

    #[test]
    fn fallback_to_text_flushes_unterminated_tag_on_finish() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let mut parser = StreamingToolParser::with_policy(
            nonce,
            &sample_tools(),
            true,
            true,
            ToolParsePolicy::FallbackToText,
        )
        .unwrap();
        let partial = format!("说明：<wb_call_{nonce} name=\"read_file\">{{\"path\":\"a.rs\"");
        let mut events = parser.push(&partial).unwrap();
        events.extend(parser.finish().unwrap());

        assert_eq!(parser.tool_call_count(), 0);
        let prose: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(prose, partial);
    }
}
