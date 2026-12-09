@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"

if "%WEBBRIDGE_TOKEN%"=="" set "WEBBRIDGE_TOKEN=dev-local-token"

if /I "%~1"=="probe" (
    echo [WebBridge] 启动配置探测模式（http://127.0.0.1:18789）...
    .\webbridge.exe probe --bind 127.0.0.1:18789 --token "%WEBBRIDGE_TOKEN%"
    pause
    exit /b %ERRORLEVEL%
)

echo ========================================================
echo   WebBridge Gateway 一键启动（DeepSeek + 腾讯元宝）
echo   监听地址: http://127.0.0.1:18789/v1
echo   访问口令: %WEBBRIDGE_TOKEN%
echo ========================================================
echo.
echo [提示] 首次启动会自动打开独立浏览器窗口，请分别登录 DeepSeek / 腾讯元宝。
echo [提示] 登录态会保存在当前目录 .webbridge-profile 中，下次无需重复登录。
echo [提示] 请保持本窗口和调试浏览器开启（可最小化），随后在 OpenCode 中直接对话。
echo.

.\webbridge.exe up
pause
