# WebBridge Gateway 技术架构与实现设计文档

**文档版本**：v1.2.1（冻结版 · Phase 0/1 施工基线）

**更新日期**：2026-12-07

**目标语言**：Rust（Core Daemon）+ JavaScript/TypeScript（热插拔网页 Provider 插件）

**开发策略**：串行单协议推进（Phase 0 验证 → Phase 1 OpenCode MVP → Phase 2 会话与可靠性 → Phase 3 Provider 扩展 → Phase 4 Codex → Phase 5 Claude Code → Phase 6 可选增强）

## 0. v1.2 → v1.2.1 冻结前终审修订摘要

本版本针对终审指出的 4 项问题与 3 项细节做最终收口后**冻结为施工基线**，不再继续扩写架构章节，直接转入 Phase 0 实测与 Rust 工程搭建：

* **P0 · Claude Code 身份模型修正**：在 `RequestIdentity` 中拆出独立的 `agent_id` 与 `parent_agent_id`，不再与 `session_id` 二选一；Tab 路由键统一为 `(user_scope, session_id, agent_id.unwrap_or("main"))`；Phase 5 预留 `x-claude-code-request-class`（需 `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1`）。

* **P1 · Codex 身份映射补全**：明确 `session_id = thread-id`、`parent_session_id = x-codex-parent-thread-id`、`cache_affinity_key = session-id / prompt_cache_key`。

* **P1 · CDP 主 Frame 隔离世界真正落地**：放弃仅靠 `executionContextName` 限定的做法，改为 `Page.getFrameTree` 取 `root_frame_id` → 仅对主 Frame 调用 `Page.createIsolatedWorld` 取唯一 `executionContextId` → `Runtime.addBinding({ name, executionContextId })` 精准绑定，并在主 Frame 导航/刷新后重建；明确声明 DOM 跨世界桥接非绝对可信通道，Mock 靶场覆盖同源/跨域/动态 iframe。

* **P1 · 断连策略边界声明**：明确 `grace_window` / `immediate_abort` 仅为断连处理策略，不等同于客户端精确主动取消；无原生取消信号的客户端明确标注“仅支持断连策略 + 管理端点急停”。

* **细节收口**：Nonce 升至 **128-bit**（32 位 hex，仅作防碰撞分隔符）；严格定义唯一匹配候选集 `C` 为“最大公共前缀长度的 `idle` Tab 集合”；删除未设计的“加密落盘”承诺，并要求元数据表中的 `web_url` / `filename` / `error_detail` 脱敏存储；Phase 1 验收明确要求端到端真实网页 `Read/Edit/Bash` 工具循环闭环。

## 1. 项目定位、设计目标与边界声明

### 1.1 核心定位

WebBridge Gateway 是一个运行在本地的高性能 **LLM 协议适配与会话调度网关**。它不重复实现 Coding Agent Harness，而是将**浏览器托管的 AI 网页会话**与**标准官方 API / 本地推理引擎**统一抽象为后端传输层，分阶段对外暴露三大协议：

* **OpenAI Chat Completions API**（`POST /v1/chat/completions`、`GET /v1/models`）—— Phase 1 对接 **OpenCode**。

* **OpenAI Responses API**（`POST /v1/responses`、`POST /v1/responses/:id/cancel`）—— Phase 4 对接 **Codex CLI / Codex App**。

* **Anthropic Messages API**（`POST /v1/messages`、`POST /v1/messages/count_tokens`）—— Phase 5 对接 **Claude Code**。

### 1.2 设计目标与性能预算（Target Budgets）

以下指标为**工程设计预算（非已实测结果）**，测量口径排除外部浏览器进程内存与 OS/SQLite 页缓存，待 Phase 1/2 完成后以 `criterion` 与真机压测校准：

| 维度 | 目标定义 | 设计预算 / 测量口径 | 
| ----- | ----- | ----- | 
| **网关进程开销** | Rust 异步核心，无 GC 停顿，不内嵌 Electron | RSS 目标 `< 64 MB`（10 空闲 / 2 活跃 Tab，单飞缓冲上限 `4 MB/turn`） | 
| **帧转发延迟** | 收到 CDP 增量事件至写入本地 HTTP SSE socket 的处理耗时 | P99 目标 `< 2 ms`（不含浏览器渲染与上游网络耗时） | 
| **会话隔离** | 多窗口、多 Subagent 并发零串台 | 原生 `(session_id, agent_id)` 隔离；无头并发出现 ≥2 候选一律新开 Tab | 
| **流断连恢复** | 宽限窗口内支持瞬时断连重放 | `reconnect_grace_secs`（默认 `15 s`）内重连可无损重放已缓冲事件 | 
| **插件热更新** | 网页逻辑外置并按能力分级 | Tier 1/2 插件变更无需重编译 Rust，通过 Mock 靶场回归 | 

### 1.3 非目标与合规边界

* **非目标**：本网关不在代理层私自执行本地文件读写或 Shell 命令。若需真 Code-Act 批量编排，必须以独立 MCP Server 注册给上层客户端并由客户端显式配置审批策略。

* **合规边界**：自动化驱动第三方网页版并将其包装为 API 通常受对应平台用户协议限制，存在账号限流或封禁风险。本架构**不包含**任何绕过反自动化检测、伪造浏览器指纹、自动破解验证码或多账号轮换规避额度的能力。稳定性完全建立在**客户端克制限流、尊重服务端退避信号、熔断、人工接管与显式授权的混合路由**之上。

## 2. 总体系统架构与安全威胁模型

### 2.1 两刀核心解耦

1. **Ingress 协议与核心调度解耦（无损包络）**：三套外部协议在入口层转为**带扩展字段与原始载荷保留的 `CanonicalRequest`**。核心路由只读公共身份与调度头；直连官方 API 时无损透传；发往 Web Provider 时按能力矩阵显式降级或拒绝。

