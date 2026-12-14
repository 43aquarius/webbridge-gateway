use std::path::Path;

/// 默认禁止上传的敏感文件路径 Glob 规则
pub const DEFAULT_NEVER_UPLOAD_GLOBS: &[&str] = &["**/.env*", "**/*.pem", "**/*.key", "**/id_rsa*"];

/// 检查给定路径是否命中禁止上传规则（简单高效通配匹配，无需外部正则引擎）
pub fn is_never_upload_path(path: &str, globs: &[String]) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let basename = Path::new(&normalized)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&normalized);

    for g in globs {
        let pat = g.replace('\\', "/").to_ascii_lowercase();
        let target = if let Some(stripped) = pat.strip_prefix("**/") {
            stripped
        } else {
            pat.as_str()
        };
        if wildcard_match(target, basename) || wildcard_match(&pat, &normalized) {
            return true;
        }
    }
    false
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 扫描并脱敏附件文本中的常见敏感密钥（API Key / Token / PEM 私钥）
/// 返回 `(脱敏后文本, 命中脱敏次数)`
pub fn redact_secrets(input: &str) -> (String, usize) {
    let mut text = input.to_string();
    let mut count = 0usize;

    // 1) PEM 私钥块脱敏
    while let Some(start) = text.find("-----BEGIN ") {
        if let Some(rel_end) = text[start..].find("-----END ") {
            let end_line_start = start + rel_end;
            let end_pos = text[end_line_start..]
                .find("-----")
                .and_then(|_| {
                    let after_prefix = end_line_start + "-----END ".len();
                    text[after_prefix..].find("-----").map(|p| after_prefix + p + 5)
                })
                .unwrap_or(text.len());
            text.replace_range(start..end_pos, "[REDACTED_PRIVATE_KEY]");
            count += 1;
        } else {
            break;
        }
    }

    // 2) 常见前缀令牌（sk- / ghp_ / gho_ / AKIA / xoxb- / AIza）
    let prefixes = [
        ("sk-ant-", 16usize),
        ("sk-proj-", 16usize),
        ("sk-", 16usize),
        ("ghp_", 16usize),
        ("gho_", 16usize),
        ("AKIA", 16usize),
        ("xoxb-", 16usize),
        ("AIza", 20usize),
    ];

    for (prefix, min_total_len) in prefixes {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find(prefix) {
            let start = search_from + rel;
            let mut end = start + prefix.len();
            let bytes = text.as_bytes();
            while end < bytes.len() {
                let b = bytes[end];
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                    end += 1;
                } else {
                    break;
                }
            }
            if end - start >= min_total_len {
                let replacement = format!("[REDACTED_{}TOKEN]", prefix.trim_end_matches(&['-', '_'][..]));
                text.replace_range(start..end, &replacement);
                search_from = start + replacement.len();
                count += 1;
            } else {
                search_from = end;
            }
        }
    }

    (text, count)
}

/// 剥除 URL 中的 query 与 fragment，仅保留脱敏路径
pub fn sanitize_web_url(url: &str) -> String {
    let trimmed = url.trim();
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    without_query.to_string()
}

/// 仅保留文件名 basename，绝不落盘本机绝对路径
pub fn sanitize_filename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment")
        .to_string()
}

/// 脱敏错误详情并截断至 512 字符
pub fn sanitize_error_detail(err: &str) -> String {
    let (redacted, _) = redact_secrets(err);
    let chars: Vec<char> = redacted.chars().collect();
    if chars.len() <= 512 {
        redacted
    } else {
        chars.into_iter().take(509).collect::<String>() + "..."
    }
}
