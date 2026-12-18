#!/usr/bin/env bash
# debian-UI に同梱された selfEx ソースをインストール先へ反映する。
# server.js (シークレットを含む生成物) / node_modules は原則保持し、
# server.js.template が変更された場合のみ設定値を引き継いで再生成する。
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

SRC="$TARGET_HOME/workspace/debianui/debianui-main/selfex"
NEW_DEST="$TARGET_HOME/workspace/selfex/selfex-main"
LEGACY_DEST="/opt/selfex"

[[ -d "$SRC" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "selfEx のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

# テンプレートが変わった場合のみ server.js を作り直す (既存の設定値を引き継ぐ)
NEEDS_REGEN=0
if [[ -f "$DEST/server/server.js.template" ]] && \
   ! cmp -s "$SRC/server/server.js.template" "$DEST/server/server.js.template"; then
  NEEDS_REGEN=1
fi

echo "同梱ソースを反映します: $SRC -> $DEST"
tar -C "$SRC" --exclude='server/node_modules' --exclude='server/server.js' -cf - . | tar -C "$DEST" -xf -

if [[ $NEEDS_REGEN -eq 1 && -f "$DEST/server/server.js" ]]; then
  SERVER_JS="$DEST/server/server.js"
  echo "server.js.template が更新されたため server.js を再生成します (設定値は保持)"

  PORT_VAL=$(sed -n "s/^const PORT = parseInt(process.env.PORT || '\([^']*\)', 10);.*/\1/p" "$SERVER_JS" | head -n 1)
  OO_PORT_VAL=$(sed -n "s/^const OO_PORT = parseInt(process.env.ONLYOFFICE_PORT || '\([^']*\)', 10);.*/\1/p" "$SERVER_JS" | head -n 1)
  ROOT_VAL=$(sed -n "s/^const ROOT_DIR = path.resolve(process.env.ROOT_DIR || '\([^']*\)');.*/\1/p" "$SERVER_JS" | head -n 1)
  SECRET_VAL=$(sed -n "s/^const ONLYOFFICE_SECRET = process.env.ONLYOFFICE_SECRET || '\([^']*\)';.*/\1/p" "$SERVER_JS" | head -n 1)

  PORT_VAL=${PORT_VAL:-3362}
  OO_PORT_VAL=${OO_PORT_VAL:-3322}
  ROOT_VAL=${ROOT_VAL:-/}
  if [[ -z "$SECRET_VAL" ]]; then
    SECRET_VAL=$(python3 -c "import secrets; print(secrets.token_hex(32))")
  fi

  cp -f "$DEST/server/server.js.template" "$SERVER_JS"
  sed -i \
    -e "s,__PORT__,${PORT_VAL},g" \
    -e "s,__OO_PORT__,${OO_PORT_VAL},g" \
    -e "s,__ROOT_DIR__,${ROOT_VAL},g" \
    -e "s,__OO_SECRET__,${SECRET_VAL},g" \
    "$SERVER_JS"
  chmod 0644 "$SERVER_JS"
fi

systemctl restart selfex.service
echo "selfEx を反映し、サービスを再起動しました。"