2. **会话编排与底层传输解耦**：所有下游实现统一 `ModelTransport` Trait。Web CDP、官方 API、本地 Ollama/vLLM 为并列后端。

```
flowchart TD
    subgraph Clients["客户端层 (Agent Harnesses)"]
        OC["OpenCode (Phase 1)"]
        CX["Codex CLI / Codex App (Phase 4)"]
        CC["Claude Code (Phase 5)"]
    end

    subgraph Ingress["协议入口层 (gateway-ingress)"]
        EP1["Chat Completions API"]
        EP2["Responses API"]
        EP3["Anthropic Messages + count_tokens"]
        ENV["无损包络 IR 转换器 (Core + Canonical + Extensions)"]
    end

    subgraph Control["身份、路由与稳态层"]
        AUX["辅助请求分类器 (标题/预检)"]
        MR["混合模型路由器 (默认禁止隐式跨商回退)"]
        ID["分离身份解析层 (Session / Agent / Parent / Affinity / User)"]
        SR["前缀 Diff 与单飞重放器 (最大公共前缀唯一匹配 + SingleFlight)"]
        ATT["超长输出分流与脱敏器 (Secret Scan + Temp File)"]
        SCH["稳态调度器 (信号量 / 令牌桶 / 熔断 / 人工接管)"]
    end

    subgraph Codec["工具协议编解码与校验层"]
        PC["Schema 编译器 (保留原始 JSON Schema)"]
        SP["流式增量解析器 + jsonschema 严格校验"]
    end

    subgraph Transport["传输实现层 (ModelTransport)"]
        CDP["CDP 驱动与 Tab 池 (主Frame隔离世界Binding)"]
        UP["官方 API / 本地推理直连 (gateway-upstream)"]
    end

    subgraph Plugins["分级网页插件层 (providers/)"]
        P1["Tier 1 专用 / Tier 2 通用 SSE / Tier 3 DOM 兜底"]
        BR["本机 Chrome / Edge (独立 user-data-dir)"]
    end

    STORE[("SQLite WAL (脱敏元数据审计; 完整内容默认仅存内存)")]

    OC --> EP1
    CX --> EP2
    CC --> EP3
    EP1 --> ENV
    EP2 --> ENV
    EP3 --> ENV
    ENV --> AUX
    AUX -->|"主对话请求"| MR
    AUX -->|"辅助小请求"| UP
    MR -->|"官方 API / Ollama"| UP
    MR -->|"网页 Provider"| ID
    ID --> SR
    SR <--> STORE
    SR --> ATT
    SR --> PC
    ATT --> SCH
    PC --> SCH
    SCH --> CDP
    CDP <--> P1
    P1 <--> BR
    CDP --> SP
    SP --> SR
    SR --> ENV

```

### 2.2 本地安全边界与威胁模型

| 攻击面 / 风险 | 客观威胁说明 | 缓解措施 | 
| ----- | ----- | ----- | 
| **HTTP API 端口暴露** | 绑定 `0.0.0.0` 或允许通配 CORS 会导致局域网或恶意网页调用网关 | 仅监听 `127.0.0.1:18789`；强制 Bearer Token 鉴权；拒绝浏览器跨域 `Origin` | 
| **CDP 调试端口无原生认证** | 随机 `127.0.0.1` 端口不等于身份认证，同系统用户下的其他本地进程仍可连接 | 禁止 `--remote-allow-origins=*`；仅使用无个人密码/银行 Cookie 的独立 `--user-data-dir`；不在存在不可信本地代码的环境运行 | 
| **页面脚本干扰 Binding** | DOM 跨世界事件桥接并非绝对可信安全通道，页面脚本可能观察或干扰事件 | Binding 通过 `executionContextId` 仅绑定到主 Frame 专属隔离世界，子 Frame 无权获取；`tab_secret` 仅作辅助校验，强防伪依赖 CDP `Network` 域旁路及 `request_id` / 连续 `seq == last_seq + 1` 校验 | 
| **自动跨服务商 API 回退** | 隐式回退会导致意外计费并将源码外发给另一服务商 | 全局默认关闭（`allow_cross_vendor_fallback = false`），仅显式配置并设日预算后生效 | 
| **远端附件数据留存** | 删除本地临时文件不等于删除远端已上传附件 | 上传前扫描敏感密钥（可脱敏或拦截）；支持 `never_upload_globs`；上传后立即删除本地文件并提示远端留存风险 | 
| **进程权限过大** | 管理员权限常驻会放大爆炸半径 | 严禁管理员/root 常驻运行，启动检测到提权即告警 | 

## 3. Rust Workspace 模块划分与无损包络 IR

### 3.1 目录结构与核心依赖

```
webbridge-gateway/
  Cargo.toml                  # Workspace (resolver = "2")
  gateway.example.toml        # 默认配置模板
  crates/
    gateway-core/             # 三层无损 IR、能力矩阵、错误分类、ModelTransport Trait
    gateway-ingress/          # axum 路由与三协议 Codec (Chat / Responses / Messages)
    gateway-prompt/           # Schema 压缩视图编译器（同时保留原始 Schema 供校验）
    gateway-parser/           # 流式增量解析状态机 + jsonschema 严格参数校验
    gateway-session/          # 身份解析、滚动哈希链、单飞重放、附件分流、换页状态机、SQLite
    gateway-scheduler/        # 信号量、令牌桶、退避、三态熔断、人工接管总线、TokenEstimator
    gateway-cdp/              # tokio-tungstenite CDP 客户端、主Frame隔离世界、Tab 池、输入/附件器
    gateway-upstream/         # 官方 OpenAI / Anthropic / Ollama / vLLM 无损透传
    gateway-cli/              # 二进制入口、配置/插件热重载、桌面通知、/admin 端点
    mcp-code-act/             # (可选) 独立 MCP Server，基于 rquickjs 的只读批量编排
  providers/
    _shared/                  # 通用 L2 SSE 嗅探与 L3 DOM 观察公共片段
    deepseek/                 # Tier 1 专用插件 (manifest.json / hook.js / input.js / health.js)
    _template/                # 新建 Provider 脚手架模板
  tests/
    fixtures/                 # OpenCode / Codex / Claude Code Golden Files
    mock_web_server/          # 本地模拟 AI 网页靶场 (含同源/跨域/动态 iframe)

```

