#!/usr/bin/env bash
# =============================================================================
# install-selfrdp-serv.sh
#   debian-UI に同梱された SelfRDP ソースを debian-UI 内蔵用に
#   Debian (apt) へ導入する (外部リポジトリから取得しない)。
#
#   - 接続先はこの PC (127.0.0.1:3389) 固定
#   - Devolutions Gateway は 7171、SelfRDP 制御 API は 7172 のループバックのみ
#   - Tailscale Serve の公開ポートは作らない。WASM 配信と Gateway 中継は
#     debian-UI (3355) が行うため、ブラウザから見えるポートは 3355 のまま
#
#   実行場所: debian-UI を稼働させている PC (root)
#   使い方:   sudo bash ~/workspace/debianui/debianui-main/install-selfrdp-debian.sh
# =============================================================================
set -Eeuo pipefail

# インストール先とデータ置き場はプライマリユーザーの workspace 配下に統一する。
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
SR_DIR="$TARGET_HOME/workspace/selfrdp/selfrdp-main"
SR_SRC="$TARGET_HOME/workspace/debianui/debianui-main/selfrdp"
SR_DATA_DIR="$TARGET_HOME/workspace/selfrdp/selfrdp-data"
DGW_CFG_DIR="/etc/devolutions-gateway"
DGW_PORT="7171"
SR_API_PORT="7172"
SR_VERSION="v.0.9.0"

log()  { printf '\033[1;34m[selfRDP]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[warn]\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31m[error]\033[0m %s\n' "$*" >&2; exit 1; }
trap 'die "行 $LINENO で失敗しました"' ERR

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  sed -n '2,/^set -Eeuo pipefail$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
  exit 0
fi

[[ $EUID -eq 0 ]] || die "root で実行してください"
command -v apt-get >/dev/null 2>&1 || die "apt-get が使えません (Debian 用のスクリプトです)"

# 中断した apt が残したロックを除去 (setup.sh と同じ対策)
remove_stale_apt_lock() {
  if (command -v fuser >/dev/null 2>&1 && fuser /var/lib/dpkg/lock-frontend >/dev/null 2>&1) \
     || pgrep -x apt >/dev/null 2>&1 || pgrep -x dpkg >/dev/null 2>&1; then
    die "apt / dpkg が実行中です。完了後に再実行してください"
  fi
  rm -f /var/lib/dpkg/lock /var/lib/dpkg/lock-frontend /var/cache/apt/archives/lock
  dpkg --configure -a >/dev/null 2>&1 || true
}
remove_stale_apt_lock

# ---------------------------------------------------------------- 依存パッケージ
log "依存パッケージを確認します"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
MISSING=()
for pkg in git curl ca-certificates jq openssl python3 python3-jwt; do
  dpkg -s "$pkg" >/dev/null 2>&1 || MISSING+=("$pkg")
done
if (( ${#MISSING[@]} > 0 )); then
  log "apt で導入します: ${MISSING[*]}"
  apt-get install -y -qq "${MISSING[@]}"
fi

# SelfRDP 本体 (IronRDP WASM アセット / 制御 API) は同梱ソースから配置する
log "SelfRDP $SR_VERSION を $SR_DIR に配置します (同梱ソース: $SR_SRC)"
[[ -f "$SR_SRC/selfrdp-control.py" ]] || die "同梱ソースが見つかりません: $SR_SRC"
mkdir -p "$SR_DIR"
cp -a "$SR_SRC/." "$SR_DIR/"
for f in selfrdp-control.py iron-assets/index.html iron-assets/pkg/ironrdp_web.js iron-assets/pkg/ironrdp_web_bg.wasm; do
  [[ -f "$SR_DIR/$f" ]] || die "$SR_DIR/$f が見つかりません"
done
chmod 0755 "$SR_DIR/selfrdp-control.py"

# ---------------------------------------------- Devolutions Gateway (RDP 中継)
log "Devolutions Gateway を導入します"
arch="$(dpkg --print-architecture)"
case "$arch" in
  amd64)   arch_pat="x64|amd64" ;;
  arm64)   arch_pat="arm64|aarch64" ;;
  *)       die "未対応のアーキテクチャです: $arch" ;;
esac

dgw_url="$(curl -fsSL https://api.github.com/repos/Devolutions/devolutions-gateway/releases/latest \
  | jq -r --arg a "$arch_pat" \
    '[.assets[] | select(.name | test("^devolutions-gateway[-_].*[-_](" + $a + ")\\.deb$"))][0].browser_download_url')"
