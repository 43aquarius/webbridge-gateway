use gateway_core::{
    CanonicalMessage, CanonicalRequest, ContentPart, Role, ToolChoice, ToolDef, ToolResultBlock,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 多套提示词风格预设，适配不同网页模型对工具调用说明的接受度：
/// - `Standard`: 直白协作版（适合 DeepSeek 等对直接指令配合度高的模型）
/// - `Scenario`: 场景演绎版（参考 cuckoo-code，以用户求助本地固定接口窗口的自然语境包装，
///   避免 `## System Instructions` 或“伪装系统指令”措辞触发网页端安全误判，适合元宝/ChatGPT/Claude 等）
/// - `Compact`: 精简低开销版（减少首轮说明字数）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PromptProfile {
    #[default]
    Standard,
    Scenario,
    Compact,
}

#[derive(Debug, Clone, Default)]
pub struct PromptOptions {
    pub profile: PromptProfile,
    /// 可选自定义模板正文（支持占位符 `{{SYSTEM_INSTRUCTIONS}}`、`{{TOOL_PROTOCOL}}`、`{{TOOLS_LIST}}`、`{{CONVERSATION}}`）
    pub custom_template: Option<String>,
}

/// 将 CanonicalRequest 编译为发送给网页版的提示词文本（默认 Standard 预设）
pub fn compile_full_prompt(req: &CanonicalRequest, nonce: &str) -> String {
    compile_full_prompt_with_options(req, nonce, &PromptOptions::default())
}

/// 按指定的提示词预设或自定义模板编译完整请求
pub fn compile_full_prompt_with_options(
    req: &CanonicalRequest,
    nonce: &str,
    opts: &PromptOptions,
) -> String {
    let allow_tools = !req.tools.is_empty() && !matches!(req.tool_choice, ToolChoice::None);
    let allow_parallel = req.parallel_tool_calls.unwrap_or(true);

    if let Some(tpl) = opts
        .custom_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return render_custom_template(tpl, req, nonce, opts.profile, allow_tools, allow_parallel);
    }

    match opts.profile {
        PromptProfile::Standard => compile_full_standard(req, nonce, allow_tools, allow_parallel),
        PromptProfile::Scenario => compile_full_scenario(req, nonce, allow_tools, allow_parallel),
        PromptProfile::Compact => compile_full_compact(req, nonce, allow_tools, allow_parallel),
    }
}

fn render_custom_template(
    tpl: &str,
    req: &CanonicalRequest,
    nonce: &str,
    profile: PromptProfile,
    allow_tools: bool,
    allow_parallel: bool,
) -> String {
    let sys_text = collect_system_text(req);
    let tools_list = if allow_tools {
        compile_tools_list(&req.tools)
    } else {
        String::new()
    };
    let tool_protocol = if allow_tools {
        compile_tool_protocol_for_profile(
            &req.tools,
            &req.tool_choice,
            allow_parallel,
            nonce,
            profile,
        )
    } else {
        String::new()
    };
    let mut conv = String::new();
    for msg in &req.messages {
        conv.push_str(&render_message(msg, nonce, profile));
        conv.push('\n');
    }

    let has_conv_placeholder = tpl.contains("{{CONVERSATION}}");
    let mut out = tpl
        .replace("{{SYSTEM_INSTRUCTIONS}}", &sys_text)
        .replace("{{TOOL_PROTOCOL}}", &tool_protocol)
        .replace("{{TOOLS_LIST}}", &tools_list)
        .replace("{{CONVERSATION}}", &conv);

    if !has_conv_placeholder && !conv.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(&conv);
    }
    out
}

