use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSseEvent {
    Thinking(String),
    Text(String),
    Done,
    Error(String),
}

/// DeepSeek SSE 分段解析器（与 providers/deepseek/hook.js 同构，用于 Rust 单元测试覆盖）
#[derive(Default)]
pub struct DeepseekSseParser {
    fragments: Vec<DeepseekFragment>,
    active_idx: Option<usize>,
    current_path: String,
    done_emitted: bool,
}

struct DeepseekFragment {
    id: String,
    frag_type: String,
    sent_len: usize,
}

impl DeepseekSseParser {
    pub fn push_line(&mut self, line: &str) -> Vec<ParsedSseEvent> {
        let trimmed = line.trim_end_matches('\r');
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return Vec::new();
        };
        let raw = rest.trim();
        if raw.is_empty() {
            return Vec::new();
        }
        if raw == "[DONE]" {
            return self.emit_done_once();
        }
        let Ok(obj) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        let path = obj.get("p").and_then(Value::as_str);
        let op = obj.get("o").and_then(Value::as_str);
        let val = obj.get("v");

        if path.is_some() || val.is_some() {
            self.apply_patch(path, op, val, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<ParsedSseEvent> {
        self.emit_done_once()
    }

    fn emit_done_once(&mut self) -> Vec<ParsedSseEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        vec![ParsedSseEvent::Done]
    }

    fn apply_patch(
        &mut self,
        path: Option<&str>,
        op: Option<&str>,
        val: Option<&Value>,
        out: &mut Vec<ParsedSseEvent>,
    ) {
        if let Some(p) = path {
            if !p.is_empty() {
                self.current_path = p.to_string();
            }
        }
        let p = path.unwrap_or(&self.current_path).to_string();
        let op_upper = op.unwrap_or("").to_ascii_uppercase();

        if p == "response/status" && val.and_then(Value::as_str) == Some("FINISHED") {
            return;
        }
        if is_deepseek_metadata_path(&p) {
            return;
        }

        if p == "response/fragments" {
            if let Some(arr) = val.and_then(Value::as_array) {
                for frag in arr {
                    self.upsert_fragment(frag, out);
                }
            }
            return;
        }

        if p.starts_with("response/fragments/") && p.ends_with("/content") {
            if let Some(s) = val.and_then(Value::as_str) {
                self.append_by_path(&p, s, &op_upper, out);
            }
            return;
        }

        if let Some(arr) = val.and_then(Value::as_array) {
            for item in arr {
                if let Some(sub_p) = item.get("p").and_then(Value::as_str) {
                    self.apply_patch(
                        Some(sub_p),
                        item.get("o").and_then(Value::as_str),
                        item.get("v"),
                        out,
                    );
                } else if item.get("type").is_some() {
                    self.upsert_fragment(item, out);
                }
            }
            return;
        }

        if let Some(s) = val.and_then(Value::as_str) {
            if !is_deepseek_metadata_value(s) {
                self.append_by_path(&p, s, &op_upper, out);
            }
        }
    }

    fn upsert_fragment(&mut self, frag: &Value, out: &mut Vec<ParsedSseEvent>) {
        let Some(obj) = frag.as_object() else {
            return;
        };
        let id = obj
            .get("id")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| format!("idx_{}", self.fragments.len()));
        let ftype = obj
            .get("type")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_uppercase());
        let content = obj.get("content").and_then(Value::as_str).unwrap_or("");

        let idx = if let Some(pos) = self.fragments.iter().position(|f| f.id == id) {
            if let Some(t) = ftype {
                self.fragments[pos].frag_type = t;
            }
            pos
        } else {
            self.fragments.push(DeepseekFragment {
                id,
                frag_type: ftype.unwrap_or_else(|| "RESPONSE".into()),
                sent_len: 0,
            });
            self.fragments.len() - 1
        };
        self.active_idx = Some(idx);

        let entry = &mut self.fragments[idx];
        let content_chars = content.chars().count();
        if content_chars > entry.sent_len {
            let delta: String = content.chars().skip(entry.sent_len).collect();
            entry.sent_len = content_chars;
            if let Some(ev) = make_frag_event(&entry.frag_type, delta) {
                out.push(ev);
            }
        }
    }

    fn append_by_path(
        &mut self,
        path: &str,
        delta: &str,
        op_upper: &str,
        out: &mut Vec<ParsedSseEvent>,
    ) {
        if delta.is_empty() || is_deepseek_metadata_path(path) {
            return;
        }
        let idx = resolve_frag_index(path, self.fragments.len(), self.active_idx);
        if let Some(i) = idx {
            let entry = &mut self.fragments[i];
            let delta_chars = delta.chars().count();
            if op_upper == "SET" {
                if delta_chars > entry.sent_len {
                    let diff: String = delta.chars().skip(entry.sent_len).collect();
                    entry.sent_len = delta_chars;
                    if let Some(ev) = make_frag_event(&entry.frag_type, diff) {
                        out.push(ev);
                    }
                }
            } else {
                entry.sent_len += delta_chars;
                if let Some(ev) = make_frag_event(&entry.frag_type, delta.to_string()) {
                    out.push(ev);
                }
            }
        }
    }
}

