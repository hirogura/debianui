#!/bin/bash
# ============================================================
# Easy Incus UI Installer (Debian / Ubuntu / CachyOS・Arch Linux 対応)
#
# /etc/os-release の ID / ID_LIKE で OS を判別し、パッケージ導入方法を
# 切り替える。
#   - Arch 系 (CachyOS 等): pacman で依存パッケージ (curl git nodejs npm
#     base-devel python3 pciutils usbutils jq tailscale incus dkms
#     btrfs-progs) とカーネルヘッダを導入。Incus は pacman 版 (snap 不使用)
#     のため incus.socket / incus.service 前提の systemd ユニットを生成する。
#   - Debian / Ubuntu 系: apt-get で curl / Node.js (nodesource) /
#     build-essential / pciutils を導入 (従来どおり)。
#     Incus 本体は incus-setup.sh が判別する (Debian/Ubuntu: apt 版 / Arch: pacman 版)。
# 共通:
#   - Btrfs 環境では /opt/incus-pool・/opt/lxd-data を事前に独立サブボリューム
#     として作成 (snapper のシステムスナップショットから除外するため。
#     非Btrfs 環境や空でない既存ディレクトリでは通常ディレクトリのまま)。
#   - tarball の正当性検証、node-pty のビルド確認を行う。
# ============================================================
set -euo pipefail

# debian-UI に同梱されたソースから導入する場合は EASYINCUS_LOCAL_SRC にそのディレクトリを指定する。
LOCAL_SRC="${EASYINCUS_LOCAL_SRC:-}"
# debian-UI の /easyincus/ プロキシ経由で使うため、別ポート (3329) の公開は不要。
SKIP_SERVE="${EASYINCUS_SKIP_SERVE:-0}"

# インストール先はプライマリユーザーのホーム配下の専用 workspace にする。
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
INSTALL_DIR="$TARGET_HOME/workspace/easyincus/easyincus-main"
INCUS_POOL_DIR="${INCUS_POOL_DIR:-$TARGET_HOME/workspace/easyincus/incus-pool}"
LXD_DATA_DIR="${LXD_DATA_DIR:-$TARGET_HOME/workspace/lxd-data}"
LEGACY_INCUS_POOL_DIR="/opt/incus-pool"
LEGACY_LXD_DATA_DIR="/opt/lxd-data"
PORT=3329
REPO_URL="https://github.com/hirogura/easyincus"
GIT_BRANCH="main"

echo "=== Easy Incus UI Installer (GitHub版) ==="
echo ""

# ------------------------------------------------------------
# OS 判別 (/etc/os-release の ID / ID_LIKE で判定)
# ------------------------------------------------------------
IS_ARCH=false
IS_DEBIAN=false
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  echo "OS: ${PRETTY_NAME:-$ID}"
  case "${ID:-}" in
    debian) IS_DEBIAN=true ;;
  esac
  case "${ID_LIKE:-} ${ID:-}" in
    *arch*)
      IS_ARCH=true
      echo "Arch 系として検出しました。pacman で導入します。"
      ;;
    *)
      if [ "$IS_DEBIAN" = true ]; then
        echo "Debian 系として検出しました。apt-get で導入します (Incus は apt 版、snap 不使用)。"
      else
        echo "Ubuntu 系として検出しました。apt-get で導入します (Incus は apt 版)。"
      fi
      ;;
  esac
fi

# --- Incus ---
# Incus のインストール・初期化はソース取得後に incus-setup.sh で必ず実施する。
# (Ubuntu Server は incus snap がプリインストールされているため未初期化のまま
#  見逃され、「No root disk device found」エラーの原因になっていた)
# snap 版 incus が /snap/bin にある環境向けに PATH を通す (存在しない環境では無害)。
if [ -d /snap/bin ]; then
  export PATH="/snap/bin:$PATH"
fi

