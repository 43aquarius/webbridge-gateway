# WebBridge Gateway

将免费的 AI 网页版（已内置 **DeepSeek 网页版** 与 **腾讯元宝网页版**，支持插件扩展）桥接为标准本地 OpenAI 接口，让 **OpenCode** 直接复用网页版账号进行对话、工具调用与代码编辑，**零 API Token 费用**。

核心特性：
- **一键多平台路由**：通过 `start.bat` / `start.sh` 或 `webbridge up` 共用同一个调试浏览器（默认 `9222` 端口与持久化登录目录），按模型名自动打开并路由到 DeepSeek / 腾讯元宝各自独立标签页。
- **后台标题请求本地短路**：自动拦截 OpenCode 后台标题生成请求并在本地返回，绝不污染网页 AI 主会话上下文；切换 `session_id` 时自动开启新对话并重注上下文。
- **超长上下文自动转文件上传**：当 OpenCode 携带大量工具定义超过网页输入框字数上限时，自动将上下文写成临时 `.md` 文件并通过 CDP 上传至页面附件控件，就绪后再发送本轮简短指令。

## 一、下载 Release 开箱即用（Windows，无需安装 Rust）

### 第 1 步：下载并解压

1. 从仓库右侧 **Releases** 页面下载 Windows 压缩包（例如 `webbridge-v0.2.0-x86_64-pc-windows-msvc.zip`）。
2. 解压到任意英文路径（例如 `D:\webbridge\`），目录内包含：
   - `webbridge.exe`（主程序）
   - `start.bat`（统一一键启动脚本）
   - `providers\`（`deepseek`、`yuanbao`、`mock` 网页适配插件，**不要删除或挪走**）
   - `gateway.example.toml`（默认网关配置，如存在 `gateway.toml` 则优先读取 `gateway.toml`）
   - `opencode.example.json`（OpenCode 正式 Schema 配置示例）

### 第 2 步：配置 OpenCode（只需做一次）

1. 打开 `%USERPROFILE%\.config\opencode\`（若文件夹不存在则新建）。
2. **重要提示**：如果该目录下**已经存在 `opencode.json`**，请直接把 `opencode.example.json` 里的 `"provider": { "webbridge": { ... } }` 合并进 **`opencode.json`**，**不要**另外新建 `opencode.jsonc`（OpenCode 优先读取 `opencode.json`，同时存在时新建的 `opencode.jsonc` 会被忽略）。如果目录下还没有任何配置文件，直接将 `opencode.example.json` 复制并重命名为 `opencode.json` 即可。
3. 在 PowerShell 中设置本地访问口令（默认与 `start.bat` 一致）：

```powershell
[System.Environment]::SetEnvironmentVariable("WEBBRIDGE_TOKEN", "dev-local-token", "User")
```

4. **完全关闭并重启 OpenCode**，输入 `/models` 即可看到：
   - `DeepSeek Web (via WebBridge)`（`web/deepseek`）
   - `Tencent Yuanbao Web (via WebBridge)`（`web/yuanbao`）
   - `Mock Web Target (Local Test)`（`web/mock`）

### 第 3 步：双击 `start.bat` 一键启动

1. 直接双击解压目录中的 **`start.bat`**（等价于运行 `webbridge.exe up`）。
2. 程序会自动拉起一个独立的 Edge / Chrome 调试窗口（登录态保存在当前目录 `.webbridge-profile\`，不影响日常浏览器），并自动打开 DeepSeek 与腾讯元宝页面。
3. 首次使用在浏览器中分别登录你的 DeepSeek / 腾讯元宝账号即可（后续启动自动保持登录）。
4. 保持命令行窗口与调试浏览器开启（可最小化），回到 OpenCode 选好模型直接开始对话。

> 想先不登录浏览器、仅测试 OpenCode 配置是否连通？可在终端运行 `start.bat probe`，在 OpenCode 中发送任意消息，收到 `[WebBridge Probe OK]` 即表示链路畅通。

## 二、macOS / Linux 下载使用

解压 `.tar.gz` 后，同样将 `opencode.example.json` 合并到 `~/.config/opencode/opencode.json`，然后执行：

```bash
chmod +x ./start.sh ./webbridge
./start.sh
```

`start.sh` 会自动设置默认 `WEBBRIDGE_TOKEN` 并执行 `./webbridge up`，自动拉起持久化调试浏览器并启动多标签页网关。

## 三、开发者：源码编译与测试

```bash
# 运行全部单元测试（含后台标题拦截、DeepSeek/元宝 SSE 解析、超长上下文附件降级、流式工具解析）
cargo test --workspace

# 启动本地 Mock AI 网页靶场（用于无账号端到端验证）
cargo run -p gateway-cli -- mock-web --bind 127.0.0.1:19999

# 一键启动网关（自动拉起浏览器）
cargo run -p gateway-cli -- up

# 编译 Release 二进制
cargo build --release -p gateway-cli
```

完整架构基线见 [`docs/architecture.md`](./docs/architecture.md)。
