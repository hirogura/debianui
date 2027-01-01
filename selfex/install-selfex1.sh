#!/usr/bin/env bash
# =============================================================================
#  selfEx v2.2.8 セットアップスクリプト（GitHub版）
#  - https://github.com/hirogura/selfex からクローン
#  - workspace 配下の selfex/selfex-main に配置、/ をブラウズ対象
#  - ポート 3362 / systemd サービス / Tailscale Serve 対応（Tailnet内のみHTTPS公開）
# =============================================================================
set -euo pipefail

# ── 固定設定 ──────────────────────────────────────────────────────────────────
# debian-UI に同梱されたソースから導入する場合は SELFEX_LOCAL_SRC にそのディレクトリを指定する。
LOCAL_SRC="${SELFEX_LOCAL_SRC:-}"
# debian-UI の /selfex/ プロキシ経由で使うため、別ポート (3362) の公開は不要。
SKIP_SERVE="${SELFEX_SKIP_SERVE:-0}"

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
INSTALL_DIR="$TARGET_HOME/workspace/selfex/selfex-main"
BROWSE_ROOT="/"
PORT=3362
OO_PORT=3322
SERVICE_NAME="selfex"
REPO_URL="https://github.com/hirogura/selfex.git"

# ── 色付きログ ─────────────────────────────────────────────────────────────────
info()  { echo -e "\033[1;34m[INFO]\033[0m  $*"; }
ok()    { echo -e "\033[1;32m[ OK ]\033[0m  $*"; }
warn()  { echo -e "\033[1;33m[WARN]\033[0m  $*"; }
die()   { echo -e "\033[1;31m[ERR ]\033[0m  $*" >&2; exit 1; }


# ---- Rust バイナリ取得 ----
# GitHub Releases の musl 静的バイナリを優先取得し (sha256 検証付き)、
# 取得できない場合のみ同梱ソースから cargo build (musl 静的リンク) に
# フォールバックする。Node / npm / node-pty は不要。
# 取得タグは現在の debian-UI バージョンに対応するタグを先に試し、無ければ
# latest を試す。DEBIANUI_RELEASE_REPO / DEBIANUI_RELEASE_TAG で取得先を
# 上書きでき、上書き時はそのタグのみ試す (sync スクリプト側と揃えた環境変数)。
DEBIANUI_VERSION="v7.4.0"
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

# ── OS 判別（Debian 系 / Arch 系 = CachyOS 含む） ──────────────────────────────
OS_ID=""; OS_LIKE=""
if [ -f /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  OS_ID="${ID:-}"; OS_LIKE="${ID_LIKE:-}"
fi
IS_ARCH=0
case " ${OS_ID} ${OS_LIKE} " in
  *" cachyos "*|*" arch "*) IS_ARCH=1 ;;
esac
if [ "${IS_ARCH}" -eq 0 ] && command -v pacman >/dev/null 2>&1; then IS_ARCH=1; fi
if [ "${IS_ARCH}" -eq 1 ]; then
  info "Arch 系 OS を検出 (ID=${OS_ID:-unknown})。pacman を使用します"
else
  info "Debian 系 OS として処理します (ID=${OS_ID:-unknown})"
fi

# ── 必須コマンドの自動インストール（git / rsync / curl / python3） ─────────────
# サーバーは Rust バイナリ (musl 静的リンク) のため Node / npm / ビルドツールは不要。
ensure_deps() {
  local need=0
  command -v git >/dev/null 2>&1 || need=1
  command -v rsync >/dev/null 2>&1 || need=1
  command -v curl >/dev/null 2>&1 || need=1
  command -v python3 >/dev/null 2>&1 || need=1
  if [ "${need}" -eq 0 ]; then return 0; fi
  info "不足している必須コマンドをインストールします..."
  if [ "${IS_ARCH}" -eq 1 ]; then
    pacman -Sy --needed --noconfirm git rsync curl python
  else
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq git rsync curl python3
  fi
}

# ── 前提チェック ───────────────────────────────────────────────────────────────
info "前提確認..."
ensure_deps
command -v git >/dev/null 2>&1 || die "git が見つかりません"
ok "前提 OK (git 利用可、サーバーは Rust バイナリ)"

# ── OnlyOffice について ───────────────────────────────────────────────────────
# selfEx のインストール時には OnlyOffice をインストールしない
install_oo="n"

# ── ディレクトリ作成 ──────────────────────────────────────────────────────────
info "ディレクトリ作成..."
mkdir -p "${INSTALL_DIR}"
if [ "${BROWSE_ROOT}" != "/" ]; then
  mkdir -p "${BROWSE_ROOT}"
fi
ok "ディレクトリ作成完了"

# ── ソース配置 (同梱ソースのコピー、または GitHub からクローン) ─────────────────
if [ -n "$LOCAL_SRC" ]; then
  info "同梱ソースをコピー中..."
  [ -f "$LOCAL_SRC/server/server.js.template" ] || die "同梱ソースが見つかりません: $LOCAL_SRC"
  rsync -a --exclude 'rust/target' --exclude 'server/node_modules' --exclude 'server/server.js' --exclude 'selfex' "$LOCAL_SRC/" "$INSTALL_DIR/"
  ok "同梱ソースのコピー完了"
else
  info "GitHub からクローン中..."
  TMP_CLONE="/tmp/selfex-clone-$$"
  git clone --depth 1 "${REPO_URL}" "${TMP_CLONE}"
  rm -rf "${TMP_CLONE}/server/node_modules"
  rsync -a --exclude 'rust/target' --exclude 'server/node_modules' "${TMP_CLONE}/" "${INSTALL_DIR}/"
  rm -rf "${TMP_CLONE}"
  ok "クローン完了"
fi