if [ "$IS_ARCH" = true ]; then
  # ------------------------------------------------------------
  # Arch 系 (CachyOS 等): pacman で依存パッケージを一括導入
  # ------------------------------------------------------------
  command -v pacman &>/dev/null || { echo "ERROR: pacman が見つかりません。CachyOS/Arch 系でのみ動作します。"; exit 1; }
  if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: root 権限が必要です。sudo で実行してください。"
    exit 1
  fi
  # incus 本体 / Node.js / ビルドツール / GPU・チューナー検出用 / Tailscale を一括導入。
  echo "依存パッケージを確認・インストール中 (pacman)..."
  pacman -Sy --needed --noconfirm \
    curl git nodejs npm base-devel python3 \
    pciutils usbutils jq procps-ng \
    tailscale incus dkms btrfs-progs \
    || { echo "ERROR: pacman での依存パッケージ導入に失敗しました"; exit 1; }

  # カーネルヘッダ (px4_drv の DKMS ビルド時に必要。無くても本体動作には支障なし)
  KVER="$(uname -r)"
  if [[ "$KVER" == *cachyos* ]]; then
    pacman -Sy --needed --noconfirm linux-cachyos-headers \
      || echo "WARNING: linux-cachyos-headers を導入できませんでした (px4_drv の DKMS 時に手動導入してください)"
  else
    pacman -Sy --needed --noconfirm linux-headers \
      || echo "WARNING: linux-headers を導入できませんでした (px4_drv の DKMS 時に手動導入してください)"
  fi

  # --- Node.js / npm ---
  command -v node &>/dev/null || { echo "ERROR: node が見つかりません (pacman の nodejs を確認してください)"; exit 1; }
  command -v npm &>/dev/null || { echo "ERROR: npm が見つかりません (pacman の npm を確認してください)"; exit 1; }
  NODE_PATH="$(command -v node)"
  echo "Node: $(node -v) ($NODE_PATH)"
  echo "npm: $(npm -v)"
else
  # ------------------------------------------------------------
  # Ubuntu / Debian 系: apt-get で導入 (従来どおり)
  # ------------------------------------------------------------
  # --- curl (GitHubからの取得に必要) ---
  if ! command -v curl &>/dev/null; then
    echo "curl をインストールします..."
    apt-get install -y curl
  fi

  # --- Node.js ---
  NODE_PATH=""
  if command -v node &>/dev/null; then
    NODE_PATH=$(command -v node)
    echo "Node: $(node -v) ($NODE_PATH)"
  else
    for candidate in /usr/local/bin/node /usr/bin/node "$HOME/.nvm/versions/node"/*/bin/node /root/.nvm/versions/node/*/bin/node; do
      if [ -x "$candidate" ]; then NODE_PATH="$candidate"; echo "Node (found): $NODE_PATH"; break; fi
    done
  fi
  if [ -z "$NODE_PATH" ]; then
    echo "Node.js が見つかりません。インストールします..."
    curl -fsSL https://deb.nodesource.com/setup_lts.x | bash -
    apt-get install -y nodejs
    NODE_PATH=$(command -v node)
  fi
  if [[ "$NODE_PATH" == *"/.nvm/"* ]]; then
    ln -sf "$NODE_PATH" /usr/local/bin/node
    NODE_PATH=/usr/local/bin/node
  fi
  [ ! -x "$NODE_PATH" ] && { echo "ERROR: node のインストールに失敗"; exit 1; }

  # --- npm ---
  if ! command -v npm &>/dev/null; then
    echo "npm が見つかりません。インストールします..."
    apt-get install -y npm
  fi
  echo "npm: $(npm -v)"

  # --- build tools for node-pty ---
  if ! dpkg -s build-essential &>/dev/null 2>&1; then
    echo "build-essential をインストール中..."
    apt-get install -y build-essential python3
  fi

  # --- pciutils ---
  if ! command -v lspci &>/dev/null; then
    echo "pciutils をインストールします..."
    apt-get install -y pciutils
  fi
fi

# --- tailscale (Serveに必要) ---
command -v tailscale &>/dev/null || { echo "ERROR: tailscale is not installed"; exit 1; }
if ! tailscale status &>/dev/null; then
  echo "WARNING: tailscale にログインしていません。'tailscale up' でログインしてから Serve 設定を確認してください。"
fi