fn resolve_frag_index(path: &str, len: usize, active_idx: Option<usize>) -> Option<usize> {
    if let Some(rest) = path.strip_prefix("response/fragments/") {
        let seg = rest.split('/').next().unwrap_or("");
        if let Ok(raw) = seg.parse::<isize>() {
            if raw < 0 {
                let target = len as isize + raw;
                if target >= 0 && (target as usize) < len {
                    return Some(target as usize);
                }
            } else if (raw as usize) < len {
                return Some(raw as usize);
            }
        }
    }
    active_idx
}

fn make_frag_event(frag_type: &str, text: String) -> Option<ParsedSseEvent> {
    if text.is_empty() {
        return None;
    }
    match frag_type {
        "THINK" | "REASONING" => Some(ParsedSseEvent::Thinking(text)),
        "RESPONSE" | "TEXT" => Some(ParsedSseEvent::Text(text)),
        _ => None,
    }
}

fn is_deepseek_metadata_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.contains("status")
        || p.contains("elapsed")
        || p.contains("token")
        || p.contains("_id")
        || p.ends_with("/id")
}

fn is_deepseek_metadata_value(v: &str) -> bool {
    matches!(v.trim(), "FINISHED" | "WIP" | "INCOMPLETE" | "READY")
}

/// 腾讯元宝 SSE 解析器（与 providers/yuanbao/hook.js 同构，用于 Rust 单元测试覆盖）
#[derive(Default)]
pub struct YuanbaoSseParser {
    done_emitted: bool,
    errored: bool,
}

impl YuanbaoSseParser {
    pub fn is_chat_url(url: &str) -> bool {
        let Some(pos) = url.find("/api/chat/") else {
            return false;
        };
        let rest = &url[pos + "/api/chat/".len()..];
        let seg = rest.split(&['/', '?', '#'][..]).next().unwrap_or("");
        if seg.is_empty() || is_excluded_yuanbao_segment(seg) {
            return false;
        }
        if let Some(sub) = rest.split('/').nth(1) {
            let sub_seg = sub.split(&['?', '#'][..]).next().unwrap_or("");
            if is_excluded_yuanbao_segment(sub_seg) {
                return false;
            }
        }
        true
    }