核心依赖：`tokio`、`tokio-util`、`axum`、`tower-http`、`tokio-tungstenite`、`serde`、`serde_json`、`jsonschema`、`sqlx`（`sqlite`）、`sha2`、`hex`、`rand`、`reqwest`（`rustls-tls`）、`notify`、`tracing`、`regex`、`rquickjs`（仅 `mcp-code-act`）。

### 3.2 三层无损包络 IR（修正 P0/P1 身份模型）

```
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IngressProtocol {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalRequest {
    // 1) 核心路由与分离身份字段
    pub request_id: String,
    pub idempotency_key: Option<String>,
    pub identity: RequestIdentity,
    pub protocol: IngressProtocol,
    pub model: String,
    pub stream: bool,

    // 2) 完整规范载荷
    pub system_blocks: Vec<SystemBlock>,
    pub messages: Vec<CanonicalMessage>,
    pub tools: Vec<ToolDef>,             // 完整保留原始 input_schema 供校验
    pub tool_choice: ToolChoice,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: ResponseFormat,
    pub sampling: SamplingParams,
    pub reasoning: ReasoningConfig,

    // 3) 协议专有扩展与无损透传体
    pub extensions: ProtocolExtensions,
    pub raw_body_passthrough: Option<Value>,
}

/// 严格分离会话、代理、父子血缘、缓存亲和与用户作用域，禁止混用
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RequestIdentity {
    /// 独立会话/线程 ID：
    /// OpenCode: x-opencode-session-id
    /// Codex: thread-id
    /// Claude Code: x-claude-code-session-id
    /// 自定义显式头: x-webbridge-session
    pub session_id: Option<String>,
    /// 同会话内的子代理标识（主代理为 None，路由时归一为 "main"）：
    /// Claude Code: x-claude-code-agent-id
    pub agent_id: Option<String>,
    /// 父代理标识：
    /// Claude Code: x-claude-code-parent-agent-id
    pub parent_agent_id: Option<String>,
    /// 直接父会话/父线程 ID（用于血缘追踪，不替代 session_id）：
    /// OpenCode: x-opencode-parent-session-id
    /// Codex: x-codex-parent-thread-id
    pub parent_session_id: Option<String>,
    /// 缓存亲和键（仅作提示，绝不当作独立会话 ID）：
    /// OpenCode: X-Session-Id / x-session-affinity
    /// Codex: session-id / prompt_cache_key
    pub cache_affinity_key: Option<String>,
    /// 请求类别提示（Phase 5 支持 Claude Code x-claude-code-request-class）：
    /// main | subagent | workflow | compaction | auxiliary
    pub request_class: Option<String>,
    /// 用户/租户/工作区作用域（绝不当作独立会话 ID）：
    /// Bearer Token Scope + X-WebBridge-Workspace + OpenAI user / Anthropic metadata.user_id
    pub user_scope: String,
    /// OpenAI Responses API 上一轮响应 ID
    pub previous_response_id: Option<String>,
    /// 客户端来源标记（来自 User-Agent 或 X-WebBridge-Client）
    pub client_kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub raw_text_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub role: Role,
    pub parts: Vec<ContentPart>,
    pub item_meta: Option<ItemMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemMetadata {
    pub item_id: Option<String>,
    pub status: Option<String>,
    pub raw_item: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ContentPart {
    Text { text: String, citations: Vec<Value> },
    Refusal(String),
    Thinking { text: String, signature: Option<String> },
    RedactedThinking { data: String },
    ReasoningItem {
        id: Option<String>,
        summary: Vec<String>,
        encrypted_content: Option<String>,
    },
    CompactionBlock { raw: Value },
    ImageBase64 { mime: String, data_b64: String, detail: Option<String> },
    ImageUrl { url: String, detail: Option<String> },
    Document { mime: String, filename: Option<String>, source: DocumentSource },
    ToolCall {
        id: String,
        name: String,
        arguments_raw: String,
        raw_text_mode: bool,
    },
    ToolResult {
        call_id: String,
        name: Option<String>,
        content_blocks: Vec<ToolResultBlock>,
        is_error: bool,
    },
    Opaque { protocol: IngressProtocol, raw: Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DocumentSource {
    Base64(String),
    Url(String),
    FileId(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ToolResultBlock {
    Text(String),
    ImageBase64 { mime: String, data_b64: String },
    Opaque(Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    pub cache_control: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Named(String),
    AllowedSet(Vec<String>),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema { name: String, schema: Value, strict: Option<bool> },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SamplingParams {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub stop_sequences: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReasoningConfig {
    pub enabled: Option<bool>,
    pub effort: Option<String>,
    pub budget_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProtocolExtensions {
    pub anthropic_version: Option<String>,
    pub anthropic_betas: Vec<String>,
    pub openai_store: Option<bool>,
    pub openai_include: Vec<String>,
    pub openai_background: Option<bool>,
    pub extra: BTreeMap<String, Value>,
}

```

### 3.3 协议能力支持矩阵

