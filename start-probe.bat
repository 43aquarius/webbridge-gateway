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

echo ============================================================
echo 启动 OpenCode 连通性探测模式 (Phase 0 Probe)
echo 监听地址: http://127.0.0.1:18789
echo 本地 Token: %WEBBRIDGE_TOKEN%
echo 现在打开 OpenCode 选择 WebBridge 模型发一句“你好”测试连通性。
echo ============================================================
echo.
webbridge.exe probe --bind 127.0.0.1:18789 --capture-dir .\tests\fixtures\captured
pause
