#!/usr/bin/env bash
# debian-UI に同梱された Easy LXD ソースをインストール先へ反映する。
# node_modules は生成物のため保持する。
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

SRC="$TARGET_HOME/workspace/debianui/debianui-main/easylxd"
NEW_DEST="$TARGET_HOME/workspace/easylxd/easylxd-main"
LEGACY_DEST="/opt/easy-lxd"

[[ -d "$SRC" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "Easy LXD のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

echo "同梱ソースを反映します: $SRC -> $DEST"
tar -C "$SRC" --exclude='node_modules' -cf - . | tar -C "$DEST" -xf -
systemctl restart easy-lxd.service
echo "Easy LXD を反映し、サービスを再起動しました。"
