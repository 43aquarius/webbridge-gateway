use gateway_core::{StreamEvent, ToolDef, ToolParsePolicy, TransportError};
use jsonschema::Validator;
use serde_json::{Map, Value};
use std::collections::HashMap;
use uuid::Uuid;

const DSML_OPEN_FULL: &str = "<｜DSML｜";
const DSML_OPEN_ASCII: &str = "<|DSML|";
const DSML_CLOSE_FULL: &str = "</｜DSML｜";
const DSML_CLOSE_ASCII: &str = "</|DSML|";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagStyle {
    WbCall,
    Dsml,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParserState {
    Prose,
    TagHeader {
        style: TagStyle,
    },
    TagPayload {
        style: TagStyle,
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
/// - 支持 128-bit Nonce 分隔标签 `<wb_call_<nonce> name="...">...</wb_call_<nonce>>`
/// - 支持 DeepSeek 网页端原生 DSML 标签 `<｜DSML｜function_calls>` / `<｜DSML｜ calls>` / `<｜DSML｜invoke name="...">...</｜DSML｜invoke>`（兼容全角 `｜` 与半角 `|`、`<｜DSML｜parameter>` 与内联 JSON）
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
                    if let Some((pos, style)) = self.find_earliest_tag_start() {
                        if pos > 0 {
                            let prose = self.buf[..pos].to_string();
                            events.push(StreamEvent::TextDelta(prose));
                        }
                        self.buf.drain(..pos);
                        self.state = ParserState::TagHeader { style };
                    } else {
                        let hold = self.max_trailing_prefix_len();
                        let emit_len = self.buf.len() - hold;
                        if emit_len > 0 {
                            let prose = self.buf[..emit_len].to_string();
                            self.buf.drain(..emit_len);
                            events.push(StreamEvent::TextDelta(prose));
                        }
                        break;
                    }
                }
                ParserState::TagHeader { style } => {
                    let style = *style;
                    if let Some(gt) = self.buf.find('>') {
                        let header = self.buf[..=gt].to_string();
                        self.buf.drain(..=gt);

                        if style == TagStyle::Dsml {
                            match classify_dsml_header(&header) {
                                DsmlHeaderKind::Wrapper => {
                                    // <｜DSML｜function_calls> / </｜DSML｜function_calls> / <｜DSML｜ calls> 等容器标签静默跳过
                                    self.state = ParserState::Prose;
                                    continue;
                                }
                                DsmlHeaderKind::Other => {
                                    events.push(StreamEvent::TextDelta(header));
                                    self.state = ParserState::Prose;
                                    continue;
                                }
                                DsmlHeaderKind::Invoke => {}
                            }
                        }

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
                            style,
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
                    style,
                    name,
                    call_id,
                    index,
                    raw_header,
                } => {
                    let style = *style;
                    let close_span = match style {
                        TagStyle::WbCall => self
                            .buf
                            .find(&self.close_tag)
                            .map(|pos| (pos, pos + self.close_tag.len())),
                        TagStyle::Dsml => find_dsml_invoke_close(&self.buf),
                    };

                    if let Some((close_start, close_end)) = close_span {
                        let raw_payload = self.buf[..close_start].to_string();
                        let raw_close = self.buf[close_start..close_end].to_string();
                        self.buf.drain(..close_end);

                        let name = name.clone();
                        let call_id = call_id.clone();
                        let index = *index;
                        let raw_header = raw_header.clone();
                        self.state = ParserState::Prose;

                        let normalized_payload = match style {
                            TagStyle::WbCall => raw_payload.clone(),
                            TagStyle::Dsml => dsml_payload_to_json(&raw_payload),
                        };

                        match self.validate_payload(&name, &normalized_payload) {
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
                                        "{raw_header}{raw_payload}{raw_close}"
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

    fn find_earliest_tag_start(&self) -> Option<(usize, TagStyle)> {
        let candidates = [
            (self.open_prefix.as_str(), TagStyle::WbCall),
            (DSML_OPEN_FULL, TagStyle::Dsml),
            (DSML_OPEN_ASCII, TagStyle::Dsml),
            (DSML_CLOSE_FULL, TagStyle::Dsml),
            (DSML_CLOSE_ASCII, TagStyle::Dsml),
        ];
        let mut best: Option<(usize, TagStyle)> = None;
        for (needle, style) in candidates {
            if let Some(pos) = self.buf.find(needle) {
                match best {
                    None => best = Some((pos, style)),
                    Some((best_pos, _)) if pos < best_pos => best = Some((pos, style)),
                    _ => {}
                }
            }
        }
        best
    }

    fn max_trailing_prefix_len(&self) -> usize {
        [
            self.open_prefix.as_str(),
            DSML_OPEN_FULL,
            DSML_OPEN_ASCII,
            DSML_CLOSE_FULL,
            DSML_CLOSE_ASCII,
        ]
        .into_iter()
        .map(|p| trailing_prefix_len(&self.buf, p))
        .max()
        .unwrap_or(0)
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
            ParserState::TagHeader { .. } => {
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

        let cleaned = if trimmed.is_empty() {
            "{}".to_string()
        } else {
            strip_accidental_code_fence(trimmed)
        };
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DsmlHeaderKind {
    Wrapper,
    Invoke,
    Other,
}

fn classify_dsml_header(header: &str) -> DsmlHeaderKind {
    let inner = header.trim().trim_start_matches('<').trim_end_matches('>');
    let (is_closing, rest) = if let Some(r) = inner.strip_prefix('/') {
        (true, r)
    } else {
        (false, inner)
    };
    let rest = rest
        .strip_prefix("｜DSML｜")
        .or_else(|| rest.strip_prefix("|DSML|"))
        .unwrap_or("")
        .trim_start();
    let tag_name = rest
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    match tag_name.as_str() {
        "function_calls" | "calls" => DsmlHeaderKind::Wrapper,
        "invoke" if !is_closing => DsmlHeaderKind::Invoke,
        "invoke" if is_closing => DsmlHeaderKind::Wrapper,
        _ => DsmlHeaderKind::Other,
    }
}

fn find_dsml_tag_close(buf: &str, expected_tag: &str) -> Option<(usize, usize)> {
    let mut search_from = 0;
    while search_from < buf.len() {
        let slice = &buf[search_from..];
        let full_pos = slice.find(DSML_CLOSE_FULL).map(|p| (p, DSML_CLOSE_FULL.len()));
        let ascii_pos = slice
            .find(DSML_CLOSE_ASCII)
            .map(|p| (p, DSML_CLOSE_ASCII.len()));
        let (rel_pos, prefix_len) = match (full_pos, ascii_pos) {
            (Some(a), Some(b)) => {
                if a.0 <= b.0 {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let abs_start = search_from + rel_pos;
        let after_prefix = &buf[abs_start + prefix_len..];
        let Some(gt_rel) = after_prefix.find('>') else {
            return None;
        };
        let tag_body = after_prefix[..gt_rel].trim().to_ascii_lowercase();
        if tag_body == expected_tag {
            return Some((abs_start, abs_start + prefix_len + gt_rel + 1));
        }
        search_from = abs_start + prefix_len + gt_rel + 1;
    }
    None
}

fn find_dsml_invoke_close(buf: &str) -> Option<(usize, usize)> {
    find_dsml_tag_close(buf, "invoke")
}

/// 将 DeepSeek DSML `<｜DSML｜invoke>` 内部载荷转换为标准 JSON 参数对象：
/// - 若包含 `<｜DSML｜parameter name="..." string="true|false">...</｜DSML｜parameter>`，组装为 JSON Object
/// - 若为空，返回 `{}`
/// - 否则按直接 JSON 字符串透传（交由后续 `validate_payload` 解析与 Schema 校验）
fn dsml_payload_to_json(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }

    let mut params = Map::new();
    let mut cursor = 0;
    let mut found_param = false;

    while cursor < raw.len() {
        let slice = &raw[cursor..];
        let full_pos = slice.find(DSML_OPEN_FULL).map(|p| (p, DSML_OPEN_FULL.len()));
        let ascii_pos = slice.find(DSML_OPEN_ASCII).map(|p| (p, DSML_OPEN_ASCII.len()));
        let (rel_pos, prefix_len) = match (full_pos, ascii_pos) {
            (Some(a), Some(b)) => {
                if a.0 <= b.0 {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let tag_start = cursor + rel_pos;
        let after_prefix = &raw[tag_start + prefix_len..];
        let Some(gt_rel) = after_prefix.find('>') else {
            break;
        };
        let header_inner = &after_prefix[..gt_rel];
        let tag_name = header_inner
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();

        let body_start = tag_start + prefix_len + gt_rel + 1;
        if tag_name != "parameter" {
            cursor = body_start;
            continue;
        }

        let Some((close_rel_start, close_rel_end)) =
            find_dsml_tag_close(&raw[body_start..], "parameter")
        else {
            break;
        };
        let val_str = &raw[body_start..body_start + close_rel_start];
        if let Some(param_name) = parse_attr(header_inner, "name") {
            found_param = true;
            let is_string_attr = parse_attr(header_inner, "string");
            let json_val = match is_string_attr.as_deref() {
                Some("true") => Value::String(val_str.to_string()),
                Some("false") => serde_json::from_str::<Value>(val_str.trim())
                    .unwrap_or_else(|_| Value::String(val_str.to_string())),
                _ => {
                    let vt = val_str.trim();
                    if let Ok(parsed) = serde_json::from_str::<Value>(vt) {
                        match parsed {
                            Value::Null
                            | Value::Bool(_)
                            | Value::Number(_)
                            | Value::Array(_)
                            | Value::Object(_) => parsed,
                            Value::String(_) => Value::String(val_str.to_string()),
                        }
                    } else {
                        Value::String(val_str.to_string())
                    }
                }
            };
            params.insert(param_name, json_val);
        }
        cursor = body_start + close_rel_end;
    }

    if found_param {
        serde_json::to_string(&Value::Object(params)).unwrap_or_else(|_| "{}".to_string())
    } else {
        raw.to_string()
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
    fn parses_deepseek_dsml_parameter_and_inline_json_streaming() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let full = concat!(
            "我先读取文件并检索关键字。\n",
            "<｜DSML｜function_calls>\n",
            "<｜DSML｜invoke name=\"read_file\">\n",
            "<｜DSML｜parameter name=\"path\" string=\"true\">Cargo.toml</｜DSML｜parameter>\n",
            "<｜DSML｜parameter name=\"offset\" string=\"false\">12</｜DSML｜parameter>\n",
            "</｜DSML｜invoke>\n",
            "</｜DSML｜function_calls>\n",
            "<｜DSML｜ calls>\n",
            "<｜DSML｜ invoke name=\"grep\">{\"pattern\":\"tokio\"}</｜DSML｜ invoke>\n",
            "</｜DSML｜ calls>\n",
            "全部完成。"
        );

        let char_boundaries: Vec<usize> = full.char_indices().map(|(i, _)| i).collect();

        for step in 1..=9 {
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
            assert!(!prose.contains("DSML"), "leaked DSML tag into prose: {prose}");
            assert!(prose.contains("我先读取文件并检索关键字。"));
            assert!(prose.contains("全部完成。"));
            assert_eq!(parser.tool_call_count(), 2);

            let calls: Vec<(String, Value)> = {
                let mut names = Vec::new();
                let mut args = Vec::new();
                for ev in &all_events {
                    match ev {
                        StreamEvent::ToolCallStart { name, .. } => names.push(name.clone()),
                        StreamEvent::ToolCallArgsDelta { delta, .. } => {
                            args.push(serde_json::from_str::<Value>(delta).unwrap());
                        }
                        _ => {}
                    }
                }
                names.into_iter().zip(args).collect()
            };
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].0, "read_file");
            assert_eq!(calls[0].1, json!({"path": "Cargo.toml", "offset": 12}));
            assert_eq!(calls[1].0, "grep");
            assert_eq!(calls[1].1, json!({"pattern": "tokio"}));
        }
    }

    #[test]
    fn dsml_unknown_tool_respects_fallback_to_text_policy() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let raw = "<｜DSML｜ calls><｜DSML｜ invoke name=\"hallucinated_tool\">{\"a\":1}</｜DSML｜ invoke></｜DSML｜ calls>";

        let mut strict = StreamingToolParser::new(nonce, &sample_tools(), true, true).unwrap();
        let err = strict.push(raw).unwrap_err();
        assert!(matches!(err, TransportError::SchemaViolation { .. }));

        let mut fallback = StreamingToolParser::with_policy(
            nonce,
            &sample_tools(),
            true,
            true,
            ToolParsePolicy::FallbackToText,
        )
        .unwrap();
        let mut events = fallback.push(raw).unwrap();
        events.extend(fallback.finish().unwrap());
        assert_eq!(fallback.tool_call_count(), 0);
        let prose: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(prose.contains("hallucinated_tool"));
    }

    #[test]
    fn empty_wb_call_body_defaults_to_empty_json_object() {
        let nonce = "9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f";
        let tools = vec![ToolDef {
            name: "agent-desktop_desktop_status".into(),
            description: "Get desktop status".into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            raw_text_mode: false,
        }];
        let mut parser = StreamingToolParser::new(nonce, &tools, true, true).unwrap();
        let input = format!(
            "<wb_call_{nonce} name=\"agent-desktop_desktop_status\"></wb_call_{nonce}>\n\
             <wb_call_{nonce} name=\"agent-desktop_desktop_status\">   \n  </wb_call_{nonce}>"
        );
        let mut events = parser.push(&input).unwrap();
        events.extend(parser.finish().unwrap());
        assert_eq!(parser.tool_call_count(), 2);
        let args: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCallArgsDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(args, vec!["{}", "{}"]);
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
