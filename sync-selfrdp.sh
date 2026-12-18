#!/usr/bin/env bash
# debian-UI に同梱された SelfRDP ソースをインストール先へ反映する。
# Devolutions Gateway のバイナリや workspace/selfrdp/selfrdp-data (プロファイル等) は触らない。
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

SRC="$TARGET_HOME/workspace/debianui/debianui-main/selfrdp"
NEW_DEST="$TARGET_HOME/workspace/selfrdp/selfrdp-main"
LEGACY_DEST="/opt/selfrdp"

[[ -f "$SRC/selfrdp-control.py" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "SelfRDP のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

echo "同梱ソースを反映します: $SRC -> $DEST"
cp -a "$SRC/." "$DEST/"
chmod 0755 "$DEST/selfrdp-control.py"
if [[ -f "$DEST/selfrdp-nginx.conf" && -d /etc/nginx/conf.d ]]; then
  sed "s|__SELFRDP_DIR__|$DEST|g" "$DEST/selfrdp-nginx.conf" \
    > /etc/nginx/conf.d/selfrdp.conf
  nginx -t >/dev/null 2>&1 && systemctl reload nginx >/dev/null 2>&1 || true
fi
systemctl restart devolutions-gateway.service 2>/dev/null || true
systemctl restart selfrdp.service 2>/dev/null || true
echo "SelfRDP を反映し、サービスを再起動しました。"
