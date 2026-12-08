# WebBridge Gateway (Phase 0 & Phase 1)

基于冻结基线文档 **v1.2.1** 搭建的 Rust Workspace，包含：
- `gateway-core`：三层无损包络 IR、分离身份模型（OpenCode / Codex / Claude Code）、三态 `TokenAccuracy`、128-bit Nonce 工具函数
- `gateway-prompt`：紧凑工具协议编译器（保留 `[strict: no extra keys]` 约束提示）
- `gateway-parser`：四态流式解析器 + 动态前缀 holdback + `jsonschema` 严格校验（含 1–7 字符切片 Fuzz 测试）
- `gateway-cdp`：轻量异步 CDP 客户端 + 主 Frame 专属 `Page.createIsolatedWorld` / `executionContextId` Binding + 连续 `seq == last_seq + 1` 校验
- `gateway-ingress`：OpenAI Chat Completions SSE / 非流式端点、Bearer Token 鉴权、跨域拦截、单飞重放缓冲、断连宽限窗口、`/admin/requests/:id/cancel` 急停、Phase 0 抓包落盘
- `gateway-cli`：`probe`（Phase 0 抓包）、`serve`（Phase 1 网关）、`mock-web`（本地模拟 AI 网页 + 3 类 iframe 隔离靶场）

## 快速开始（Windows PowerShell）

### 1. 编译与运行全部单测

```powershell
cargo test --workspace
```

### 2. Phase 0：验证本机 OpenCode 2.x 配置并抓取真实请求头

1. 设置本地 Token 并启动 `probe` 模式：

```powershell
$env:WEBBRIDGE_TOKEN = "dev-local-token"
cargo run -p gateway-cli -- probe --bind 127.0.0.1:18789 --capture-dir ./tests/fixtures/captured
```

2. 将 `opencode.example.jsonc` 合并到 `%USERPROFILE%\.config\opencode\opencode.jsonc`，重启 OpenCode，执行 `/models` 选择 `WebBridge Local / DeepSeek Web` 并发送一句测试消息。
3. OpenCode 会收到回显的 `session_id` / `parent_session_id` / `cache_affinity_key`，同时脱敏后的完整请求头与 JSON 请求体会自动保存到 `./tests/fixtures/captured/` 作为后续 Golden Files。

### 3. Phase 1：先用本地 Mock 网页靶场验证 CDP 闭环

开三个 PowerShell 窗口：

```powershell
# 窗口 1：启动本地 Mock AI 网页靶场（含同源/跨域/动态 iframe）
cargo run -p gateway-cli -- mock-web --bind 127.0.0.1:19999

# 窗口 2：以独立 user-data-dir 启动 Edge/Chrome（绝不加 --remote-allow-origins=*）
& "C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe" `
  --remote-debugging-port=9222 `
  --user-data-dir="$env:TEMP\webbridge_debug_profile" `
  "http://127.0.0.1:19999/"

# 窗口 3：启动 Phase 1 网关
$env:WEBBRIDGE_TOKEN = "dev-local-token"
cargo run -p gateway-cli -- serve --config ./gateway.example.toml
```

确认 Mock 闭环通过后，在同一调试浏览器中打开 `https://chat.deepseek.com/` 并手动登录，在 OpenCode 中切回 `webbridge/deepseek-web` 即可开始真实网页 `Read/Edit/Bash` 工具循环测试。
