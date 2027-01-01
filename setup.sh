#!/bin/bash
# ============================================================
# debian-UI Setup Script for Debian Server
# ============================================================
# Usage: sudo bash setup.sh [--branch <name>] [--no-restart]
#
# Options:
#   --branch <name>   Install from the given branch (default: main)
#   --no-restart      Deploy files only; restart debian-UI manually
#
# This script:
# 1. Installs system dependencies
# 2. Sets up passwordless sudoers for the primary user
# 3. Clones from GitHub and deploys debian-UI to ~/workspace
# 4. Creates systemd service
# 5. Configures Tailscale serve (HTTPS)
# 6. Syncs bundled app sources to installed copies
# ============================================================

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

APP_NAME="debian-ui"
APP_PORT=3355
REPO_URL="https://github.com/hirogura/debianui.git"
BRANCH="main"
NO_RESTART=0

# インストール先はプライマリユーザーのホーム配下に統一する。
# sudo 経由でも uid 1000 (なければ SUDO_USER) のホームを解決する。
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
WORKSPACE_DIR="$TARGET_HOME/workspace/debianui"
APP_DIR="$WORKSPACE_DIR/debianui-main"     # git ワークスペース (コードのみ)
DATA_DIR="$WORKSPACE_DIR/debianui-data"    # 個人情報などはワークスペース外に保存

log() { echo -e "${GREEN}[✔]${NC} $1"; }
warn() { echo -e "${YELLOW}[!]${NC} $1"; }
err() { echo -e "${RED}[✘]${NC} $1"; exit 1; }
info() { echo -e "${CYAN}[i]${NC} $1"; }