[[ -n "$dgw_url" && "$dgw_url" != "null" ]] || die "$arch 用の Gateway .deb が見つかりません"

curl -fsSL "$dgw_url" -o /tmp/selfrdp-gateway.deb
apt-get install -y -qq /tmp/selfrdp-gateway.deb
rm -f /tmp/selfrdp-gateway.deb

dgw_bin="$(command -v devolutions-gateway || true)"
[[ -n "$dgw_bin" ]] || die "devolutions-gateway の実行ファイルが見つかりません"

# 公開用の Web UI は使わない。ASSOCIATION トークンの検証鍵だけを共有する。
mkdir -p "$DGW_CFG_DIR"
if [[ ! -s "$DGW_CFG_DIR/provisioner.key" ]]; then
  openssl genrsa -out "$DGW_CFG_DIR/provisioner.key" 2048 2>/dev/null
  openssl rsa -in "$DGW_CFG_DIR/provisioner.key" -pubout -out "$DGW_CFG_DIR/provisioner.pem" 2>/dev/null
fi
chmod 600 "$DGW_CFG_DIR/provisioner.key"

tmp="$(mktemp)"
jq -n \
  --arg int "http://127.0.0.1:$DGW_PORT" \
  --arg key "$DGW_CFG_DIR/provisioner.key" \
  --arg pem "$DGW_CFG_DIR/provisioner.pem" \
  '{
    Hostname: "localhost",
    ProvisionerPublicKeyFile: $pem,
    ProvisionerPrivateKeyFile: $key,
    Listeners: [{ InternalUrl: $int, ExternalUrl: $int }],
    WebApp: { Enabled: false, Authentication: "None" }
  }' > "$tmp"
install -m 0640 "$tmp" "$DGW_CFG_DIR/gateway.json"
rm -f "$tmp"

cat > /etc/systemd/system/devolutions-gateway.service <<EOF
[Unit]
Description=Devolutions Gateway for debian-UI Remote Desktop
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$dgw_bin --service
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

# ---------------------------------------------------- SelfRDP 制御 API / 接続先データ
log "SelfRDP の制御 API と接続先データを設定します"
install -d -m 0700 "$SR_DATA_DIR"
if [[ ! -f "$SR_DATA_DIR/profiles.json" && -f /opt/selfrdp-data/profiles.json ]]; then
  log "旧 /opt/selfrdp-data のプロファイルを移行します"
  cp -a /opt/selfrdp-data/profiles.json "$SR_DATA_DIR/profiles.json"
  chmod 0600 "$SR_DATA_DIR/profiles.json"
fi
if [[ ! -f "$SR_DATA_DIR/profiles.json" ]]; then
  printf '{"profiles":[]}\n' > "$SR_DATA_DIR/profiles.json"
  chmod 0600 "$SR_DATA_DIR/profiles.json"
fi

cat > /etc/systemd/system/selfrdp.service <<EOF
[Unit]
Description=SelfRDP Control Service ($SR_VERSION / debian-UI built-in)
After=network-online.target devolutions-gateway.service
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$SR_DIR
Environment=SELFRDP_API_PORT=$SR_API_PORT
Environment=SELFRDP_DATA_DIR=$SR_DATA_DIR
ExecStart=/usr/bin/python3 $SR_DIR/selfrdp-control.py
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now devolutions-gateway.service
systemctl restart devolutions-gateway.service
systemctl enable --now selfrdp.service

for _ in $(seq 1 20); do
  curl -fsS "http://127.0.0.1:$SR_API_PORT/api/status" >/dev/null 2>&1 && break
  sleep 1
done

cat <<EOF

==================== SelfRDP $SR_VERSION (debian-UI 内蔵) 完了 ====================
  利用方法   : debian-UI サイドバーの「リモート操作」
  接続先     : この PC (127.0.0.1:3389) 固定
  公開ポート : なし (debian-UI の 3355 経由のみ。tailscale serve は未変更)
  内部ポート : Gateway $DGW_PORT / 制御 API $SR_API_PORT (どちらも loopback のみ)

  RDP サーバー (krdp など) がこの PC で待受していないと接続できません。
  ログ確認   : journalctl -u devolutions-gateway -u selfrdp -f
===============================================================================
EOF