    pub fn push_line(&mut self, line: &str) -> Vec<ParsedSseEvent> {
        let trimmed = line.trim_end_matches('\r');
        let Some(rest) = trimmed.strip_prefix("data:") else {
            return Vec::new();
        };
        let raw = rest.trim();
        if raw.is_empty() || is_yuanbao_control_line(raw) {
            return Vec::new();
        }
        if raw == "[DONE]" {
            return self.emit_done_once();
        }
        let Ok(obj) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match kind {
            "tips" => {}
            "deepSearch" => {
                if let Some(contents) = obj.get("contents").and_then(Value::as_array) {
                    for item in contents {
                        if item.get("type").and_then(Value::as_str) == Some("text") {
                            let msg = item
                                .get("msg")
                                .or_else(|| item.get("content"))
                                .or_else(|| item.get("text"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !msg.is_empty() && !is_yuanbao_control_line(msg.trim()) {
                                out.push(ParsedSseEvent::Thinking(msg.to_string()));
                            }
                        }
                    }
                }
            }
            "deepSearchAgent" => {
                if let Some(contents) = obj.get("contents").and_then(Value::as_array) {
                    for item in contents {
                        if item.get("type").and_then(Value::as_str) == Some("text") {
                            let msg = item
                                .get("msg")
                                .or_else(|| item.get("content"))
                                .or_else(|| item.get("text"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !msg.is_empty() && !is_yuanbao_control_line(msg.trim()) {
                                out.push(ParsedSseEvent::Text(msg.to_string()));
                            }
                        }
                    }
                }
            }
            "text" | "answer" | "content" => {
                let text = obj
                    .get("msg")
                    .or_else(|| obj.get("content"))
                    .or_else(|| obj.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !text.is_empty() && !is_yuanbao_control_line(text.trim()) {
                    out.push(ParsedSseEvent::Text(text.to_string()));
                }
            }
            "meta" => {
                if let Some(code) = obj.get("modelErrorCode").and_then(Value::as_i64) {
                    if code != 0 {
                        self.errored = true;
                        let msg = obj
                            .get("modelErrorMsg")
                            .or_else(|| obj.get("msg"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("Yuanbao modelErrorCode={code}"));
                        out.push(ParsedSseEvent::Error(msg));
                        return out;
                    }
                }
                if obj.get("stopReason").and_then(Value::as_str).is_some() {
                    out.extend(self.emit_done_once());
                }
            }
            _ => {}
        }
        out
    }

    fn emit_done_once(&mut self) -> Vec<ParsedSseEvent> {
        if self.done_emitted || self.errored {
            return Vec::new();
        }
        self.done_emitted = true;
        vec![ParsedSseEvent::Done]
    }
}

fn is_excluded_yuanbao_segment(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "prechat" | "title" | "repeat" | "stop" | "clear" | "feedback" | "share"
    )
}

fn is_yuanbao_control_line(s: &str) -> bool {
    (s.starts_with("[MSGINDEX:") || s.starts_with("[TRACEID:")) && s.ends_with(']')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_tracks_think_and_response_fragments_with_dedup_and_metadata_filter() {
        let mut p = DeepseekSseParser::default();
        let lines = [
            r#"data: {"p":"response/fragments","v":[{"id":1,"type":"THINK","content":"先分析"}]}"#,
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":"问题。"}"#,
            r#"data: {"p":"response/fragments/-1/elapsed_secs","v":1.2}"#,
            r#"data: {"p":"response/fragments","v":[{"id":1,"type":"THINK","content":"先分析问题。"},{"id":2,"type":"RESPONSE","content":"答案是"}]}"#,
            r#"data: {"p":"response/fragments/-1/content","o":"APPEND","v":" 42。"}"#,
            r#"data: {"p":"response/status","v":"FINISHED"}"#,
            r#"data: {"p":"response/accumulated_token_usage","v":123}"#,
            r#"data: {"p":"response/message_id","v":"msg_99"}"#,
            r#"data: [DONE]"#,
        ];
        let mut events = Vec::new();
        for l in lines {
            events.extend(p.push_line(l));
        }
        assert_eq!(
            events,
            vec![
                ParsedSseEvent::Thinking("先分析".into()),
                ParsedSseEvent::Thinking("问题。".into()),
                ParsedSseEvent::Text("答案是".into()),
                ParsedSseEvent::Text(" 42。".into()),
                ParsedSseEvent::Done,
            ]
        );
    }

    #[test]
    fn yuanbao_parses_deepsearch_text_meta_and_ignores_noise() {
        assert!(YuanbaoSseParser::is_chat_url("https://yuanbao.tencent.com/api/chat/abc123"));
        assert!(!YuanbaoSseParser::is_chat_url("https://yuanbao.tencent.com/api/chat/prechat"));
        assert!(!YuanbaoSseParser::is_chat_url("https://yuanbao.tencent.com/api/chat/title"));
        assert!(!YuanbaoSseParser::is_chat_url("https://yuanbao.tencent.com/api/chat/abc123/stop"));

        let mut p = YuanbaoSseParser::default();
        let lines = [
            r#"data: [MSGINDEX:1]"#,
            r#"data: [TRACEID:xyz]"#,
            r#"data: {"type":"tips","msg":"正在思考..."}"#,
            r#"data: {"type":"deepSearch","contents":[{"type":"text","msg":"检索中"},{"type":"link","msg":"ignore"}]}"#,
            r#"data: {"type":"text","msg":"你好，"}"#,
            r#"data: {"type":"answer","content":"世界！"}"#,
            r#"data: {"type":"meta","modelErrorCode":0,"stopReason":"stop"}"#,
            r#"data: [DONE]"#,
        ];
        let mut events = Vec::new();
        for l in lines {
            events.extend(p.push_line(l));
        }
        assert_eq!(
            events,
            vec![
                ParsedSseEvent::Thinking("检索中".into()),
                ParsedSseEvent::Text("你好，".into()),
                ParsedSseEvent::Text("世界！".into()),
                ParsedSseEvent::Done,
            ]
        );
    }

    #[test]
    fn yuanbao_reports_nonzero_model_error_code() {
        let mut p = YuanbaoSseParser::default();
        let evs = p.push_line(
            r#"data: {"type":"meta","modelErrorCode":1004,"modelErrorMsg":"rate limit exceeded"}"#,
        );
        assert_eq!(evs, vec![ParsedSseEvent::Error("rate limit exceeded".into())]);
    }

    #[test]
    fn yuanbao_parses_deepsearch_agent_text_blocks() {
        let mut p = YuanbaoSseParser::default();
        let lines = [
            r#"data: {"type":"deepSearchAgent","contents":[{"type":"step","msg":"ignore"},{"type":"text","msg":"元宝深度检索正文。"}]}"#,
            r#"data: {"type":"deepSearchAgent","contents":[{"type":"text","content":"补充内容"}]}"#,
            r#"data: [DONE]"#,
        ];
        let mut events = Vec::new();
        for l in lines {
            events.extend(p.push_line(l));
        }
        assert_eq!(
            events,
            vec![
                ParsedSseEvent::Text("元宝深度检索正文。".into()),
                ParsedSseEvent::Text("补充内容".into()),
                ParsedSseEvent::Done,
            ]
        );
    }
}