# --- Parse arguments ---
while [[ $# -gt 0 ]]; do
  case "$1" in
    --branch)
      [[ $# -ge 2 ]] || err "--branch requires a value"
      BRANCH="$2"
      shift 2
      ;;
    --no-restart)
      NO_RESTART=1
      shift
      ;;
    *)
      err "Unknown option: $1"
      ;;
  esac
done

# --- Root check ---
if [[ $EUID -ne 0 ]]; then
  err "This script must be run as root (sudo bash setup.sh)"
fi

info "Installing debian-UI (Debian) from branch: ${BRANCH}"

# --- curl (Tailscale インストーラに必要。Debian 最小構成には無い場合がある) ---
if ! command -v curl &>/dev/null; then
  apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq curl ca-certificates \
    || err "curl / ca-certificates の導入に失敗しました"
fi

# --- Check Tailscale is installed ---
if ! command -v tailscale &>/dev/null; then
  warn "Tailscale is not installed. Installing now..."
  curl -fsSL https://tailscale.com/install.sh | sh
fi

# --- Check Tailscale is connected ---
if ! tailscale status &>/dev/null; then
  warn "Tailscale is not connected. Please run 'tailscale up' first."
  warn "After connecting, re-run this script."
  exit 1
fi

# --- System updates ---
log "Updating package lists..."
apt update -qq

# --- Install dependencies ---
log "Installing system dependencies..."
DEBIAN_FRONTEND=noninteractive apt install -y -qq python3 python3-pip python3-venv git curl ca-certificates gnupg wget ufw cron network-manager iw wpasupplicant

# --- Sudoers for primary user (terminal access without password) ---
if [[ -n "$PRIMARY_USER" ]]; then
  USER_SUDOERS="/etc/sudoers.d/${PRIMARY_USER}-nopasswd"
  log "Configuring sudoers for $PRIMARY_USER (terminal)..."
  cat > "$USER_SUDOERS" << EOF
# Allow $PRIMARY_USER to run management commands without password (terminal)
Defaults:$PRIMARY_USER env_keep += "DEBIAN_FRONTEND"
$PRIMARY_USER ALL=(ALL) NOPASSWD: /usr/bin/systemctl, \
    /usr/bin/apt, \
    /usr/bin/apt-get, \
    /usr/bin/dpkg, \
    /usr/sbin/reboot, \
    /sbin/reboot, \
    /usr/bin/reboot, \
    /usr/sbin/poweroff, \
    /sbin/poweroff, \
    /usr/bin/poweroff, \
    /usr/bin/nmcli, \
    /usr/sbin/wpa_cli, \
    /usr/sbin/iw, \
    /usr/sbin/rfkill, \
    /usr/sbin/ip, \
    /usr/bin/ip, \
    /usr/bin/sudo, \
    /usr/bin/su
$PRIMARY_USER ALL=(ALL) NOPASSWD: ALL
EOF
  chmod 440 "$USER_SUDOERS"
  visudo -cf "$USER_SUDOERS" || err "Invalid sudoers file for $PRIMARY_USER"
fi

# --- Deploy app from GitHub ---
log "Cloning debian-UI from GitHub..."
TEMP_DIR=$(mktemp -d)
trap 'rm -rf "${TEMP_DIR:?}"' EXIT

if [[ -d "$APP_DIR/.git" ]]; then
  info "Existing installation found. Updating..."
  cd "$APP_DIR"
  # The repo may be owned by the debianui user while this script runs as root.
  # Without this, git aborts with "detected dubious ownership" and the
  # update silently stops before the service is restarted.
  if ! git config --global --get-all safe.directory 2>/dev/null | grep -qxF "$APP_DIR"; then
    git config --global --add safe.directory "$APP_DIR"
  fi
  # Discard any local modifications and take the GitHub version
  git fetch origin "$BRANCH"
  git reset --hard FETCH_HEAD
else
  git clone --depth 1 -b "$BRANCH" "$REPO_URL" "$TEMP_DIR"
  mkdir -p "$APP_DIR"
  # Include dotfiles so .git is deployed too (APP_DIR becomes a git repo).
  # TEMP_DIR is removed by the EXIT trap.
  cp -a "$TEMP_DIR/." "$APP_DIR/"
fi

# --- データディレクトリ (個人情報はワークスペース外へ) ---
log "Preparing data directory: $DATA_DIR"
mkdir -p "$DATA_DIR"
chmod 700 "$DATA_DIR"
if [[ -n "$PRIMARY_USER" ]] && id "$PRIMARY_USER" &>/dev/null; then
  chown "$PRIMARY_USER:$PRIMARY_USER" "$DATA_DIR"
fi
# 旧 /opt/debianui (および移植元 ubuntu-UI の /opt/ubuntuui) に fleet pins があれば引き継ぐ (旧環境のファイルは残す)
for legacy_pins in /opt/debianui/fleet_pins.json /opt/ubuntuui/fleet_pins.json; do
  if [[ -f "$legacy_pins" && ! -f "$DATA_DIR/fleet_pins.json" ]]; then
    log "Migrating fleet pins from $legacy_pins to $DATA_DIR"
    cp "$legacy_pins" "$DATA_DIR/fleet_pins.json"
    chmod 600 "$DATA_DIR/fleet_pins.json"
  fi
done

# --- Python venv ---
log "Setting up Python virtual environment..."
if [[ ! -d "$APP_DIR/venv" ]]; then
  python3 -m venv "$APP_DIR/venv"
fi
"$APP_DIR/venv/bin/pip" install --quiet --upgrade pip
"$APP_DIR/venv/bin/pip" install --quiet -r "$APP_DIR/requirements.txt"

# --- Set ownership ---
# アプリ本体はユーザーが編集するワークスペースなのでプライマリユーザー所有にする
if [[ -n "$PRIMARY_USER" ]] && id "$PRIMARY_USER" &>/dev/null; then
  chown -R "$PRIMARY_USER:$PRIMARY_USER" "$APP_DIR"
else
  warn "プライマリユーザーを特定できませんでした。$APP_DIR の所有者は変更しません。"
fi

# --- Systemd service ---
log "Creating systemd service..."
cat > /etc/systemd/system/debianui.service << EOF
[Unit]
Description=debian-UI - Web Server Management Interface
After=network.target

[Service]
Type=simple
# Run as root to allow setpriv-based user switching for the terminal (like selfcode)
# The web UI is only accessible via Tailscale serve (HTTPS), so this is safe.
User=root
Group=root
WorkingDirectory=$APP_DIR
ExecStart=$APP_DIR/venv/bin/python -m uvicorn main:app --host 127.0.0.1 --port $APP_PORT
Restart=always
RestartSec=3
Environment=PYTHONUNBUFFERED=1

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable debianui.service

if [[ $NO_RESTART -eq 1 ]]; then
  log "Update deployed. Restart debian-UI manually to apply the new version."
else
  systemctl restart debianui.service

  sleep 2
  if systemctl is-active --quiet debianui.service; then
    log "debian-UI is running on port $APP_PORT"
  else
    err "Failed to start debian-UI. Check: journalctl -u debianui -f"
  fi
fi

# --- 同梱アプリのソースをインストール先へ反映 ---
# debian-UI を更新した際に同梱版も最新版になるようにする。未インストールならスキップ。
# selfcode / Easy Incus / selfEx / VMmanager は未インストール判定 (インストール先の有無) を
# 各 sync スクリプトと揃え、結果を __SERVUI_APP_SYNC__ マーカーでログに残す
# (debian-UI の selfupdate ステータスが拾う)。sync に失敗しても本体
# セットアップは失敗扱いにしない。
# selfupdate 経由では main.py が本体更新成功後に4アプリを実行するため、
# DEBIANUI_SKIP_BUNDLED_SYNC_APPS で指定されたアプリはここでは除く
# (二重実行防止)。setup.sh 単体実行時は指定が無く、4アプリもここで sync する。
for bundled_app in selfcode easyincus selfex diskmanager vmmanager selfrdp ventoyui; do
  sync_script="$APP_DIR/sync-${bundled_app}.sh"
  if [[ ! -f "$sync_script" ]]; then
    continue
  fi
  case " ${DEBIANUI_SKIP_BUNDLED_SYNC_APPS:-} " in
    *" ${bundled_app} "*)
      log "Bundled ${bundled_app} sync は selfupdate 側で実行するためスキップします"
      continue
      ;;
  esac
  bundled_label="$bundled_app"
  bundled_dest1=""
  bundled_dest2=""
  case "$bundled_app" in
    selfcode)
      bundled_label="selfcode"
      bundled_dest1="$TARGET_HOME/workspace/selfcode/selfcode-main"
      bundled_dest2="/opt/lxd-data/selfcode"
      ;;
    easyincus)
      bundled_label="Easy Incus"
      bundled_dest1="$TARGET_HOME/workspace/easyincus/easyincus-main"
      bundled_dest2="/opt/easy-incus"
      ;;
    selfex)
      bundled_label="selfEx"
      bundled_dest1="$TARGET_HOME/workspace/selfex/selfex-main"
      bundled_dest2="/opt/selfex"
      ;;
    vmmanager)
      bundled_label="VMmanager"
      bundled_dest1="$TARGET_HOME/workspace/vmmanager/vmmanager-main"
      bundled_dest2="/opt/vm-manage"
      ;;
  esac
  if [[ -n "$bundled_dest1" && ! -d "$bundled_dest1" && ! -d "$bundled_dest2" ]]; then
    log "Bundled ${bundled_label} は未インストールのため同期をスキップします"
    echo "__SERVUI_APP_SYNC__ ${bundled_app} skipped 未インストールのためスキップ"
    continue
  fi
  log "Syncing bundled ${bundled_app} source..."
  if bash "$sync_script"; then
    if [[ -n "$bundled_dest1" ]]; then
      echo "__SERVUI_APP_SYNC__ ${bundled_app} success 更新しました"
    fi
  else
    bundled_rc=$?
    warn "${bundled_app} の同期に失敗しました (exit ${bundled_rc})。本体セットアップは継続します"
    if [[ -n "$bundled_dest1" ]]; then
      echo "__SERVUI_APP_SYNC__ ${bundled_app} failed sync失敗 (exit ${bundled_rc})"
    fi
  fi
