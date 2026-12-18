#!/usr/bin/env bash
# debian-UI に同梱された Ventoy-UI ソースをインストール先へ反映する。
set -euo pipefail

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

SRC="$TARGET_HOME/workspace/debianui/debianui-main/ventoyui"
NEW_DEST="$TARGET_HOME/workspace/ventoyui/ventoyui-main"
LEGACY_DEST="/opt/ventoy-ui"

[[ -f "$SRC/app.py" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "Ventoy-UI のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

echo "同梱ソースを反映します: $SRC -> $DEST"
cp -a "$SRC/." "$DEST/"

if [[ -f "$SRC/ventoy-ui.service" && -d /etc/systemd/system ]]; then
  sed "s|__VENTOYUI_DIR__|$DEST|g" "$SRC/ventoy-ui.service" \
    > /etc/systemd/system/ventoy-ui.service
  systemctl daemon-reload
fi
systemctl restart ventoy-ui.service 2>/dev/null || true
echo "Ventoy-UI を反映し、サービスを再起動しました。"
