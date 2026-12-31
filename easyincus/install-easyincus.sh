#!/bin/bash
# ============================================================
# Easy Incus UI Installer (Debian / Ubuntu / CachyOS・Arch Linux 対応)
#
# /etc/os-release の ID / ID_LIKE で OS を判別し、パッケージ導入方法を
# 切り替える。
#   - Arch 系 (CachyOS 等): pacman で依存パッケージ (curl git python3
#     pciutils usbutils jq tailscale incus dkms btrfs-progs) と
#     カーネルヘッダを導入。Incus は pacman 版 (snap 不使用) のため
#     incus.socket / incus.service 前提の systemd ユニットを生成する。
#   - Debian / Ubuntu 系: apt-get で curl / python3 / jq / pciutils を導入。
#     Incus 本体は incus-setup.sh が判別する (Debian/Ubuntu: apt 版 / Arch: pacman 版)。
#   - サーバーは Rust バイナリ (musl 静的リンク)。GitHub Releases から
#     取得し (sha256 検証付き)、無ければ cargo build にフォールバックする。
#     Node / npm 不要。
# 共通:
#   - Btrfs 環境では /opt/incus-pool・/opt/lxd-data を事前に独立サブボリューム
#     として作成 (snapper のシステムスナップショットから除外するため。
#     非Btrfs 環境や空でない既存ディレクトリでは通常ディレクトリのまま)。
#   - tarball の正当性検証を行う。apps.json / dtv.json は保持する。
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

# ---- Rust バイナリ取得 ----
# GitHub Releases の musl 静的バイナリを優先取得し (sha256 検証付き)、
# 取得できない場合のみ同梱ソースから cargo build (musl 静的リンク) に
# フォールバックする。Node / npm / node-pty は不要。
# 取得タグは現在の debian-UI バージョンに対応するタグを先に試し、無ければ
# latest を試す。DEBIANUI_RELEASE_REPO / DEBIANUI_RELEASE_TAG で取得先を
# 上書きでき、上書き時はそのタグのみ試す (sync スクリプト側と揃えた環境変数)。
DEBIANUI_VERSION="v7.3.0"
RELEASE_REPO="${DEBIANUI_RELEASE_REPO:-hirogura/debianui}"
RELEASE_TAG="${DEBIANUI_RELEASE_TAG:-}"
maybe_sudo() {
  if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi
}
download_file() {
  local url="$1" out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --connect-timeout 15 -o "$out" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$out" "$url"
  else
    echo "curl / wget が見つかりません。" >&2
    return 1
  fi
}
# 指定タグ (latest 可) の Release アセットを取得し、sha256 を検証して配置する。
# 取得失敗・検証失敗の場合はそのバイナリを使わず 1 を返す。
try_release_binary() {
  local tag="$1" asset="$2" dest="$3"
  local base tmpdir expected actual
  if [ "$tag" = "latest" ]; then
    base="https://github.com/${RELEASE_REPO}/releases/latest/download"
  else
    base="https://github.com/${RELEASE_REPO}/releases/download/${tag}"
  fi
  tmpdir=$(mktemp -d) || return 1
  printf '[install] Rustバイナリを取得中: %s/%s\n' "$base" "$asset"
  if ! download_file "${base}/${asset}" "$tmpdir/$asset" || [ ! -s "$tmpdir/$asset" ]; then
    printf '[install] Releaseバイナリを取得できませんでした (%s)。\n' "$tag" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! download_file "${base}/${asset}.sha256" "$tmpdir/${asset}.sha256" || [ ! -s "$tmpdir/${asset}.sha256" ]; then
    printf '[install] sha256 ファイルを取得できませんでした (%s)。このバイナリは使いません。\n' "$tag" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  expected=$(awk 'NR == 1 { print tolower($1) }' "$tmpdir/${asset}.sha256") || expected=""
  if ! printf '%s' "$expected" | grep -Eq '^[0-9a-f]{64}$'; then
    printf '[install] sha256 ファイルの形式が不正です (%s)。このバイナリは使いません。\n' "$tag" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! command -v sha256sum >/dev/null 2>&1; then
    printf '[install] sha256sum が見つからないため検証できません。このバイナリは使いません。\n' >&2
    rm -rf "$tmpdir"
    return 1
  fi
  actual=$(sha256sum "$tmpdir/$asset" | awk '{ print tolower($1) }') || actual=""
  if [ "$actual" != "$expected" ]; then
    printf '[install] sha256 が一致しません (%s)。このバイナリは使いません。\n' "$tag" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! maybe_sudo install -m 0755 "$tmpdir/$asset" "$dest"; then
    printf '[install] Releaseバイナリの配置に失敗しました: %s\n' "$dest" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  rm -rf "$tmpdir"
  printf '[install] Releaseバイナリを配置しました (sha256 検証済み, %s): %s\n' "$tag" "$dest"
  return 0
}
fetch_rust_binary() {
  local asset="$1" dest="$2" rust_dir="$3" bin_name="$4"
  local tags=()
  if [ -n "$RELEASE_TAG" ]; then
    tags=("$RELEASE_TAG")
  else
    tags=("$DEBIANUI_VERSION" "latest")
  fi
  local tag
  for tag in "${tags[@]}"; do
    if try_release_binary "$tag" "$asset" "$dest"; then
      return 0
    fi
  done
  printf '[install] Releaseバイナリを取得できなかったため、cargo build にフォールバックします\n'
  [ -f "$rust_dir/Cargo.toml" ] || { echo "ERROR: Rustソースが見つかりません: $rust_dir" >&2; return 1; }
  export PATH="$TARGET_HOME/.cargo/bin:$HOME/.cargo/bin:$PATH"
  if ! command -v cargo >/dev/null 2>&1; then
    printf '[install] cargo が無いため rustup をインストールします\n'
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  if ! command -v musl-gcc >/dev/null 2>&1; then
    printf '[install] musl-gcc をインストールします\n'
    if command -v apt-get >/dev/null 2>&1; then
      maybe_sudo apt-get install -y musl-tools
    elif command -v pacman >/dev/null 2>&1; then
      maybe_sudo pacman -S --needed --noconfirm musl
    fi
  fi
  command -v musl-gcc >/dev/null 2>&1 || { echo "ERROR: musl-gcc が必要です (apt-get install musl-tools / pacman -S musl)" >&2; return 1; }
  if [ "$(id -u)" -eq 0 ] && [ -n "${PRIMARY_USER:-}" ] && [ "$PRIMARY_USER" != "root" ] && [ -x "$TARGET_HOME/.cargo/bin/cargo" ]; then
    runuser -u "$PRIMARY_USER" -- env HOME="$TARGET_HOME" PATH="$TARGET_HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" bash -c "cd '$rust_dir' && (rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true) && cargo build --release --target x86_64-unknown-linux-musl" || return 1
  else
    (cd "$rust_dir" && (rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true) && cargo build --release --target x86_64-unknown-linux-musl) || return 1
  fi
  maybe_sudo install -m 0755 "$rust_dir/target/x86_64-unknown-linux-musl/release/$bin_name" "$dest"
}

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
  # incus 本体 / GPU・チューナー検出用 / Tailscale を一括導入。
  echo "依存パッケージを確認・インストール中 (pacman)..."
  pacman -Sy --needed --noconfirm \
    curl git python3 \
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