| 协议能力 | 官方 API 直连 | Web Provider（Tier 1） | 降级行为（`strict_capabilities = true` 时直接返回 `400`） | 
| ----- | ----- | ----- | ----- | 
| `Role::Developer` | Native | Emulated | 合并至系统指令段并标注 `[DEVELOPER]` | 
| `ToolChoice` | Native | Emulated | `None` 禁用标签解析；`Required`/`Named` 注入强约束提示 | 
| `parallel_tool_calls` | Native | Emulated | `false` 时提示单轮仅发 1 块，解析器拒绝多余块 | 
| `ResponseFormat::JsonSchema` | Native | Emulated（尽力） | 提示约束 + 结束时 `jsonschema` 校验 | 
| `top_p` / `temperature` / `stop` | Native | DroppedWithWarn | 网页不可控；`stop` 在解析器侧本地截断 | 
| `ReasoningConfig.effort` | Native | Partial | 仅支持网页 UI 暴露思考开关的站点 | 
| `ImageBase64` / `Document(PDF)` | Native | Partial | 站点支持附件时上传；否则返回 `400` | 
| `ImageUrl` / `Document(Url)` | Native | Rejected（默认） | 防 SSRF 默认拒绝，可按白名单开启 | 
| `Thinking.signature` / `ReasoningItem` | Native（原样保留） | DroppedWithWarn | 网页无签名，绝不伪造 | 

## 4. 三阶段客户端协议适配方案

### 4.1 Phase 1：OpenCode 2.x 适配（优先落地）

