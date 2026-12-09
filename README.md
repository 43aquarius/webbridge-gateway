# WebBridge Gateway

把免费的 AI 网页版（目前支持 DeepSeek 网页版，后续扩展更多站点）桥接成标准的本地 OpenAI 接口，让 **OpenCode**（后续支持 Codex CLI / Claude Code）直接用网页版账号干活，**零 API Token 费用**。

> 注意：本项目不是独立聊天软件，它是一个“后台翻译器/桥梁”——一边连着你登录了 DeepSeek 的浏览器窗口，一边给 OpenCode 提供本地接口。

## 一、下载 Release 直接使用（Windows 推荐，无需安装 Rust / 无需编译）

### 第 1 步：下载并解压

1. 打开本仓库右侧的 **Releases** 页面，下载 Windows 压缩包（文件名形如 `webbridge-v0.1.1-x86_64-pc-windows-msvc.zip`）。
2. 将压缩包解压到任意英文路径文件夹（例如 `D:\webbridge\`）。解压后里面会有：
   - `webbridge.exe`（主程序）
   - `start-deepseek.bat`（一键启动脚本）
   - `start-probe.bat`（OpenCode 配置测试脚本）
   - `providers\`（网页适配插件目录，**不要删除或挪走**）
   - `gateway.example.toml`（默认配置）
   - `opencode.example.jsonc`（OpenCode 配置示例）

### 第 2 步：配置 OpenCode（只需做一次）

1. 打开文件资源管理器，在地址栏输入 `%USERPROFILE%\.config\opencode\` 回车（若文件夹不存在就新建一个）。
2. 用记事本打开或新建 `opencode.jsonc`，将压缩包里 `opencode.example.jsonc` 的内容复制进去（如果你已有该文件，只需把里面的 `"providers": { "webbridge": ... }` 这段合并进去）。
3. 打开 PowerShell，设置一个本地访问口令（任意字符串，下面用 `dev-local-token` 举例，与一键脚本默认一致）：

```powershell
[System.Environment]::SetEnvironmentVariable("WEBBRIDGE_TOKEN", "dev-local-token", "User")
```

4. **完全关闭并重启 OpenCode**，在 OpenCode 中输入 `/models`，能看到 `WebBridge Local / DeepSeek Web (via WebBridge)` 就说明配置成功了。

### 第 3 步：双击启动网关并登录网页版

1. 双击解压目录里的 **`start-deepseek.bat`**。
2. 脚本会自动拉起一个独立的 Edge/Chrome 窗口并打开 `https://chat.deepseek.com/`（独立登录目录，不影响你日常浏览器）。
3. 在弹出的浏览器里**手动登录你的 DeepSeek 账号**（以后会记住登录态，不必每次重登）。
4. 回到黑色命令行窗口按一下 **回车**，`webbridge.exe` 就会开始监听 `http://127.0.0.1:18789`。

> 不要关闭这个浏览器窗口，也不要关闭黑色命令行窗口（可以最小化）。

### 第 4 步：在 OpenCode 里开始使用

在 OpenCode 里选中 `WebBridge Local / DeepSeek Web (via WebBridge)`，正常对话、让它读文件/改代码/跑命令即可。

### 常见问题排查

- **不知道 OpenCode 配对了没？**  
  先不要开浏览器，直接双击 **`start-probe.bat`**，然后在 OpenCode 里选 `DeepSeek Web` 随便发一句“你好”。如果 OpenCode 立刻回复 `[WebBridge Phase 0 Probe OK]`，说明 OpenCode 到网关的链路 100% 通了（同时会在 `tests\fixtures\captured\` 保存脱敏后的抓包样本）。
- **提示找不到浏览器或连不上 `127.0.0.1:9222`？**  
  确保先通过 `start-deepseek.bat` 打开调试浏览器（日常直接点桌面图标开的 Edge/Chrome 没开调试端口，网关连不上）。
- **如何紧急停止当前网页生成？**  
  在浏览器里直接点 DeepSeek 的停止按钮，或调用本地管理接口 `POST http://127.0.0.1:18789/admin/requests/<request_id>/cancel`。
- **提示端口被占用？**  
  修改 `gateway.example.toml` 中的 `bind = "127.0.0.1:18789"` 和 `opencode.jsonc` 中的 `baseURL` 保持一致即可。

## 二、macOS / Linux 下载使用

下载对应系统的 `.tar.gz` 解压后：

```bash
# 1. 以独立用户目录启动带远程调试端口的 Chrome（仅本地）
google-chrome --remote-debugging-port=9222 --user-data-dir=/tmp/webbridge_profile https://chat.deepseek.com/ &

# 2. 在浏览器登录 DeepSeek 后，启动网关
export WEBBRIDGE_TOKEN="dev-local-token"
./webbridge serve --config ./gateway.example.toml
```

## 三、开发者：从源码编译与测试

仅在你需要修改代码、自己二次开发时才需要安装 Rust 工具链：

```powershell
# 运行全部单元测试（含流式解析 Fuzz、Schema 严格校验、单飞重放）
cargo test --workspace

# 启动本地 Mock AI 网页靶场（用于免账号调试 CDP 与 iframe 隔离）
cargo run -p gateway-cli -- mock-web --bind 127.0.0.1:19999

# 编译发布版二进制
cargo build --release -p gateway-cli
```

完整架构设计见 [`docs/architecture.md`](./docs/architecture.md)（v1.2.1 冻结基线）。