# --- 既存停止 ---
if pgrep -f "node.*easy-incus/server.js" &>/dev/null; then
  echo "既存の Easy Incus を停止します..."
  pkill -f "node.*easy-incus/server.js" 2>/dev/null || true
  sleep 1
fi

# --- ディレクトリ ---
mkdir -p "$INSTALL_DIR"

# --- Incus プール・共有データを Btrfs サブボリュームとして事前作成 ---
# CachyOS既定ではホーム配下も @ サブボリューム内のため、独立サブボリューム化して
# snapperのシステムスナップショットからコンテナ実体・共有データを除外する。
# (fstab追記不要。非Btrfs環境では通常ディレクトリになる。incus-setup.sh側でも
#  同じ保証を行うため二重化しても安全。空でない既存ディレクトリは保護のため維持。)
ensure_btrfs_subvolume() {
  local dir="$1"
  command -v btrfs &>/dev/null || { mkdir -p "$dir"; return 0; }
  local parent
  parent="$(dirname "$dir")"
  [ -d "$parent" ] || mkdir -p "$parent"
  if [ "$(stat -f -c %T "$parent" 2>/dev/null)" != "btrfs" ]; then
    mkdir -p "$dir"
    return 0
  fi
  if [ -d "$dir" ] || [ -e "$dir" ]; then
    if btrfs subvolume show "$dir" &>/dev/null; then
      echo "[SKIP] $dir は既に Btrfs サブボリュームです"
      return 0
    fi
    if [ -d "$dir" ] && [ -z "$(ls -A "$dir" 2>/dev/null)" ]; then
      echo "空ディレクトリ $dir をサブボリュームに置き換えます..."
      rmdir "$dir"
    else
      echo "[WARN] $dir は空でないためサブボリューム化をスキップします"
      return 0
    fi
  fi
  echo "Btrfs サブボリューム $dir を作成します..."
  btrfs subvolume create "$dir"
}
ensure_btrfs_subvolume "$INCUS_POOL_DIR" || true
ensure_btrfs_subvolume "$LXD_DATA_DIR" || true

# 旧 /opt 配置にデータが残っていて新置き場が空なら移行する (後方互換)
for pair in "$LEGACY_INCUS_POOL_DIR:$INCUS_POOL_DIR" "$LEGACY_LXD_DATA_DIR:$LXD_DATA_DIR"; do
  legacy="${pair%%:*}"
  target="${pair##*:}"
  if [ -d "$legacy" ] && [ -d "$target" ] && [ -z "$(ls -A "$target" 2>/dev/null)" ]; then
    echo "旧 $legacy のデータを $target へ移行します..."
    cp -a "$legacy"/. "$target"/ || true
  fi
done

# --- 共有データディレクトリ作成と権限設定 ---
if [ ! -d "$LXD_DATA_DIR" ]; then
  echo "$LXD_DATA_DIR ディレクトリを作成します..."
  mkdir -p "$LXD_DATA_DIR"
fi

# raw.idmap "both 1000 1000" はコンテナ内 UID/GID 1000 をシフトせずホストにそのまま通す設定。
# ユーザー名の存在有無に依存せず、数値UID/GIDで直接 chown することで確実に権限を合わせる。
echo "$LXD_DATA_DIR の権限を UID/GID 1000 に設定します..."
chown -R 1000:1000 "$LXD_DATA_DIR"
chmod -R 775 "$LXD_DATA_DIR"
CTN_DATA_DIR="${CTN_DATA_DIR:-$TARGET_HOME/workspace/ctndata}"
if [ ! -d "$CTN_DATA_DIR" ]; then
  echo "$CTN_DATA_DIR ディレクトリを作成します..."
  mkdir -p "$CTN_DATA_DIR"
fi
echo "$CTN_DATA_DIR の権限を UID/GID 1000 に設定します..."
chown -R 1000:1000 "$CTN_DATA_DIR"
chmod -R 775 "$CTN_DATA_DIR"