依据 [OpenCode 官方 Schema (`opencode.ai/config.json`)](https://opencode.ai/config.json) 与 [OpenCode Providers 文档](https://www.google.com/search?q=https%3A%2F%2Fopencode.ai%2Fdocs%2Fproviders.md)，使用 V2 标准配置字段：

```
// %USERPROFILE%\.config\opencode\opencode.jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "model": "webbridge/deepseek-web",
  "providers": {
    "webbridge": {
      "name": "WebBridge Local",
      "env": ["WEBBRIDGE_TOKEN"],
      "package": "@opencode/ai/providers/openai-compatible",
      "headers": {
        "X-WebBridge-Client": "opencode"
      },
      "settings": {
        "baseURL": "http://127.0.0.1:18789/v1",
        "headerTimeout": 600000,
        "chunkTimeout": 300000
      },
      "models": {
        "deepseek-web": {
          "name": "DeepSeek Web (via WebBridge)",
          "modelID": "web/deepseek",
          "capabilities": {
            "tools": true,
            "temperature": false,
            "input": ["text"],
            "output": ["text"],
            "reasoning": {
              "supported": true,
              "toggle": true
            }
          },
          "limit": {
            "context": 128000,
            "output": 8192
          }
        }
      }
    }
  }
}

```

* **原生身份映射**：`session_id = x-opencode-session-id`、`parent_session_id = x-opencode-parent-session-id`、`cache_affinity_key = X-Session-Id / x-session-affinity`（绝不替代 `session_id`）。Phase 0 直接抓包核实当前安装版本。

* **SSE 帧编码**：首包立即发 `role: "assistant"` 空 delta，每 `10 s` 发 `: keep-alive\n\n`；思考内容写入 `delta.reasoning_content`；并发 `tool_calls` 的 `index` 从 `0` 严格递增；存在工具调用时 `finish_reason = "tool_calls"`；支持 `stream_options.include_usage = true`。

### 4.2 Phase 4：Codex CLI / Codex App 适配

2026 版 Codex 仅支持 **`wire_api = "responses"`**（参考 [Codex Custom Provider Guide](https://www.morphllm.com/codex-provider-configuration)）：

```
# %USERPROFILE%\.codex\config.toml
model = "web/deepseek"
model_provider = "webbridge"

[model_providers.webbridge]
name = "WebBridge Local"
base_url = "http://127.0.0.1:18789/v1"
wire_api = "responses"
env_key = "WEBBRIDGE_TOKEN"
stream_max_retries = 5
stream_idle_timeout_ms = 300000

```

* **原生身份映射**：`session_id = thread-id`、`parent_session_id = x-codex-parent-thread-id`、`cache_affinity_key = session-id / prompt_cache_key`。配合 `previous_response_id` 还原完整历史（含 `ReasoningItem`）。

* **取消语义**：`POST /v1/responses/:id/cancel` 仅针对 `background = true` 响应触发 `USER_CANCELLED`；普通同步流通过断连策略处理。

* **自由文本工具（如 `apply_patch`）**：设置 `raw_text_mode = true`，原文透传。

### 4.3 Phase 5：Claude Code 适配

```
$env:ANTHROPIC_BASE_URL = "http://127.0.0.1:18789"
$env:ANTHROPIC_AUTH_TOKEN = "local-dev-token"
# 可选：开启网关提示头以获取 x-claude-code-request-class (main/subagent/workflow/compaction/auxiliary)
$env:CLAUDE_CODE_GATEWAY_HINT_HEADERS = "1"
claude --model web/deepseek

```

* **原生身份映射**：`session_id = x-claude-code-session-id`、`agent_id = x-claude-code-agent-id`、`parent_agent_id = x-claude-code-parent-agent-id`、`request_class = x-claude-code-request-class`。实际 Tab 路由键为 `(user_scope, session_id, agent_id.unwrap_or("main"))`，同时保留整个主会话归属并严格隔离多个 Subagent。

* **`count_tokens` 与三态 `TokenAccuracy`**：`provider_estimated`（透传 Anthropic 官方估算）、`local_approximate`（Web 端按模型家族校准估算 + 15%–20% 保守余量）、`runtime_reported`（上游最终回传用量）。

* **历史 `thinking.signature`**：直连 Anthropic 官方 API 时严禁篡改。

## 5. 核心引擎一：会话身份、最大前缀唯一匹配与单飞重放

### 5.1 身份路由键与最大公共前缀唯一匹配

1. **有原生独立会话 ID 时**：直接以 **`route_key = hash(user_scope, session_id, agent_id.unwrap_or("main"))`** 唯一定位 `gateway_session_id`；`parent_session_id` / `parent_agent_id` 仅记血缘，`cache_affinity_key` 仅作缓存提示。

2. **仅有 `previous_response_id` 时**：反查内存/SQLite 快照得到唯一 `gateway_session_id`。

3. **无独立会话 ID 时（严禁 LRU 猜选）**：

   * 首轮消息（`messages.len() == 1`）：永远新建独立 `gateway_session_id` 与新 Tab（除非命中同连接重试的单飞键）。

   * 多轮消息（`messages.len() >= 2`）：在同 `user_scope` 的所有 `idle` Tab 中，计算每个 Tab 与当前请求的公共前缀长度 `prefix_len`，令 `k_max = max(prefix_len)`，定义候选集合 **`C = { tab ∈ idle_tabs | prefix_len(tab) == k_max 且 k_max >= 1 }`**（仅保留具有**最大公共前缀长度**的 Tab）：

     * **`|C| == 1` 且 `k_max == tab.len` 且 `n > k_max`**：唯一匹配，锁定租约并增量续写；

     * **`|C| == 0` 或 `|C| >= 2`**：**一律安全新建分支 Tab**（即便两个无 ID 会话连续多轮提问和回复完全一致，也绝不猜选复用）。

### 5.2 滚动 SHA-256 哈希链与单飞事件重放

确定性规范化消息后计算：

$$
H_0 = \text{SHA256}(\text{model} \parallel \text{norm}(\text{system}) \parallel \text{norm}(\text{tools\_sig}) \parallel \text{norm}(\text{tool\_choice}))
$$

$$
H_i = \text{SHA256}(H_{i-1} \parallel \text{role}_i \parallel \text{norm}(\text{parts}_i)), \quad i = 1, \dots, n
$$

每个 `ActiveTurn` 维护有界 `EventReplayBuffer`（默认上限 `4 MB`），按 `turn_key = (gateway_session_id, H_n)` 处理单飞与重连重放：

* **`InFlight` / `ReconnectPending`**：取消宽限定时器，按 `seq = 0..cur` 重放已缓冲事件并无缝追实时增量；

* **`Completed`（`idempotency_ttl = 60 s` 内）**：若原连接未正常收到终帧或携带相同 `Idempotency-Key`，直接重放结果不重复发网页；

* **`UserCancelled` / `Interrupted` / `Failed`**：不复用残缺结果，重新调度。

### 5.3 超长 Tool 输出转附件与主动换页失败恢复

* **附件分流**：单条 `ToolResult > 2500` 字符或本轮合计 `> 4500` 字符且站点支持附件时，经 `attach_redact_rules` 扫描敏感密钥并校验 `never_upload_globs` 后落盘 UTF-8 无 BOM 临时文件上传，输入框仅发索引与前 15 行预览；发送确认后立即删本地文件（明确提示远端平台可能留存）。

* **主动换页状态机**：按 `CompactSummarizing` → 失败降级 `FallbackSnapshotFile`（历史打包 `.md` 附件）→ 再失败降级 `DegradedTailWindow`（`system` + 最近 K 轮）→ `OpeningNewTab` → `SeedingNewTab` 推进；新开 Tab 失败则释放锁并保留旧 Tab 或返回 `ContextOverflow`。

### 5.4 数据持久化分级与脱敏元数据表

完整对话/快照持久化严格限定为三种模式（`storage.snapshot_mode`，**不包含未设计的加密落盘模式**）：

* **`memory_only`（默认）**：`response_snapshots` 仅存进程内存 LRU（按 TTL 淘汰，进程退出即清零），SQLite **只存脱敏后的元数据**；

* **`ephemeral_sqlite`**：允许快照写入 SQLite，强制 `expires_at_ms`（默认 24 小时）并定时清理；

* **`disabled`**：完全禁用快照缓存。

**元数据脱敏规则**：SQLite 中存储的 `web_url` 剥除 query/fragment 仅保留脱敏路径；`filename` 仅存 basename 或短哈希（不存本机绝对路径）；`error_detail` 经正则脱敏密钥后截断至 512 字符；`external_session_id` 可通过配置 `hash_session_ids_in_db = true` 存 SHA-256 摘要。

```
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE sessions (
    id                  TEXT PRIMARY KEY,
    user_scope          TEXT NOT NULL,
    external_session_id TEXT,                 -- 独立会话 ID（可配置存哈希）
    agent_id            TEXT NOT NULL DEFAULT 'main',
    parent_session_id   TEXT,
    parent_agent_id     TEXT,
    provider_id         TEXT NOT NULL,
    model_alias         TEXT NOT NULL,
    state               TEXT NOT NULL,        -- active | compacting | paused | archived
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL
);
CREATE INDEX idx_sessions_route ON sessions(user_scope, external_session_id, agent_id);

CREATE TABLE session_tabs (
    tab_id              TEXT PRIMARY KEY,
    session_id          TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    web_session_id      TEXT,
    web_url_sanitized   TEXT NOT NULL,        -- 已剥除 query/fragment
    nonce               TEXT NOT NULL,        -- 128-bit (32-hex) 分隔符
    turn_count          INTEGER NOT NULL DEFAULT 0,
    est_tokens          INTEGER NOT NULL DEFAULT 0,
    avg_cdp_eval_ms     INTEGER NOT NULL DEFAULT 0,
    lease_request_id    TEXT,
    status              TEXT NOT NULL,        -- idle | busy | dirty | archived | closed
    last_used_ms        INTEGER NOT NULL
);

CREATE TABLE message_hashes (
    tab_id              TEXT NOT NULL REFERENCES session_tabs(tab_id) ON DELETE CASCADE,
    seq                 INTEGER NOT NULL,
    rolling_hash        TEXT NOT NULL,
    role                TEXT NOT NULL,
    est_tokens          INTEGER NOT NULL,
    PRIMARY KEY (tab_id, seq)
);
CREATE INDEX idx_hashes_lookup ON message_hashes(rolling_hash);

-- 仅当 storage.snapshot_mode = "ephemeral_sqlite" 时写入
CREATE TABLE response_snapshots (
    response_id         TEXT PRIMARY KEY,
    session_id          TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    canonical_json      TEXT NOT NULL,
    expires_at_ms       INTEGER NOT NULL,
    created_at_ms       INTEGER NOT NULL
);

CREATE TABLE attachments (
    id                  TEXT PRIMARY KEY,
    request_id          TEXT NOT NULL,
    session_id          TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    call_id             TEXT,
    filename_sanitized  TEXT NOT NULL,        -- 仅 basename 或哈希，不含本地绝对路径
    byte_len            INTEGER NOT NULL,
    local_deleted       INTEGER NOT NULL DEFAULT 0,
    remote_retained     INTEGER NOT NULL DEFAULT 1,
    created_at_ms       INTEGER NOT NULL
);

CREATE TABLE turn_audit_logs (
    request_id          TEXT PRIMARY KEY,
    idempotency_key     TEXT,
    session_id          TEXT,
    tab_id              TEXT,
    protocol            TEXT NOT NULL,
    route_target        TEXT NOT NULL,
    diff_kind           TEXT,                 -- append | compact | fork | new | single_flight_replay
    token_accuracy      TEXT NOT NULL,        -- provider_estimated | local_approximate | runtime_reported
    input_tokens        INTEGER,
    output_tokens       INTEGER,
    attach_count        INTEGER NOT NULL DEFAULT 0,
    tool_call_count     INTEGER NOT NULL DEFAULT 0,
    degraded_features   TEXT,
    ttft_ms             INTEGER,
    total_ms            INTEGER,
    lifecycle_end_state TEXT NOT NULL,        -- completed | user_cancelled | disconnected_timeout | interrupted | error
    error_code          TEXT,
    error_summary       TEXT,                 -- 脱敏且截断至 512 字符
    created_at_ms       INTEGER NOT NULL
);

```

## 6. 核心引擎二：工具协议编译、流式解析与严格 Schema 校验

### 6.1 128-bit 防碰撞分隔符标签

每个 Tab 生成 **128-bit 随机 hex 标识**（32 位十六进制，如 `<wb_call_9f2a4c8e1b0d7a3f5c6e2d1a8b9c4e7f name="read_file">...</wb_call_...>`）。**明确声明**：该标识仅用于防止与普通源码或 Markdown 围栏意外碰撞，**不作为安全认证机制**。兼容 ```` ```wb_tool ```` 兜底，自由文本工具走原文透传。

### 6.2 提示词压缩与原始 Schema 严格校验

* **双视图分离**：`gateway-prompt` 为模型生成紧凑签名视图（含 `additionalProperties: false` 时明确提示 `strict: no extra keys`）并引导单轮并行输出多个无依赖只读调用；内存中**完整保留原始 `ToolDef.input_schema`** 并预编译为 `jsonschema::Validator`。

* **流式解析与强制校验**：四态状态机（`Prose` → `TagHeader` → `TagPayload` → `Closed`），`Prose` 尾部做动态前缀 `holdback` 防止半截标签泄露；闭合后仅做有限语法修复（去误包围栏、去尾逗号、转义字符串内裸换行，**严禁增删或改写参数键**）；随后强制执行 `jsonschema` 校验，违规直接判 `SchemaViolation`（绝不放行非法参数）。

### 6.3 可选扩展：`mcp-code-act`

独立运行的只读批量编排 MCP Server（`rquickjs`，`32 MB` / `10 s` / `32 KB`）。打开文件后对已打开句柄校验工作区归属防 TOCTOU，拒绝符号链接/Junction 与 UNC/设备路径。是否弹出审批完全取决于上层客户端权限配置（文档中给出将 `code_act` 设为 `ask` 的示例）。

## 7. 核心引擎三：分级网页插件、主 Frame 隔离世界与断连策略

### 7.1 Provider 能力分级

* **Tier 1（Verified Dedicated）**：专用 L1 协议 Hook，经真机与 Mock 靶场验证，支持完整工具循环；

* **Tier 2（Generic SSE）**：通用 SSE 嗅探 + 人工配置字段路径，需核验终态与错误帧；

* **Tier 3（DOM Fallback）**：`MutationObserver` 文本兜底，**默认禁止工具调用（`allow_tool_calling = false`）**；

* **Unsupported**：强加密二进制流、纯 Canvas/Wasm 渲染或未支持架构。

### 7.2 主 Frame 精准隔离世界 Binding 与连续序号校验（修正 P1）

由于 CDP `Page.addScriptToEvaluateOnNewDocument` 会在**每个 Frame** 创建时执行，且仅指定 `executionContextName` 无法阻止同名子 Frame 上下文获得 Binding，v1.2.1 强制采用以下实现步骤：

1. **锁定主 Frame**：Tab 连接后调用 `Page.getFrameTree` 获取 `root_frame_id`（`frameTree.frame.id`）。

2. **仅为主 Frame 创建隔离世界并按 `executionContextId` 精确绑定**：

   * 调用 `Page.createIsolatedWorld({ frameId: root_frame_id, worldName: "wb_main_bridge", grantUniveralAccess: false })`，拿到主 Frame 专属的 `executionContextId`；

   * 调用 `Runtime.addBinding({ name: "__wbEmit", executionContextId })`（**显式传 `executionContextId` 而非全局名**），确保所有同源/跨域/动态子 iframe 均无法获得有效 Binding；

   * 在该 `executionContextId` 中注入 `relay.js`，在主 Frame `MAIN` world 注入 `hook.js`（仅克隆 `response.clone().body.getReader()` 解码）。

3. **导航/刷新后重建**：监听 `Page.frameNavigated` 与 `Runtime.executionContextDestroyed`，凡检测到 `frame.id == root_frame_id` 发生文档导航，立即重新执行步骤 2 绑定新 `executionContextId`。

4. **可信度诚实声明与连续性校验**：

   * 承认 `MAIN` world → isolated world 的 DOM 事件桥接**并非绝对可信安全通道**（页面脚本可能观察或干扰）；`tab_secret` 仅作为辅助校验；

   * 强防伪与高可靠校验依靠 **CDP `Network` 域旁路关联**（核对目标 URL 与 `requestId`），以及 Rust 侧对 `executionContextId == active_main_ctx_id`、`turn_id` 和**严格连续序号 `seq == last_seq + 1`** 的检查（发现跳号即判 `StreamGapDetected`）。

   * `attach_workers` 默认 `false`，仅站点明确需要时通过 `Target.setAutoAttach` 挂载。

### 7.3 多级输入与附件上传

* **文本输入**：优先 CDP `Input.insertText` + `Input.dispatchKeyEvent(Enter)`；不支持的站点降级为带进程级全局串行锁的剪贴板借用 + 真实粘贴并立即恢复。

* **附件上传**：`Page.setInterceptFileChooserDialog({ enabled: true })` → 优先 `DOM.setFileInputFiles`，动态节点拦截 `Page.fileChooserOpened` → 等待上传成功状态或预览节点就绪后再发送。

### 7.4 流生命周期、断连策略与取消边界（修正 P1）

**能力边界明确声明**：`grace_window` 与 `immediate_abort` **只是两种断连处理策略，不等于精确的客户端主动取消**。对于未提供原生取消信号的客户端（包括当前 OpenCode、普通同步 Codex Responses、Claude Code），网关在 HTTP SSE 关闭时无法区分“用户点了停止”与“网络瞬断/客户端重连”：

* **Phase 1–2 能力标注**：这类客户端明确标注为**仅支持断连策略（默认 `grace_window = 15s`，可选 `immediate_abort`）+ 本地管理端点 `POST /admin/requests/:id/cancel` 人工急停**，不宣称支持精确客户端主动取消。

* **显式取消信号源**：目前仅对 Codex `background = true` 响应的 `POST /v1/responses/:id/cancel` 以及管理端点 `/admin/requests/:id/cancel` 立即触发 `USER_CANCELLED`（0 ms 点击网页停止）。

* **后续演进**：精确的客户端主动取消留作后续可选客户端插件或独立控制通道扩展。

## 8. 稳态调度与三协议错误规范

### 8.1 五层稳态机制

1. **层级并发与优先级队列**：全局 `Semaphore` + 单站点 `Semaphore`（默认 `1–2`）；优先级 `主会话 Turn` > `Subagent Turn` > `主动换页摘要`。

2. **令牌桶与轮间冷却**：强制 `min_turn_interval_ms`（默认 `2500 ms`）+ 适度随机抖动；支持小时/日配额护栏。

3. **三态熔断器**：连续 `N` 次（默认 `3`）解析/Schema 失败、空回复、截断，或收到 `429` 时跳闸，尊重 `Retry-After` 或按 `15s → 30s → 60s → 120s` 指数退避。

4. **Human-in-the-Loop**：识别 `401`/`403` 或人机验证页后暂停该 Provider 队列（不做自动绕过），通知用户并聚焦窗口，人工处理后经 `POST /admin/providers/:id/resume` 恢复。

5. **辅助小请求拦截与显式回退**：无 `tools` 且 `max_tokens <= 256` 或标题生成请求分流至 `local_rule` / 本地模型；跨服务商自动回退默认关闭。

### 8.2 三协议错误映射表（含 HTTP 200 流内错误）

**A. 首字节前 HTTP 状态码映射**：

| 内部 `TransportError` | HTTP 状态码 | `x-should-retry` | OpenAI `error.type` | Anthropic `error.type` | 
| ----- | ----- | ----- | ----- | ----- | 
| `RateLimited` | `429`（附 `Retry-After`） | `true` | `rate_limit_error` | `rate_limit_error` | 
| `UpstreamOverloaded` | `529`（Anthropic）/ `503`（OpenAI） | `true` | `server_error` | `overloaded_error` | 
| `AuthRequired` | `401` | `false` | `authentication_error` | `authentication_error` | 
| `PermissionDenied` | `403` | `false` | `permission_error` | `permission_error` | 
| `HumanCheckRequired` | `503` | **`false`** | `service_unavailable` | `api_error`（非 `overloaded_error`） | 
| `UnsupportedCapability` | `400` | `false` | `invalid_request_error` | `invalid_request_error` | 
| `ContextOverflow` | `400` | `false` | `context_length_exceeded` | `invalid_request_error` | 
| `StreamInterrupted` / `StreamGapDetected` | `502` | `true` | `server_error` | `api_error` | 
| `ParseFailed` / `SchemaViolation` | `502` | `false` | `invalid_response_error` | `api_error` | 

**B. HTTP 200 SSE 流建立后的流内错误**：

* **OpenAI Chat Completions**：发送 `data: {"error":{"type":"...","message":"..."}}` 并立即关闭连接（不发 `finish_reason: "stop"`）。

* **OpenAI Responses API**：发送 `event: response.failed` 与 `event: error` 后关闭流。

* **Anthropic Messages API**：发送 `event: error`（`{"type":"error","error":{"type":"...","message":"..."}}`）后关闭流。

## 9. 配置系统与四层测试验证

### 9.1 `gateway.toml` 核心片段

```
[server]
bind = "127.0.0.1:18789"
auth_token_env = "WEBBRIDGE_TOKEN"
request_timeout_secs = 600
sse_heartbeat_secs = 10
on_client_disconnect = "grace_window"   # grace_window | immediate_abort
reconnect_grace_secs = 15
idempotency_ttl_secs = 60
max_replay_buffer_bytes = 4194304

[storage]
sqlite_path = "./data/webbridge.db"
snapshot_mode = "memory_only"           # memory_only | ephemeral_sqlite | disabled
snapshot_ttl_secs = 86400
hash_session_ids_in_db = false
temp_attach_dir = "./data/tmp_attach"
cleanup_attach_on_finish = true
audit_retention_days = 14

[session]
max_inline_chars = 2500
max_turn_inline_chars = 4500
compact_ratio = 0.75
max_turns_per_tab = 30
strict_capabilities = false
redact_attachment_secrets = true
never_upload_globs = ["**/.env*", "**/*.pem", "**/*.key"]

[scheduler]
global_max_concurrent = 2
default_min_interval_ms = 2500
default_jitter_ms = 1200
circuit_breaker_failures = 3
circuit_breaker_base_cooldown_secs = 30
max_format_repair_retries = 2

[aux_filter]
enabled = true
max_tokens_threshold = 256
title_prompt_regex = "(?i)(generate|write|create).{0,30}(short|concise)?\\s*title"
target = "local_rule"

[models."web/deepseek"]
kind = "web"
provider = "deepseek"
allow_cross_vendor_fallback = false
fallback_target = ""

```

### 9.2 四层测试体系

1. **协议 Golden File 单测**：覆盖三协议正常流、并行 `tool_calls`、思考流、首字节前错误与 HTTP 200 流内错误。

2. **流式解析与 Schema 校验 Fuzz 测试**：随机 1–7 字节切片验证 128-bit 标签零泄露；验证违反 `additionalProperties: false` 与缺失 `required` 的参数 100% 拦截。

3. **会话身份与极端消歧测试**：验证 `x-opencode-session-id` 与 Claude `(session_id, agent_id)` 隔离；验证无 ID 并发相同首轮提问 100% 新建 Tab；验证**两个无 ID 会话连续多轮提问与模型输出完全一致时**，因 `|C| >= 2` 安全新建分支绝不串台；验证断连重连重放。

4. **Mock 网页靶场集成测试**：本地 `127.0.0.1` 靶场覆盖 SSE 推流、故意丢帧（`seq == last_seq + 1`）、**同源 iframe / 跨域 iframe / 动态 iframe 均无法获取 `__wbEmit` Binding**、`429`、附件上传与人机验证页挂起。

## 10. 串行渐进式开发路线（冻结版）

| 阶段 | 核心交付物 | 必须通过的验收标准 | 
| ----- | ----- | ----- | 
| **Phase 0（环境与请求头实测）** | 本地运行当前 OpenCode 2.x，抓包确认 `providers`/`package`/`settings` 配置加载及 `x-opencode-session-id` 真实请求头 | OpenCode `/models` 零告警加载，真实请求样本存入 `tests/fixtures/` | 
| **Phase 1（OpenCode 单会话 MVP）** | Rust Workspace 骨架、`gateway-core`（无损 IR）、`gateway-ingress`（Chat Completions）、`gateway-cdp`（主 Frame 专属 `executionContextId` Binding + 连续 `seq`）、`gateway-parser`（128-bit 标签 + `jsonschema` 校验）、最小 `request_id` + 有界事件重放缓冲、DeepSeek Tier 1 插件 + Mock 靶场（含 3 类 iframe 测试） | **必须完成真实网页工具闭环**：`OpenCode → WebBridge → DeepSeek 网页 → 模型输出工具调用 → OpenCode 执行 Read/Edit/Bash → 工具结果返回 WebBridge → 网页模型继续生成 → OpenCode 收到完成结果`；并通过断连重连重放与 `/admin/requests/:id/cancel` 急停验证 | 
| **Phase 2（多会话与可靠性）** | 分离身份路由、滚动 SHA-256 最大公共前缀唯一匹配（无 LRU 猜选）、并发 Subagent Tab 池、超长输出转附件与密钥扫描、换页压缩及失败降级、SQLite WAL（默认 `memory_only` + 脱敏元数据）、限流/熔断/人工接管、辅助请求过滤 | 多轮完全相同的双无 ID 会话 0 串台；35+ 轮自动换页不中断；产出首批 `criterion` 性能基线 | 
| **Phase 3（Provider 扩展）** | 插件热重载、`manifest.json` 校验、Tier 2 通用 SSE 嗅探、Tier 3 DOM 兜底（默认禁工具调用）、接入第 2 个不同架构网站 | 改插件免重编译 Rust；Mock 靶场覆盖 iframe 隔离与丢帧拦截 | 
| **Phase 4（Codex CLI / App）** | `POST /v1/responses`、`POST /v1/responses/:id/cancel`（`background=true`）、`thread-id` / `session-id` 分离映射、`previous_response_id` 完整 Item 快照（含 `ReasoningItem`）、`raw_text_mode` 工具 | Codex CLI 与 Codex App 分别完成真实代码编辑、`apply_patch` 与流重连验证 | 
| **Phase 5（Claude Code）** | `POST /v1/messages`、`count_tokens`（三态 `TokenAccuracy`）、`529`/`x-should-retry` 错误规范、流内 `event: error`、`(session_id, agent_id)` 映射与 `x-claude-code-request-class` 支持 | Claude Code 主/子代理并行跑通多轮工具调用；`HumanCheckRequired` 返回 `x-should-retry: false` 不触发 SDK 死循环 | 
| **Phase 6（可选增强）** | `crates/mcp-code-act`（QuickJS + 句柄级防 TOCTOU + 客户端 `ask` 审批指南）、可选客户端主动取消控制通道、轻量只读状态页 | 批量只读编排正常运行并按客户端策略审批 | 