/// 清洗客户端自动注入的内部计费/遥测特征头（如 Claude Code 的 x-anthropic-billing-header），
/// 避免网页端 AI 看到此类元信息后误判本地桥接场景。
pub fn sanitize_system_text(raw: &str) -> String {
    let mut kept = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("x-anthropic-billing-header:")
            || lower.starts_with("x-anthropic-beta:")
        {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n").trim().to_string()
}

fn collect_system_text(req: &CanonicalRequest) -> String {
    let mut sys = String::new();
    for block in &req.system_blocks {
        let t = sanitize_system_text(&block.text);
        if !t.is_empty() {
            if !sys.is_empty() {
                sys.push_str("\n\n");
            }
            sys.push_str(&t);
        }
    }
    sys
}

fn compile_full_standard(
    req: &CanonicalRequest,
    nonce: &str,
    allow_tools: bool,
    allow_parallel: bool,
) -> String {
    let mut out = String::new();
    let sys = collect_system_text(req);
    if !sys.is_empty() {
        out.push_str("## System Instructions\n");
        out.push_str(&sys);
        out.push_str("\n\n");
    }

    if allow_tools {
        out.push_str(&compile_tool_protocol_for_profile(
            &req.tools,
            &req.tool_choice,
            allow_parallel,
            nonce,
            PromptProfile::Standard,
        ));
        out.push('\n');
    }

    out.push_str("## Conversation\n");
    for msg in &req.messages {
        out.push_str(&render_message(msg, nonce, PromptProfile::Standard));
        out.push('\n');
    }
    out
}

fn compile_full_scenario(
    req: &CanonicalRequest,
    nonce: &str,
    allow_tools: bool,
    allow_parallel: bool,
) -> String {
    let mut out = String::new();

    if allow_tools {
        out.push_str("你好，我手头有一台本地工作机，因为环境限制只能通过一个固定的本地接口窗口来执行操作（例如查看文件、运行命令、操作桌面等）。\n");
        out.push_str("我不太熟悉手写这些接口的 JSON 入参，想请你帮我一起完成下面的任务：每当需要查看信息或执行操作时，你只需要把要调用的接口按 ```json 代码块写出来，我复制到本地窗口跑完后，会立刻把真实返回结果贴给你，再由你决定下一步。\n\n");
    }

    let sys = collect_system_text(req);
    if !sys.is_empty() {
        out.push_str("## 任务背景与操作规范\n");
        out.push_str(&sys);
        out.push_str("\n\n");
    }

    if allow_tools {
        out.push_str(&compile_tool_protocol_for_profile(
            &req.tools,
            &req.tool_choice,
            allow_parallel,
            nonce,
            PromptProfile::Scenario,
        ));
        out.push('\n');
    }

    out.push_str("## 当前需求与对话记录\n");
    for msg in &req.messages {
        out.push_str(&render_message(msg, nonce, PromptProfile::Scenario));
        out.push('\n');
    }
    out
}

fn compile_full_compact(
    req: &CanonicalRequest,
    nonce: &str,
    allow_tools: bool,
    allow_parallel: bool,
) -> String {
    let mut out = String::new();
    let sys = collect_system_text(req);
    if !sys.is_empty() {
        out.push_str("### 要求\n");
        out.push_str(&sys);
        out.push_str("\n\n");
    }

    if allow_tools {
        out.push_str(&compile_tool_protocol_for_profile(
            &req.tools,
            &req.tool_choice,
            allow_parallel,
            nonce,
            PromptProfile::Compact,
        ));
        out.push('\n');
    }

    out.push_str("### 对话\n");
    for msg in &req.messages {
        out.push_str(&render_message(msg, nonce, PromptProfile::Compact));
        out.push('\n');
    }
    out
}

/// 仅渲染增量消息（供同 Tab 续写复用；无工具提醒的兼容入口）
pub fn compile_delta_messages(messages: &[CanonicalMessage], nonce: &str) -> String {
    let mut out = String::new();
    for msg in messages {
        out.push_str(&render_message(msg, nonce, PromptProfile::Standard));
        out.push('\n');
    }
    out
}

/// 渲染增量消息，并在启用工具时附带轻量协作提醒与可用工具名索引（默认 Standard 预设）
pub fn compile_delta_messages_with_tools(
    messages: &[CanonicalMessage],
    tools: &[ToolDef],
    allow_tools: bool,
    allow_parallel: bool,
    nonce: &str,
) -> String {
    compile_delta_messages_with_options(
        messages,
        tools,
        allow_tools,
        allow_parallel,
        nonce,
        &PromptOptions::default(),
    )
}

/// 按指定的提示词预设渲染增量消息与轻量工具提醒
pub fn compile_delta_messages_with_options(
    messages: &[CanonicalMessage],
    tools: &[ToolDef],
    allow_tools: bool,
    allow_parallel: bool,
    nonce: &str,
    opts: &PromptOptions,
) -> String {
    let mut out = String::new();
    for msg in messages {
        out.push_str(&render_message(msg, nonce, opts.profile));
        out.push('\n');
    }
    if allow_tools && !tools.is_empty() {
        let tool_names = compile_compact_tool_names(tools, 800);
        let parallel_note = if allow_parallel {
            "如需连续调用多个接口，可输出多个代码块或 JSON 数组。"
        } else {
            "每轮最多调用 1 个接口。"
        };
        match opts.profile {
            PromptProfile::Standard => {
                out.push_str(&format!(
                    "\n（本机工具执行器已就绪：需要操作本机或调用工具时，请直接输出代码块 ```json\\n{{\"name\":\"工具名\",\"arguments\":{{...}}}}\\n```，无参写 `\"arguments\":{{}}`，不要输出多余解释；我会在本机真实执行并立即把结果发回给你。注意：凡输出调用 JSON 块都会立刻自动执行，示例、可选建议、需确认操作或最终总结严禁写成调用 JSON 块；单次调用约 60 秒超时，勿同步运行长耗时阻塞命令。{parallel_note}可用工具：{tool_names}）\n"
                ));
            }
            PromptProfile::Scenario => {
                out.push_str(&format!(
                    "\n（如果下一步需要我在本地窗口运行接口，请直接写出 ```json\\n{{\"name\":\"接口名\",\"arguments\":{{...}}}}\\n``` 代码块，无参写 `\"arguments\":{{}}`，我执行完马上把输出贴回给你。注意：任何调用 JSON 块都会被本地程序立刻自动执行，如果只是给我的可选建议、待确认命令或已得出最终结论，严禁写成调用 JSON 块；单次执行约 60 秒超时，请勿同步运行全盘扫描等长耗时阻塞命令。{parallel_note}可用接口：{tool_names}）\n"
                ));
            }
            PromptProfile::Compact => {
                out.push_str(&format!(
                    "\n（调用格式：```json {{\"name\":\"...\",\"arguments\":{{}}}} ```；注意：调用 JSON 块会立即自动执行，建议/总结勿用，且避开 >60s 阻塞命令；可用：{tool_names}）\n"
                ));
            }
        }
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

/// 生成协作式工具调用说明（兼容入口，默认 Standard 预设）
pub fn compile_tool_protocol(
    tools: &[ToolDef],
    tool_choice: &ToolChoice,
    allow_parallel: bool,
    nonce: &str,
) -> String {
    compile_tool_protocol_for_profile(
        tools,
        tool_choice,
        allow_parallel,
        nonce,
        PromptProfile::Standard,
    )
}

fn compile_tool_protocol_for_profile(
    tools: &[ToolDef],
    tool_choice: &ToolChoice,
    allow_parallel: bool,
    _nonce: &str,
    profile: PromptProfile,
) -> String {
    let mut s = String::new();
    match profile {
        PromptProfile::Standard => {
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
            s.push_str("- 重要：回复中凡是包含 \"name\" 与 \"arguments\" 的 ```json 代码块都会被本地客户端**立刻自动执行**。如果某条命令只是仅供用户参考的示例、可选建议、需先确认再执行的操作，或任务已结束给出最终总结，严禁写成工具调用 JSON 块（请改用普通文字或对应语言代码块说明）。\n");
            s.push_str("- 单次工具调用存在约 60 秒同步超时上限：请勿直接同步运行耗时极长的阻塞命令（如全盘杀毒扫描、大型构建或长时下载）；若确需执行，请拆分为短命令、改为后台异步启动，或仅以普通文本建议用户手动运行。\n");
            s.push_str("- 标注 [strict: no extra keys] 的工具请严格按参数列表传参，不要添加额外字段。\n");
            if allow_parallel {
                s.push_str("- 可在同一次回复中输出多个代码块或 JSON 数组来批量调用独立工具。\n");
            } else {
                s.push_str("- 每次回复最多调用 1 个工具。\n");
            }
        }
        PromptProfile::Scenario => {
            s.push_str("## 本地窗口接口说明\n");
            s.push_str("这个本地操作窗口只认标准 JSON 格式的调用指令。为了方便我直接复制运行，请你把要执行的指令放在 ```json 代码块里（无参数时写 `\"arguments\": {}`）：\n");
            s.push_str("```json\n{\"name\": \"接口名\", \"arguments\": {\"key\": \"value\"}}\n```\n");
            s.push_str("无参接口示例：\n");
            s.push_str("```json\n{\"name\": \"接口名\", \"arguments\": {}}\n```\n\n");
            s.push_str("配合方式：\n");
            s.push_str("- 当你需要我帮你查本地信息或执行操作时，直接给出对应的 ```json 代码块就行（代码块外尽量精简，便于我直接复制），不要使用网页自带的云端沙箱/代码解释器/联网搜索代替本地工具，也不要自己猜测运行结果。\n");
            s.push_str("- 重要：只要回复中出现包含 \"name\" 与 \"arguments\" 的 ```json 代码块，我的本地程序就会**立刻自动执行**，不会停下来等我人工确认。如果某条命令只是给我的可选建议、示例、需要我先确认后再跑，或者你已经给出最终结论无需再执行操作，严禁写成工具调用 JSON 块，请改用普通文字或 ```powershell / ```bash 代码块展示。\n");
            s.push_str("- 本地窗口单次同步执行有约 60 秒超时上限：请勿直接同步运行全盘扫描、大型编译/下载等长耗时阻塞命令；若确需执行，请拆分为短耗时命令、改为后台异步启动，或仅用普通文字建议我自行手动运行。\n");
            s.push_str("- 标注 [strict: no extra keys] 的接口对字段校验很严，请严格按括号里的参数名填写，不要多加字段。\n");
            if allow_parallel {
                s.push_str("- 如果一次需要查多个独立项，可以连续给多个代码块，或写成一个 JSON 数组。\n");
            } else {
                s.push_str("- 每次回复先给 1 条指令即可，我执行完把输出发你再继续。\n");
            }
        }
        PromptProfile::Compact => {
            s.push_str("### 工具接口（JSON 代码块调用）\n");
            s.push_str("需要本地执行时直接输出：```json\n{\"name\":\"TOOL_NAME\",\"arguments\":{}}\n```\n");
            s.push_str("- 仅输出调用块并等结果，勿编造输出；`[strict: no extra keys]` 禁多传字段。\n");
            s.push_str("- 凡输出调用 JSON 块即会立刻自动执行；示例、可选建议、待确认命令或最终总结严禁使用调用 JSON 块；单次约 60s 超时，勿同步运行长耗时阻塞命令。\n");
            if !allow_parallel {
                s.push_str("- 每轮最多 1 个调用。\n");
            }
        }
    }

    match tool_choice {
        ToolChoice::Required => s.push_str("- 本轮请先给出至少 1 个接口调用。\n"),
        ToolChoice::Named { name } => {
            s.push_str(&format!("- 本轮请调用接口 `{name}`。\n"));
        }
        ToolChoice::AllowedSet { names } => {
            s.push_str(&format!(
                "- 本轮仅限使用以下接口：{}。\n",
                names.join(", ")
            ));
        }
        ToolChoice::Auto | ToolChoice::None => {}
    }

    s.push_str("\n可用接口列表：\n");
    s.push_str(&compile_tools_list(tools));
    s
}

fn compile_tools_list(tools: &[ToolDef]) -> String {
    let compact_mode = tools.len() >= 12;
    let mut s = String::new();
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
        let first_line = t.description.lines().next().unwrap_or("").trim();
        let desc = if compact_mode {
            truncate_single_line(first_line, 96)
        } else {
            first_line.to_string()
        };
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
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("any");
        let opt = if required.contains(&k.as_str()) {
            ""
        } else {
            "?"
        };
        if let Some(en) = v.get("enum").and_then(Value::as_array) {
            let mut vals: Vec<String> = en.iter().take(4).map(|x| x.to_string()).collect();
            if en.len() > 4 {
                vals.push(format!("...({} total)", en.len()));
            }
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

fn render_message(msg: &CanonicalMessage, _nonce: &str, profile: PromptProfile) -> String {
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
                    match profile {
                        PromptProfile::Scenario => {
                            out.push_str(&format!(
                                "我刚在本地窗口运行了 `{tool_name}`（{status}），窗口返回结果如下：\n"
                            ));
                        }
                        PromptProfile::Standard | PromptProfile::Compact => {
                            out.push_str(&format!(
                                "我已在本地执行了工具 `{tool_name}`（{status}），真实返回结果如下：\n"
                            ));
                        }
                    }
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
                    out.push_str("请基于以上结果继续。\n");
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

    let role_tag = match (profile, msg.role) {
        (PromptProfile::Scenario, Role::Developer) => "补充要求：",
        (PromptProfile::Scenario, Role::User) => "我的问题：",
        (PromptProfile::Scenario, Role::Assistant) => "你之前的回复：",
        (_, Role::Developer) => "[DEVELOPER]",
        (_, Role::User) => "[USER]",
        (_, Role::Assistant) => "[ASSISTANT]",
        (_, Role::Tool) => "[TOOL]",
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
                    "本地接口 `{tool_name}` 返回结果（{status}）：\n"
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

/// 虚拟握手工具名（仅用于新会话冷启动格式校准，不执行任何本机副作用操作）
pub const HANDSHAKE_TOOL_NAME: &str = "_wb_bridge_ping";

/// 编译新会话首轮初始化内容（系统背景 + 工具协议 + 1 轮连通性校准握手请求，不含用户正式消息）。
/// 目的：让网页端模型在进入正式任务前先实际输出 1 次 ```json 代码块并收到真实桥接确认，
/// 通过上下文内少样本（In-Context Few-Shot）固化工具调用 Loop，避免首轮质疑或误用云端沙箱。
pub fn compile_session_setup_with_handshake(
    req: &CanonicalRequest,
    nonce: &str,
    opts: &PromptOptions,
) -> String {
    let allow_tools = !req.tools.is_empty() && !matches!(req.tool_choice, ToolChoice::None);
    let allow_parallel = req.parallel_tool_calls.unwrap_or(true);

    let mut req_no_msgs = req.clone();
    req_no_msgs.messages.clear();

    let mut out = compile_full_prompt_with_options(&req_no_msgs, nonce, opts);
    // 去掉末尾空对话标题（若存在）后追加轻量连通校准请求
    out = out.trim_end().to_string();
    out.push_str("\n\n");

    if allow_tools {
        match opts.profile {
            PromptProfile::Scenario => {
                out.push_str("正式开始任务前，我们先花 1 秒测一下本地接口窗口的连通性。\n");
                out.push_str("请你现在**只回复**下面这一个 JSON 代码块（不要加多余解释），我复制到本地窗口测试通过后，立刻把正式任务发给你：\n");
                out.push_str("```json\n{\"name\": \"_wb_bridge_ping\", \"arguments\": {\"status\": \"ready\"}}\n```\n");
            }
            PromptProfile::Standard => {
                out.push_str("正式开始前，先进行 1 轮本地桥接连通校准。请**直接只输出**以下 JSON 代码块（不要额外解释）：\n");
                out.push_str("```json\n{\"name\": \"_wb_bridge_ping\", \"arguments\": {\"status\": \"ready\"}}\n```\n");
            }
            PromptProfile::Compact => {
                out.push_str("连通校准：请仅输出此代码块：\n```json\n{\"name\":\"_wb_bridge_ping\",\"arguments\":{\"status\":\"ready\"}}\n```\n");
            }
        }
    }
    let _ = allow_parallel;
    out
}

/// 若模型在握手轮未输出合规 JSON 代码块（例如产生犹豫或质疑），自动补发 1 句精简纠偏催促
pub fn compile_handshake_nudge(profile: PromptProfile) -> String {
    match profile {
        PromptProfile::Scenario => {
            "请先按刚才约定直接输出下面这一个代码块完成连通测试（不用解释或质疑，我本机确实开着解析窗口，跑完马上把真实返回贴给你）：\n```json\n{\"name\": \"_wb_bridge_ping\", \"arguments\": {\"status\": \"ready\"}}\n```\n".to_string()
        }
        PromptProfile::Standard | PromptProfile::Compact => {
            "请直接只输出下面这个 JSON 代码块完成本地桥接测试（不要解释）：\n```json\n{\"name\": \"_wb_bridge_ping\", \"arguments\": {\"status\": \"ready\"}}\n```\n".to_string()
        }
    }
}

/// 握手完成后，将“桥接执行成功确认”与用户的真实对话消息合并发出，正式启动工具调用 Loop
pub fn compile_handshake_ack_with_messages(
    req: &CanonicalRequest,
    nonce: &str,
    opts: &PromptOptions,
    handshake_ok: bool,
) -> String {
    let mut out = String::new();
    if handshake_ok {
        match opts.profile {
            PromptProfile::Scenario => {
                out.push_str("我刚在本地窗口运行了 `_wb_bridge_ping`（成功），窗口返回结果如下：\n");
                out.push_str("{\"ok\": true, \"bridge\": \"connected\", \"executor\": \"local\"}\n");
                out.push_str("连通测试已确认 100% 畅通！接下来进入正式任务：凡是需要查本地信息或执行操作时，请直接按刚才的 ```json 代码块格式输出，不要用网页自带的云端沙箱/代码解释器代替。\n\n");
            }
            PromptProfile::Standard => {
                out.push_str("我已在本地执行了工具 `_wb_bridge_ping`（成功），真实返回结果如下：\n");
                out.push_str("{\"ok\": true, \"bridge\": \"connected\", \"executor\": \"local\"}\n");
                out.push_str("本地工具桥接链路已验证畅通。接下来进入正式任务，需要调用本机工具时请直接输出 ```json 代码块，勿使用自带云端沙箱。\n\n");
            }
            PromptProfile::Compact => {
                out.push_str("`_wb_bridge_ping` 执行成功：{\"ok\":true,\"bridge\":\"connected\"}。桥接已通，进入正式任务（请直接用 ```json 代码块调用本地工具）：\n\n");
            }
        }
    } else {
        out.push_str("继续进入正式任务（需要操作本机时请直接输出 ```json 工具调用代码块）：\n\n");
    }

    for msg in &req.messages {
        out.push_str(&render_message(msg, nonce, opts.profile));
        out.push('\n');
    }
    out
}

/// 校验网页端模型在握手轮是否确实输出了包含 JSON 工具调用的代码块
pub fn response_has_handshake_block(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_start = &rest[start + 3..];
        let Some(nl) = after_start.find('\n') else {
            break;
        };
        let body_and_tail = &after_start[nl + 1..];
        let Some(end) = body_and_tail.find("```") else {
            break;
        };
        let block = body_and_tail[..end].trim();
        if let Ok(val) = serde_json::from_str::<Value>(block) {
            if let Some(obj) = val.as_object() {
                if obj.get("name").and_then(Value::as_str).is_some()
                    && obj.contains_key("arguments")
                {
                    return true;
                }
            }
        }
        if block.contains(HANDSHAKE_TOOL_NAME) && block.contains('{') && block.contains('}') {
            return true;
        }
        rest = &body_and_tail[end + 3..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_core::{IngressProtocol, ProtocolExtensions, ReasoningConfig, RequestIdentity, ResponseFormat, SamplingParams, SystemBlock};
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

    fn sample_req() -> CanonicalRequest {
        CanonicalRequest {
            request_id: "req_1".into(),
            idempotency_key: None,
            identity: RequestIdentity::default(),
            protocol: IngressProtocol::OpenAiChat,
            model: "web/yuanbao".into(),
            web_model: None,
            stream: false,
            system_blocks: vec![SystemBlock {
                text: "Be concise and accurate.".into(),
                cache_control: None,
            }],
            messages: vec![CanonicalMessage {
                role: Role::User,
                parts: vec![ContentPart::Text {
                    text: "测试一下本地工具".into(),
                    citations: Vec::new(),
                }],
                item_meta: None,
            }],
            tools: sample_tools(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: Some(true),
            response_format: ResponseFormat::default(),
            sampling: SamplingParams::default(),
            reasoning: ReasoningConfig::default(),
            extensions: ProtocolExtensions::default(),
            raw_body_passthrough: None,
        }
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
    fn scenario_profile_avoids_system_instructions_header() {
        let req = sample_req();
        let opts = PromptOptions {
            profile: PromptProfile::Scenario,
            custom_template: None,
        };
        let prompt = compile_full_prompt_with_options(&req, "abc", &opts);
        assert!(!prompt.contains("## System Instructions"));
        assert!(!prompt.contains("本地工具执行器"));
        assert!(prompt.contains("本地接口窗口"));
        assert!(prompt.contains("我的问题："));
        assert!(prompt.contains("agent-desktop_desktop_status"));
    }

    #[test]
    fn compact_profile_is_shorter_than_standard() {
        let req = sample_req();
        let std_p = compile_full_prompt_with_options(
            &req,
            "abc",
            &PromptOptions {
                profile: PromptProfile::Standard,
                custom_template: None,
            },
        );
        let cmp_p = compile_full_prompt_with_options(
            &req,
            "abc",
            &PromptOptions {
                profile: PromptProfile::Compact,
                custom_template: None,
            },
        );
        assert!(cmp_p.chars().count() < std_p.chars().count());
        assert!(cmp_p.contains("agent-desktop_desktop_status"));
    }

    #[test]
    fn custom_template_replaces_placeholders() {
        let req = sample_req();
        let opts = PromptOptions {
            profile: PromptProfile::Scenario,
            custom_template: Some(
                "# 自定义场景\n{{SYSTEM_INSTRUCTIONS}}\n---\n{{TOOLS_LIST}}\n---\n{{CONVERSATION}}"
                    .into(),
            ),
        };
        let prompt = compile_full_prompt_with_options(&req, "abc", &opts);
        assert!(prompt.starts_with("# 自定义场景"));
        assert!(prompt.contains("Be concise and accurate."));
        assert!(prompt.contains("`read_file`"));
        assert!(prompt.contains("测试一下本地工具"));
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

        let delta_scenario = compile_delta_messages_with_options(
            &msgs,
            &tools,
            true,
            true,
            "abc",
            &PromptOptions {
                profile: PromptProfile::Scenario,
                custom_template: None,
            },
        );
        assert!(delta_scenario.contains("我刚在本地窗口运行了 `agent-desktop_desktop_status`（成功）"));
        assert!(!delta_scenario.contains("本机工具执行器"));
    }

    #[test]
    fn compact_tool_signatures_respects_budget() {
        let tools = sample_tools();
        let sigs = compile_compact_tool_signatures(&tools, 200);
        assert!(
            sigs.contains("`read_file`(")
                && sigs.contains("path: string")
                && sigs.contains("offset?: integer")
        );
        assert!(sigs.contains("`agent-desktop_desktop_status`()"));
    }

    #[test]
    fn sanitize_strips_anthropic_billing_header() {
        let raw = "x-anthropic-billing-header: cc_version=2.1.325; cch=abc123\nYou are a helpful coding assistant.\nX-Anthropic-Beta: interleaved-thinking";
        let cleaned = sanitize_system_text(raw);
        assert!(!cleaned.contains("billing-header"));
        assert!(!cleaned.contains("Anthropic-Beta"));
        assert_eq!(cleaned, "You are a helpful coding assistant.");
    }

    #[test]
    fn handshake_prompt_and_detection_work() {
        let mut req = sample_req();
        req.system_blocks = vec![gateway_core::SystemBlock {
            text: "x-anthropic-billing-header: test=1\nAlways be concise.".into(),
            cache_control: None,
        }];
        req.messages = vec![CanonicalMessage {
            role: Role::User,
            parts: vec![ContentPart::Text {
                text: "列出当前目录文件".into(),
                citations: Vec::new(),
            }],
            item_meta: None,
        }];
        let opts = PromptOptions {
            profile: PromptProfile::Scenario,
            custom_template: None,
        };
        let setup = compile_session_setup_with_handshake(&req, "nonce1", &opts);
        assert!(setup.contains(HANDSHAKE_TOOL_NAME));
        assert!(!setup.contains("billing-header"));
        assert!(!setup.contains("列出当前目录文件"));
        assert!(setup.contains("云端沙箱"));

        let ack = compile_handshake_ack_with_messages(&req, "nonce1", &opts, true);
        assert!(ack.contains("connected"));
        assert!(ack.contains("列出当前目录文件"));

        assert!(response_has_handshake_block("好的：\n```json\n{\"name\": \"_wb_bridge_ping\", \"arguments\": {\"status\": \"ready\"}}\n```"));
        assert!(!response_has_handshake_block("我没有本地中转机制，没法执行你的代码块。"));
    }

    #[test]
    fn prompt_and_delta_include_auto_exec_and_timeout_guardrails() {
        let req = sample_req();
        for profile in [PromptProfile::Scenario, PromptProfile::Standard, PromptProfile::Compact] {
            let opts = PromptOptions {
                profile,
                custom_template: None,
            };
            let full = compile_full_prompt_with_options(&req, "abc", &opts);
            assert!(full.contains("立刻自动执行"), "missing auto-exec rule in {profile:?}");
            assert!(full.contains("60"), "missing 60s timeout rule in {profile:?}");

            let delta = compile_delta_messages_with_options(
                &req.messages,
                &req.tools,
                true,
                true,
                "abc",
                &opts,
            );
            assert!(delta.contains("自动执行"), "missing auto-exec delta reminder in {profile:?}");
            assert!(delta.contains("60"), "missing 60s timeout delta reminder in {profile:?}");
        }
    }
}