else
  # ------------------------------------------------------------
  # Ubuntu / Debian 系: apt-get で導入 (従来どおり)
  # ------------------------------------------------------------
  # --- curl (GitHubからの取得に必要) ---
  if ! command -v curl &>/dev/null; then
    echo "curl をインストールします..."
    apt-get install -y curl
  fi

  # --- 基本パッケージ (curl は上で導入済み) ---
  for pkg_cmd in python3 jq; do
    if ! command -v "$pkg_cmd" &>/dev/null; then
      echo "$pkg_cmd をインストールします..."
      apt-get install -y "$pkg_cmd"
    fi
  done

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
if pgrep -f "easy-incus/server.js|easyincus-main/easy-incus" &>/dev/null; then
  echo "既存の Easy Incus を停止します..."
  pkill -f "easy-incus/server.js|easyincus-main/easy-incus" 2>/dev/null || true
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
  [ -f "$LOCAL_SRC/public/index.html" ] || { echo "ERROR: 同梱ソースが見つかりません: $LOCAL_SRC" >&2; exit 1; }
  mkdir -p "$INSTALL_DIR"
  tar -C "$LOCAL_SRC" --exclude=node_modules --exclude=rust/target --exclude=easy-incus --exclude=apps.json --exclude=dtv.json -cf - . | tar -C "$INSTALL_DIR" -xf -
  echo "同梱ソースのコピーが完了しました"
else
  echo "GitHub からソースを取得中..."
  echo "  URL: ${REPO_URL}/archive/refs/heads/${GIT_BRANCH}.tar.gz"
  TMP_TAR="$(mktemp)"
  curl -fsSL -o "$TMP_TAR" "${REPO_URL}/archive/refs/heads/${GIT_BRANCH}.tar.gz"
  # 展開前に正規のアプリ内容か検証する
  # (リポジトリ未push時などの不完全な tarball による破壊を防ぐ)。
  if ! tar -tzf "$TMP_TAR" | grep -q "public/index.html"; then
    echo "ERROR: tarball に public/index.html が含まれていません。"
    echo "リポジトリ (${REPO_URL}) の push 状態を確認してください。"
    rm -f "$TMP_TAR"
    exit 1
  fi
  mkdir -p "$INSTALL_DIR"
  # ランタイムデータ (apps.json / dtv.json) は tarball 側の内容で上書きしない
  PRESERVE_DIR="$(mktemp -d)"
  for f in apps.json dtv.json; do
    [ -f "$INSTALL_DIR/$f" ] && cp -a "$INSTALL_DIR/$f" "$PRESERVE_DIR/$f"
  done
  tar -xzf "$TMP_TAR" --strip-components=1 -C "$INSTALL_DIR"
  for f in apps.json dtv.json; do
    [ -f "$PRESERVE_DIR/$f" ] && cp -a "$PRESERVE_DIR/$f" "$INSTALL_DIR/$f"
  done
  rm -rf "$PRESERVE_DIR"
  rm -f "$TMP_TAR"
  echo "GitHub からの取得が完了しました"
fi

# --- 取得ファイルの確認 ---
for f in public/index.html incus-setup.sh; do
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

# --- Rust バイナリ取得 (Release 優先、無ければ cargo build) ---
fetch_rust_binary "easy-incus-x86_64-unknown-linux-musl" "$INSTALL_DIR/easy-incus" "$INSTALL_DIR/rust" "easy-incus" \
  || { echo "ERROR: Rustバイナリの取得に失敗しました"; exit 1; }
echo "Rustバイナリ配置完了: $INSTALL_DIR/easy-incus"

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
ExecStart=${INSTALL_DIR}/easy-incus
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
  echo "手動起動: setsid ${INSTALL_DIR}/easy-incus </dev/null > /tmp/easy-incus.log 2>&1 &"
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
echo "  Bin:   ${INSTALL_DIR}/easy-incus (Rust musl 静的バイナリ)"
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