# ── OnlyOffice シークレット生成 ───────────────────────────────────────────────
OO_SECRET=$(python3 -c "import secrets; print(secrets.token_hex(32))")

# ── 設定を反映 (server.js.template から生成) ──────────────
# 注意: server.js はシークレットを含むためリポジトリに含めない
#       (.gitignore で追跡除外)。テンプレートから生成する。
#       フロントの ROOT_PREFIX は /api/config から取得するため app.js の書き換えは不要。
info "設定を反映..."
cp -f "${INSTALL_DIR}/server/server.js.template" "${INSTALL_DIR}/server/server.js"
sed -i "s,__PORT__,${PORT},g" "${INSTALL_DIR}/server/server.js"
sed -i "s,__ROOT_DIR__,${BROWSE_ROOT},g" "${INSTALL_DIR}/server/server.js"
sed -i "s,__OO_PORT__,${OO_PORT},g" "${INSTALL_DIR}/server/server.js"
sed -i "s,__OO_SECRET__,${OO_SECRET},g" "${INSTALL_DIR}/server/server.js"
chmod 0600 "${INSTALL_DIR}/server/server.js"
ok "設定反映完了"

# ── OnlyOffice セットアップ ──────────────────────────────────────────────────
info "OnlyOffice はインストールしません"

# ── Rust バイナリ取得 (Release 優先、無ければ cargo build) ─────────────────────
fetch_rust_binary "selfex-x86_64-unknown-linux-musl" "${INSTALL_DIR}/selfex" "${INSTALL_DIR}/rust" "selfex" \
  || die "Rustバイナリの取得に失敗しました"
ok "Rustバイナリ配置完了: ${INSTALL_DIR}/selfex"

# ── systemd サービス作成 ─────────────────────────────────────────────────────
info "systemd サービスを作成 (Rustバイナリ)..."
cat > "/etc/systemd/system/${SERVICE_NAME}.service" << SVCEOF
[Unit]
Description=selfEx File Manager
After=network.target

[Service]
Type=simple
WorkingDirectory=${INSTALL_DIR}
ExecStart=${INSTALL_DIR}/selfex
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
SVCEOF
ok "サービスファイル作成完了"

# ── 古いプロセスを停止 ─────────────────────────────────────────────────────────
if systemctl is-active --quiet "${SERVICE_NAME}" 2>/dev/null; then
  info "既存の ${SERVICE_NAME} サービスを停止中..."
  systemctl stop "${SERVICE_NAME}"
  systemctl kill "${SERVICE_NAME}" 2>/dev/null || true
fi
# ポートを占有している全プロセスを強制停止
# 注意: パターンは自分自身 (bash -c "$(curl...)") にマッチしないように
# [.] の文字クラスで自己マッチを回避する
pkill -f "node server[.]js|selfex-main/selfex" 2>/dev/null || true
sleep 2

# ── サービス起動 ─────────────────────────────────────────────────────────────
info "サービスを有効化・起動..."
systemctl daemon-reload
systemctl enable "${SERVICE_NAME}" 2>/dev/null || true
systemctl restart "${SERVICE_NAME}"
sleep 2

if systemctl is-active --quiet "${SERVICE_NAME}"; then
  ok "サービス起動完了"
else
  warn "サービスの起動に失敗しました。詳細を確認中..."
  journalctl -u "${SERVICE_NAME}" --no-pager -n 20 2>/dev/null || true
  die "サービスの起動に失敗しました（上記のログを参照）"
fi

# ── Tailscale Serve 設定 (debian-UI 経由では不要なためスキップ可) ────────────────
if [ "$SKIP_SERVE" = "1" ]; then
  info "debian-UI の /selfex/ プロキシ経由で利用するため別ポートは公開しません。"
elif command -v tailscale >/dev/null 2>&1; then
  EXISTING_SERVE=$(tailscale serve status 2>/dev/null || true)
  if echo "${EXISTING_SERVE}" | grep -q ":${PORT}"; then
    warn "ポート ${PORT} はすでに Tailscale Serve に登録されています。スキップします。"
  else
    info "Tailscale Serve にポート ${PORT} を追加..."
    tailscale serve --bg --https="${PORT}" "http://127.0.0.1:${PORT}"
    ok "selfEx の Tailscale Serve 設定追加完了"
  fi
fi

# ── Tailscale 情報取得 ────────────────────────────────────────────────────────
TS_HOSTNAME=""
if command -v tailscale >/dev/null 2>&1 && tailscale status >/dev/null 2>&1; then
  TS_HOSTNAME=$(tailscale status --json 2>/dev/null | python3 -c "import sys,json; print(json.load(sys.stdin)['Self']['DNSName'].rstrip('.'))" 2>/dev/null || true)
fi

# ── 完了サマリー ──────────────────────────────────────────────────────────────
echo ""
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
ok "selfEx v2.2.8 セットアップ完了！"
echo ""
if [ "$SKIP_SERVE" = "1" ]; then
  echo "  selfEx : debian-UI の右ペイン (selfEx タブ) から利用"
elif [ -n "${TS_HOSTNAME}" ]; then
  echo "  selfEx : https://${TS_HOSTNAME}:${PORT}"
else
  warn "Tailscale Serve の設定情報を取得できませんでした（tailscale未起動の可能性があります）"
  echo "  selfEx : http://$(hostname -I 2>/dev/null | awk '{print $1}' || echo 'localhost'):${PORT}  (ローカルアクセスのみ)"
fi
echo ""
echo "  インストール先: ${INSTALL_DIR}"
echo "  ブラウズ対象  : ${BROWSE_ROOT}"
echo "  ポート        : ${PORT}"
echo "  サービス      : systemctl status ${SERVICE_NAME}"
echo ""
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
