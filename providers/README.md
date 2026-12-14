# Provider 插件规范与执行世界边界

WebBridge Gateway 通过 CDP 在目标页面主 Frame 上维护两类执行上下文，编写或维护 `providers/<id>/` 插件时必须严格遵守作用域边界：

## 1. 主世界（MAIN World）与隔离世界（Isolated World）职责

| 上下文 | 运行脚本 | 权限与职责 | 禁止事项 |
| --- | --- | --- | --- |
| **隔离世界** (`wb_main_bridge`) | 网关内置 `relay.js` | 仅主 Frame 专属 `executionContextId` 持有 `__wbEmit` Binding；监听自定义 DOM 事件并附带 `tab_secret` 转发回 Rust 核心。 | 不直接劫持页面 `fetch`/`XMLHttpRequest` 或原生 DOM 原型。 |
| **主世界** (`MAIN` world) | `hook.js` | 劫持页面 `window.fetch` / `XMLHttpRequest.prototype`，解析 SSE 增量并通过 `window.dispatchEvent(new CustomEvent(window.__WB_CHANNEL_EVENT__, ...))` 推送给隔离世界中继；可提供需要原生原型访问的辅助函数（如 `window.__wbEnsureFileInputMounted`）。 | 禁止绕过反自动化检测或伪造浏览器指纹。 |
| **页面 DOM 交互** | `input.js` | 负责聚焦输入框（`__wbFocusInput`）、捕获阶段 Enter 发送兜底、显式发送（`__wbSubmitInput`）、输入框判空（`__wbIsInputEmpty`）、附件前置挂载（`__wbPrepareAttachmentInput`）、附件就绪检测（`__wbWaitAttachmentReady`）、新对话切换（`__wbNewChat`）与就绪检测（`__wbIsChatReady`）。 | **不要**在 `input.js` 中覆写 `fetch`、`XMLHttpRequest` 或 `HTMLInputElement.prototype`（以便未来独立迁移到隔离世界时不失效）；全局快捷键兜底应使用 `document.addEventListener('keydown', ..., true)` 捕获阶段监听，避免被富文本编辑器（如 Quill）吞掉冒泡事件。 |

## 2. 推荐钩子约定

- `window.__wbFocusInput() -> boolean`：聚焦聊天输入框。
- `window.__wbSubmitInput() -> boolean`（可选）：显式点击发送按钮，用于 `Enter` 键被编辑器拦截时的网关兜底。
- `window.__wbIsInputEmpty() -> boolean`（可选）：判断输入框内容是否已清空，用于确认 `Enter` 是否已成功提交。
- `window.__wbPrepareAttachmentInput() -> boolean | Promise<boolean>`（可选）：在网关执行 `DOM.querySelector(file_input_selector)` 前触发，用于 SPA 懒加载挂载 `<input type="file">`。
- `window.__wbWaitAttachmentReady(filename) -> boolean`：轮询确认附件上传与解析完成。
- `window.__wbNewChat() -> boolean`：切换新对话。
- `window.__wbIsChatReady() -> boolean`（可选）：确认新对话路由切换完成后编辑器已可见就绪。
- `window.__wbClickStop() -> boolean`：点击页面停止生成按钮。

## 3. 编码与发布前检查

- 所有 `providers/**/*.js` 与 `manifest.json` 必须使用 **UTF-8 无 BOM** 编码。
- 提交或发版前必须通过语法检查：
  ```bash
  node -c providers/*/*.js
  ```
