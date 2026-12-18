#!/usr/bin/env bash
# debian-UI に同梱された VM Manager ソースをインストール先へ反映する。
# venv / 生成された設定・ログは保持する。noVNC もシステム配置先へ反映する。
set -euo pipefail

# sudo 経由でも対象ユーザーのホームを使う
PRIMARY_USER=$(getent passwd 1000 | cut -d: -f1 2>/dev/null || echo "")
if [[ -z "$PRIMARY_USER" && -n "${SUDO_USER:-}" && "$SUDO_USER" != "root" ]]; then
  PRIMARY_USER="$SUDO_USER"
fi
if [[ -n "$PRIMARY_USER" ]]; then
  TARGET_HOME=$(getent passwd "$PRIMARY_USER" | cut -d: -f6)
else
  TARGET_HOME="${SUDO_USER:+$(getent passwd "$SUDO_USER" | cut -d: -f6)}"
  TARGET_HOME="${TARGET_HOME:-$HOME}"
fi

SRC="$TARGET_HOME/workspace/debianui/debianui-main/vmmanager"
NEW_DEST="$TARGET_HOME/workspace/vmmanager/vmmanager-main"
LEGACY_DEST="/opt/vm-manage"
NOVNC_DIR="/usr/share/novnc"

[[ -d "$SRC" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "VM Manager のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

echo "同梱ソースを反映します: $SRC -> $DEST"
tar -C "$SRC" \
  --exclude='venv' --exclude='websockify-targets.cfg' --exclude='logs' \
  -cf - . | tar -C "$DEST" -xf -

if [[ -d "$SRC/novnc/core" && -d "$NOVNC_DIR" ]]; then
  echo "noVNC を反映します: $NOVNC_DIR"
  cp -a "$SRC/novnc/." "$NOVNC_DIR/"
fi

if [[ -f "$SRC/vm-manage.service" && -d /etc/systemd/system ]]; then
  sed "s|__VMMANAGER_DIR__|$DEST|g" "$SRC/vm-manage.service" \
    > /etc/systemd/system/vm-manage.service
  systemctl daemon-reload
fi

systemctl restart vm-manage.service
echo "VM Manager を反映し、サービスを再起動しました。"