# --- ソースを配置 ---
if [ -n "$LOCAL_SRC" ]; then
  echo "同梱ソースをコピー中..."
  [ -f "$LOCAL_SRC/server.js" ] || { echo "ERROR: 同梱ソースが見つかりません: $LOCAL_SRC" >&2; exit 1; }
  mkdir -p "$INSTALL_DIR"
  cp -a "$LOCAL_SRC/." "$INSTALL_DIR/"
  echo "同梱ソースのコピーが完了しました"
else
  echo "GitHub からソースを取得中..."
  echo "  URL: ${REPO_URL}/archive/refs/heads/${GIT_BRANCH}.tar.gz"
  TMP_TAR="$(mktemp)"
  curl -fsSL -o "$TMP_TAR" "${REPO_URL}/archive/refs/heads/${GIT_BRANCH}.tar.gz"
  # 展開前に正規のアプリ内容か検証する
  # (リポジトリ未push時などの不完全な tarball による破壊を防ぐ)。
  if ! tar -tzf "$TMP_TAR" | grep -q "server.js"; then
    echo "ERROR: tarball に server.js が含まれていません。"
    echo "リポジトリ (${REPO_URL}) の push 状態を確認してください。"
    rm -f "$TMP_TAR"
    exit 1
  fi
  mkdir -p "$INSTALL_DIR"
  tar -xzf "$TMP_TAR" --strip-components=1 -C "$INSTALL_DIR"
  rm -f "$TMP_TAR"
  echo "GitHub からの取得が完了しました"
fi

# --- 取得ファイルの確認 ---
for f in server.js package.json public/index.html incus-setup.sh; do
  if [ ! -f "$INSTALL_DIR/$f" ]; then
    echo "ERROR: $INSTALL_DIR/$f が取得できませんでした。リポジトリの公開状態を確認してください。"
    exit 1
  fi
done
echo "ソースファイルの確認 OK"

# --- Incus セットアップ（冪等。未導入なら導入、未初期化なら初期化し、
#     ストレージプールと default プロファイルの root ディスクを必ず保証する）---
# OS 判別 (apt / pacman) は incus-setup.sh 側で行う (snap 不使用)。
echo "Incus セットアップを実行します..."
bash "$INSTALL_DIR/incus-setup.sh"
command -v incus &>/dev/null || { echo "ERROR: Incus のセットアップに失敗しました (incus コマンドが見つかりません)"; exit 1; }
echo "Incus: $(incus version 2>/dev/null || incus --version)"

# --- npm パッケージ (WebSocket + PTY) ---
echo "npm パッケージをインストール中..."
cd "$INSTALL_DIR"
npm install
# npm 12+ では install scripts がデフォルトでブロックされるため、
# node-pty (ターミナル用ネイティブモジュール) を明示的に承認してビルドする。
# 承認状態は package.json の allowScripts に保存される。
# (古い npm では install-scripts コマンドが無いため失敗しても無視する)
npm install-scripts approve node-pty 2>/dev/null || true
npm rebuild node-pty 2>/dev/null || npm install --build-from-source node-pty 2>/dev/null || true
if [ ! -f "$INSTALL_DIR/node_modules/node-pty/build/Release/pty.node" ]; then
  echo "ERROR: node-pty のネイティブビルドに失敗しました。"
  echo "Ubuntu の場合: build-essential / python3 が導入されているか確認してください。"
  echo "Arch 系の場合: base-devel / python3 が導入されているか確認してください。"
  echo "手動ビルド: cd ${INSTALL_DIR} && npm install-scripts approve node-pty && npm rebuild node-pty"
  exit 1
fi
echo "npm パッケージ インストール完了 (node-pty ビルド確認 OK)"

# --- systemd ---
# Arch 系 (CachyOS 等) / Debian 系 (apt) は incus が socket activation のため
# After に incus.socket を含める。
Incus_AFTER="network-online.target incus.socket incus.service"
SERVICE_FILE="/etc/systemd/system/easy-incus.service"
if [ -w /etc/systemd/system ] 2>/dev/null || [ "$(id -u)" -eq 0 ]; then
  cat > "$SERVICE_FILE" << SVCEOF
[Unit]
Description=Easy Incus UI
After=${Incus_AFTER}

