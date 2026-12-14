use gateway_core::{CanonicalMessage, CanonicalRequest, ContentPart, Role, ToolResultBlock};
use sha2::{Digest, Sha256};

/// 计算规范请求的滚动 SHA-256 哈希链：
/// H_0 = SHA256(model || norm(system) || norm(tools_sig) || norm(tool_choice))
/// H_i = SHA256(H_{i-1} || role_i || norm(parts_i))
pub fn compute_rolling_hashes(req: &CanonicalRequest) -> Vec<String> {
    let mut h0 = Sha256::new();
    h0.update(req.model.as_bytes());
    h0.update(b"\x1e");
    for sb in &req.system_blocks {
        h0.update(sb.text.trim().as_bytes());
        h0.update(b"\x1f");
    }
    h0.update(b"\x1e");
    for t in &req.tools {
        h0.update(t.name.as_bytes());
        h0.update(b":");
        h0.update(t.input_schema.to_string().as_bytes());
        h0.update(b"\x1f");
    }
    h0.update(b"\x1e");
    let choice_json = serde_json::to_string(&req.tool_choice).unwrap_or_default();
    h0.update(choice_json.as_bytes());

    let mut prev = hex::encode(h0.finalize());
    let mut chain = Vec::with_capacity(req.messages.len() + 1);
    chain.push(prev.clone());

    for msg in &req.messages {
        prev = next_message_hash(&prev, msg);
        chain.push(prev.clone());
    }
    chain
}

pub fn next_message_hash(prev_hash: &str, msg: &CanonicalMessage) -> String {
    let mut h = Sha256::new();
    h.update(prev_hash.as_bytes());
    h.update(b"\x1e");
    h.update(role_tag(msg.role).as_bytes());
    h.update(b"\x1f");
    for part in &msg.parts {
        hash_part(&mut h, part);
        h.update(b"\x1d");
    }
    hex::encode(h.finalize())
}

/// 计算两个滚动哈希链的最长公共前缀长度（不含 H_0；若 H_0 不一致返回 0）
pub fn common_prefix_len(tab_chain: &[String], req_chain: &[String]) -> usize {
    if tab_chain.is_empty() || req_chain.is_empty() || tab_chain[0] != req_chain[0] {
        return 0;
    }
    let max_msg = (tab_chain.len() - 1).min(req_chain.len() - 1);
    let mut matched = 0;
    for i in 1..=max_msg {
        if tab_chain[i] == req_chain[i] {
            matched += 1;
        } else {
            break;
        }
    }
    matched
}

fn role_tag(role: Role) -> &'static str {
    match role {
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn hash_part(h: &mut Sha256, part: &ContentPart) {
    match part {
        ContentPart::Text { text, .. } => {
            h.update(b"text:");
            h.update(text.trim().as_bytes());
        }
        ContentPart::Refusal { text: s } => {
            h.update(b"refusal:");
            h.update(s.trim().as_bytes());
        }
        ContentPart::Thinking { text, .. } => {
            h.update(b"thinking:");
            h.update(text.trim().as_bytes());
        }
        ContentPart::RedactedThinking { data } => {
            h.update(b"redacted:");
            h.update(data.as_bytes());
        }
        ContentPart::ReasoningItem { id, summary, .. } => {
            h.update(b"reasoning:");
            if let Some(id) = id {
                h.update(id.as_bytes());
            }
            for s in summary {
                h.update(s.as_bytes());
            }
        }
        ContentPart::CompactionBlock { raw } => {
            h.update(b"compaction:");
            h.update(raw.to_string().as_bytes());
        }
        ContentPart::ImageBase64 { mime, data_b64, .. } => {
            h.update(b"img64:");
            h.update(mime.as_bytes());
            h.update(data_b64.as_bytes());
        }
        ContentPart::ImageUrl { url, .. } => {
            h.update(b"imgurl:");
            h.update(url.as_bytes());
        }
        ContentPart::Document { mime, filename, .. } => {
            h.update(b"doc:");
            h.update(mime.as_bytes());
            if let Some(f) = filename {
                h.update(f.as_bytes());
            }
        }
        ContentPart::ToolCall {
            id,
            name,
            arguments_raw,
            ..
        } => {
            h.update(b"call:");
            h.update(id.as_bytes());
            h.update(b":");
            h.update(name.as_bytes());
            h.update(b":");
            h.update(arguments_raw.trim().as_bytes());
        }
        ContentPart::ToolResult {
            call_id,
            content_blocks,
            is_error,
            ..
        } => {
            h.update(b"result:");
            h.update(call_id.as_bytes());
            h.update(if *is_error { b":1:" } else { b":0:" });
            for b in content_blocks {
                match b {
                    ToolResultBlock::Text { text: t } => h.update(t.trim().as_bytes()),
                    ToolResultBlock::ImageBase64 { mime, data_b64 } => {
                        h.update(mime.as_bytes());
                        h.update(data_b64.as_bytes());
                    }
                    ToolResultBlock::Opaque { raw: v } => h.update(v.to_string().as_bytes()),
                }
            }
        }
        ContentPart::Opaque { raw, .. } => {
            h.update(b"opaque:");
            h.update(raw.to_string().as_bytes());
        }
    }
}
