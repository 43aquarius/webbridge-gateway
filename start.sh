#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

export WEBBRIDGE_TOKEN="${WEBBRIDGE_TOKEN:-dev-local-token}"

if [ "${1:-}" = "probe" ]; then
  echo "[WebBridge] 启动配置探测模式（http://127.0.0.1:18789）..."
  exec ./webbridge probe --bind 127.0.0.1:18789 --token "$WEBBRIDGE_TOKEN"
fi

echo "========================================================"
echo "  WebBridge Gateway 一键启动（DeepSeek + 腾讯元宝）"
echo "  监听地址: http://127.0.0.1:18789/v1"
echo "  访问口令: $WEBBRIDGE_TOKEN"
echo "========================================================"
echo
echo "[提示] 首次启动会自动拉起独立调试浏览器，请登录 DeepSeek / 腾讯元宝。"
echo "[提示] 登录态保存在 ./.webbridge-profile 中，后续无需重登。"
echo

exec ./webbridge up "$@"
