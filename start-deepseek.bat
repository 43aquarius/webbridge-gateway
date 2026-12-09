@echo off
chcp 65001 >nul
setlocal

cd /d "%~dp0"

if not exist "webbridge.exe" (
    echo [错误] 当前目录未找到 webbridge.exe，请先完整解压 Release 压缩包后再双击运行。
    pause
    exit /b 1
)

if "%WEBBRIDGE_TOKEN%"=="" set "WEBBRIDGE_TOKEN=dev-local-token"

set "BROWSER="
if exist "%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe" set "BROWSER=%ProgramFiles(x86)%\Microsoft\Edge\Application\msedge.exe"
if "%BROWSER%"=="" if exist "%ProgramFiles%\Microsoft\Edge\Application\msedge.exe" set "BROWSER=%ProgramFiles%\Microsoft\Edge\Application\msedge.exe"
if "%BROWSER%"=="" if exist "%ProgramFiles%\Google\Chrome\Application\chrome.exe" set "BROWSER=%ProgramFiles%\Google\Chrome\Application\chrome.exe"
if "%BROWSER%"=="" if exist "%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe" set "BROWSER=%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe"

if "%BROWSER%"=="" (
    echo [错误] 未自动找到 Edge 或 Chrome，请手动用 --remote-debugging-port=9222 启动浏览器并打开 https://chat.deepseek.com/
) else (
    echo [1/2] 正在启动独立调试浏览器并打开 DeepSeek...
    start "" "%BROWSER%" --remote-debugging-port=9222 --user-data-dir="%TEMP%\webbridge_debug_profile" "https://chat.deepseek.com/"
)

echo.
echo ============================================================
echo 请在刚弹出的浏览器窗口中登录 DeepSeek 账号。
echo 登录完成并看到对话输入框后，回到本窗口按任意键启动网关...
echo ============================================================
pause >nul

echo [2/2] 正在启动 WebBridge Gateway (http://127.0.0.1:18789)...
echo 当前本地 Token: %WEBBRIDGE_TOKEN%
echo (保持本窗口和浏览器窗口打开即可，按 Ctrl+C 退出)
echo.
webbridge.exe serve --config gateway.example.toml
pause
