#!/usr/bin/env bash
# Ventoy-UI 起動スクリプト (systemd が使えない環境用フォールバック)
set -euo pipefail
cd __VENTOYUI_DIR__
exec python3 __VENTOYUI_DIR__/app.py