[Service]
Type=simple
ExecStart=${NODE_PATH} ${INSTALL_DIR}/server.js
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
SVCEOF
  systemctl daemon-reload
  systemctl enable easy-incus
  systemctl restart easy-incus
  echo "Systemd サービスをインストールし起動しました"
else
  echo ""
  echo "NOTE: root 権限がないため systemd サービスを作成できません。"
  echo "手動起動: setsid ${NODE_PATH} ${INSTALL_DIR}/server.js </dev/null > /tmp/easy-incus.log 2>&1 &"
fi

# --- Tailscale Serve (debian-UI 経由では不要なためスキップ可) ---
TAILSCALE_PORT=$PORT
TAILSCALE_DOMAIN=""
if [ "$SKIP_SERVE" = "1" ]; then
  echo ""
  echo "debian-UI の /easyincus/ プロキシ経由で利用するため別ポートは公開しません。"
else
  # Serve 登録の失敗 (未ログイン等) でインストール全体を失敗扱いにしない。
  # サービス本体は既に起動しているため、Serve だけ後から手動登録できる。
  echo ""
  echo "Tailscale Serve を設定中..."
  # 冪等性確保のため一旦offにしてから再登録（tailscale serve reset は使わない）
  tailscale serve --https="${TAILSCALE_PORT}" off >/dev/null 2>&1 || true
  if tailscale serve --bg --https="${TAILSCALE_PORT}" "http://127.0.0.1:${PORT}"; then
    echo "Tailscale Serve を登録しました"
  else
    echo "WARNING: Tailscale Serve の登録に失敗しました (未ログインの可能性があります)。"
    echo "         'tailscale up' でログイン後、以下で手動登録してください:"
    echo "           tailscale serve --bg --https=${TAILSCALE_PORT} http://127.0.0.1:${PORT}"
  fi

  if command -v jq &>/dev/null; then
    TAILSCALE_DOMAIN=$(tailscale status --json | jq -r '.Self.DNSName' | sed 's/\.$//')
  else
    TAILSCALE_DOMAIN=$(tailscale status --json | python3 -c "import json,sys;print(json.load(sys.stdin)['Self']['DNSName'].rstrip('.'))" 2>/dev/null || echo "")
  fi

  if [ -n "$TAILSCALE_DOMAIN" ]; then
    echo "Tailscale Serve 設定完了: https://${TAILSCALE_DOMAIN}:${TAILSCALE_PORT}"
  else
    echo "WARNING: Tailscale ドメインの取得に失敗しました。'tailscale serve status' で確認してください。"
  fi
fi

echo ""
echo "=== インストール完了 ==="
echo "  Node:  ${NODE_PATH} ($(${NODE_PATH} -v))"
if [ "$SKIP_SERVE" = "1" ]; then
  echo "  URL:   debian-UI の EasyIncus メニュー (/easyincus/ プロキシ) から利用してください"
elif [ -n "$TAILSCALE_DOMAIN" ]; then
  echo "  URL:   https://${TAILSCALE_DOMAIN}:${TAILSCALE_PORT}  (Tailnet内のみ)"
else
  echo "  URL:   tailscale serve status で確認してください"
fi
echo "  Dir:   ${INSTALL_DIR}"

# --- 起動確認 (応答が無ければ原因切り分けの手がかりを表示) ---
echo ""
echo "起動を確認中..."
# サービス再起動直後は待ち受け開始まで数秒かかるため、少し待って再試行する
# (即時チェックだと正常起動でも WARNING になる)
START_OK=false
for _ in $(seq 1 15); do
  if systemctl is-active --quiet easy-incus 2>/dev/null \
    && curl -fsSL -m 5 "http://127.0.0.1:${PORT}/api/instances" >/dev/null 2>&1; then
    START_OK=true
    break
  fi
  sleep 1
done
if [ "$START_OK" = true ]; then
  echo "起動確認 OK: http://127.0.0.1:${PORT} が応答しました"
else
  echo "WARNING: easy-incus サービスが応答しません。以下で原因を確認してください:"
  echo "  systemctl status easy-incus"
  echo "  journalctl -u easy-incus -n 50"
  echo "  incus info / incus list (Incus デーモンの状態)"
fi
echo ""