done

# --- Tailscale serve configuration ---
log "Configuring Tailscale serve (HTTPS on port 3355)..."

TS_HOSTNAME=$(tailscale status --json | python3 -c "import sys,json; d=json.load(sys.stdin); print(d['Self']['DNSName'].rstrip('.'))" 2>/dev/null || echo "")
if [[ -z "$TS_HOSTNAME" ]]; then
  warn "Could not determine Tailscale hostname."
  warn "Please run manually: tailscale serve --bg --https 3355 http://127.0.0.1:$APP_PORT"
else
  info "Tailscale hostname: $TS_HOSTNAME"
  info "URL: https://$TS_HOSTNAME:3355"
fi

tailscale serve --bg --https 3355 http://127.0.0.1:$APP_PORT 2>/dev/null || {
  warn "Tailscale serve configuration failed."
  warn "Run this manually after the script completes:"
  warn "  tailscale serve --bg --https 3355 http://127.0.0.1:$APP_PORT"
}

# --- OpenCode バックグラウンドサービスの確認 ---
# 49374 が空いていなければプライマリユーザーで起動する。既に待ち受けている場合は
# debian-UI 自身のサービスなので止めず、そのまま Tailscale Serve の対象にする。
if [[ -n "$PRIMARY_USER" ]] && id "$PRIMARY_USER" &>/dev/null; then
  OC_HOME=$(getent passwd "$PRIMARY_USER" | cut -d: -f6)
  OC_BIN="$OC_HOME/.opencode/bin/opencode"
  if [[ ! -x "$OC_BIN" ]]; then
    OC_BIN=$(command -v opencode 2>/dev/null || echo "")
  fi
  if [[ -n "$OC_BIN" && -x "$OC_BIN" ]]; then
    OC_UID=$(id -u "$PRIMARY_USER")
    OC_RUNTIME="/run/user/$OC_UID"
    OC_ENV=(env HOME="$OC_HOME")
    # ユーザーセッションが無いと /run/user/<uid> が存在しないため、その場合は渡さない。
    [[ -d "$OC_RUNTIME" ]] && OC_ENV+=("XDG_RUNTIME_DIR=$OC_RUNTIME")
    if ss -ltn 'sport = :49374' 2>/dev/null | grep -q ':49374'; then
      log "ポート 49374 は既に待ち受け中です。既存の OpenCode サービスを利用します"
    elif sudo -u "$PRIMARY_USER" "${OC_ENV[@]}" "$OC_BIN" service start >/dev/null 2>&1; then
      log "OpenCode サービスを $PRIMARY_USER で起動しました (49374)"
    else
      warn "OpenCode サービスを $PRIMARY_USER で起動できませんでした"
    fi
    if [[ -n "$TS_HOSTNAME" ]]; then
      if tailscale serve --bg --https=3379 http://127.0.0.1:49374 >/dev/null 2>&1; then
        log "Tailscale serve (HTTPS 3379 → 49374) を設定しました"
      else
        warn "Tailscale serve (3379) の設定に失敗しました"
      fi
    fi
  fi
fi

# --- Done ---
echo ""
echo -e "${GREEN}============================================${NC}"
echo -e "${GREEN}  ✅ debian-UI Setup Complete!${NC}"
echo -e "${GREEN}============================================${NC}"
echo ""
echo -e "  ${CYAN}Local URL:${NC}  http://127.0.0.1:$APP_PORT"
if [[ -n "$TS_HOSTNAME" ]]; then
  echo -e "  ${CYAN}Tailscale:${NC}  https://$TS_HOSTNAME:3355"
fi
echo ""
echo -e "  ${CYAN}Service:${NC}    systemctl status debianui"
echo -e "  ${CYAN}Logs:${NC}       journalctl -u debianui -f"
echo -e "  ${CYAN}Dir:${NC}        $APP_DIR"
echo -e "  ${CYAN}Data:${NC}       $DATA_DIR"
echo ""
echo -e "${YELLOW}⚠  Only accessible from within Tailnet!${NC}"
echo -e "${YELLOW}   LAN access is blocked by Tailscale serve.${NC}"
echo ""
