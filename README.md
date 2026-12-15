# WebBridge Gateway

将 AI 网页版（内置 **DeepSeek 网页版**、**腾讯元宝网页版** 与本地 **Mock 靶场**，支持自定义插件热重载）桥接为标准本地 LLM API，让 **OpenCode**、**Codex CLI / App**、**Claude Code** 直接复用网页版登录会话进行对话、工具调用与代码编辑，**零 API Token 费用**。

核心特性：
- **三协议统一接入**：同时提供 `/v1/chat/completions`（OpenCode）、`/v1/responses` + `/v1/responses/{id}/cancel`（Codex CLI/App，`previous_response_id` 快照续接）、`/v1/messages` + `/v1/messages/count_tokens`（Claude Code，支持 `thinking` / `tool_use` / `x-api-key`）。
- **多会话并发标签页池 & 一键启动**：通过 `start.bat` / `start.sh` 或 `webbridge up` 共用同一个本地调试浏览器（默认 `9222` 端口与持久化登录目录），按 `(session_id, agent_id)` 隔离并发标签页，缓存标签页失活自动重建。
- **稳态调度、限流熔断与人工接管**：内置全局/单站点并发信号量、冷却抖动、三态熔断器，遇到验证码或登录过期立即暂停并等待人工在浏览器中处理，绝不做反检测绕过或验证码自动破解；处理完成后调用 `POST /admin/providers/{id}/resume` 恢复。
- **后台标题本地短路 & 超长上下文自动脱敏转附件**：自动拦截后台标题生成请求，绝不污染主会话；超长 Prompt 自动脱敏 API Key/Token 并通过 CDP 上传为附件，就绪后再发送本轮指令。
- **脱敏审计 & 默认无明文落盘**：SQLite WAL 仅记录脱敏元数据与耗时指标，默认 `snapshot_mode = "memory_only"` 与 `allow_cross_vendor_fallback = false`。

## 一、下载 Release 开箱即用（Windows，无需安装 Rust）

### 第 1 步：下载并解压

1. 从仓库右侧 **Releases** 页面下载 Windows 压缩包（例如 `webbridge-v0.1.6-x86_64-pc-windows-msvc.zip`）。
2. 解压到任意英文路径（例如 `D:\webbridge\`），目录内包含：
   - `webbridge.exe`（主程序）
   - `start.bat`（一键启动脚本）
   - `providers\`（`deepseek`、`yuanbao`、`mock` 适配插件与 `_template` 模板，**不要删除或挪走**）
   - `gateway.example.toml`（默认网关配置，如存在 `gateway.toml` 则优先读取 `gateway.toml`）
   - `opencode.example.json`（OpenCode 配置示例）
   - `codex.example.toml`（Codex CLI / App 配置示例）

### 第 2 步：设置本地访问口令（只需做一次）

在 PowerShell 中设置本地访问口令（默认与 `start.bat` 一致）：

```powershell
[System.Environment]::SetEnvironmentVariable("WEBBRIDGE_TOKEN", "dev-local-token", "User")
```

### 第 3 步：配置你的编码代理客户端（任选或同时配置）

#### 1) OpenCode（`/v1/chat/completions`）

1. 打开 `%USERPROFILE%\.config\opencode\`（若文件夹不存在则新建）。
2. 若该目录下**已存在 `opencode.json`**，将 `opencode.example.json` 中的 `"provider": { "webbridge": { ... } }` 合并进去（不要另建 `opencode.jsonc`，以免被忽略）；若不存在则直接复制并重命名为 `opencode.json`。
3. 重启 OpenCode，输入 `/models` 即可选择 `web/deepseek`、`web/yuanbao` 或 `web/mock`。

#### 2) Codex CLI / Codex App（`/v1/responses`）

将 `codex.example.toml` 内容合并到 `%USERPROFILE%\.codex\config.toml`（macOS/Linux 为 `~/.codex/config.toml`）：

```toml
model_provider = "webbridge"
model = "web/deepseek"

[model_providers.webbridge]
name = "WebBridge Local Gateway"
base_url = "http://127.0.0.1:18789/v1"
env_key = "WEBBRIDGE_TOKEN"
wire_api = "responses"
```

#### 3) Claude Code（`/v1/messages`）

在终端设置环境变量指向本地网关后启动 `claude`：

```powershell
$env:ANTHROPIC_BASE_URL = "http://127.0.0.1:18789"
$env:ANTHROPIC_API_KEY = "dev-local-token"
claude --model web/deepseek
```

### 第 4 步：双击 `start.bat` 一键启动

1. 双击解压目录中的 **`start.bat`**（等价于运行 `webbridge.exe up`）。
2. 程序会自动拉起独立 Edge / Chrome 调试窗口（登录态保存在 `.webbridge-profile\`，不影响日常浏览器），并自动打开 DeepSeek 与腾讯元宝页面。
3. 首次使用在浏览器中手动登录你的账号即可（后续启动自动保持登录）。
4. 保持命令行窗口与调试浏览器开启（可最小化），回到 OpenCode / Codex / Claude Code 直接开始对话。

## 二、常用自检与运维接口

```powershell
# 本地一键自检（检查浏览器路径、Profile 锁、CDP 连通性、各 Provider 登录态与输入框/发送按钮/附件控件）
.\webbridge.exe probe --check

# 仅测试客户端配置连通性（不打开网页，回显请求头与 session_id）
.\start.bat probe
```

运行中可通过本地管理接口（需携带 `Authorization: Bearer dev-local-token`）排查或运维：
- `GET http://127.0.0.1:18789/admin/health`：查看已注册模型、协议列表与活跃请求数
- `GET http://127.0.0.1:18789/admin/status`：查看各 Provider 熔断状态、人工接管暂停状态与审计计数
- `POST http://127.0.0.1:18789/admin/providers/{id}/resume`：在浏览器手动完成登录或验证码后恢复站点调度
- `POST http://127.0.0.1:18789/admin/providers/reload`：修改 `providers/` 下脚本后免重启热重载
- `POST http://127.0.0.1:18789/admin/requests/{id}/cancel`：主动中止指定生成请求

## 三、macOS / Linux 下载使用

解压 `.tar.gz` 后，按上述方式配置 OpenCode / Codex / Claude Code，然后执行：

```bash
chmod +x ./start.sh ./webbridge
./start.sh
```

## 四、开发者：源码编译、测试与插件扩展

```bash
# 运行全部工作区测试（8 个 crate：核心协议、提示词编译、流式工具解析、会话路由与 SQLite、调度熔断、CDP 传输、三协议网关）
cargo test --workspace

# 校验所有 Provider 脚本编码（UTF-8 无 BOM）与 JS 语法
for f in providers/*/*.js; do node -c "$f"; done

# 启动本地 Mock AI 网页靶场（用于无账号端到端验证）
cargo run -p gateway-cli -- mock-web --bind 127.0.0.1:19999

# 编译 Release 二进制
cargo build --release -p gateway-cli
```

新增站点适配请参考 [`providers/README.md`](./providers/README.md) 与 `providers/_template/`；完整架构基线见 [`docs/architecture.md`](./docs/architecture.md)。
