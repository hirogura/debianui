#!/bin/bash
# ============================================================
# debian-UI Uninstall Script
# ============================================================
# Usage: sudo bash uninstall.sh
#
# This script:
# 1. Stops and disables the systemd service
# 2. Removes the systemd service file
# 3. Removes sudoers configuration created for the primary user
# 4. Removes the app directory (~/workspace/debianui/debianui-main and legacy /opt/debianui)
# ============================================================

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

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
APP_DIR="$WORKSPACE_DIR/debianui-main"
SERVICE_FILE="/etc/systemd/system/debianui.service"

log() { echo -e "${GREEN}[✔]${NC} $1"; }
warn() { echo -e "${YELLOW}[!]${NC} $1"; }
err() { echo -e "${RED}[✘]${NC} $1"; exit 1; }
info() { echo -e "${CYAN}[i]${NC} $1"; }

# --- Root check ---
if [[ $EUID -ne 0 ]]; then
  err "This script must be run as root (sudo bash uninstall.sh)"
fi

echo ""
echo -e "${YELLOW}⚠  This will completely remove debian-UI from this server.${NC}"
echo ""
read -p "Are you sure? (y/N): " CONFIRM
if [[ "$CONFIRM" != "y" && "$CONFIRM" != "Y" ]]; then
  echo "Aborted."
  exit 0
fi

# --- Stop & disable service ---
if systemctl is-active --quiet debianui.service 2>/dev/null; then
  log "Stopping debianui service..."
  systemctl stop debianui.service
fi
if systemctl is-enabled --quiet debianui.service 2>/dev/null; then
  log "Disabling debianui service..."
  systemctl disable debianui.service
fi

# --- Remove systemd service file ---
if [[ -f "$SERVICE_FILE" ]]; then
  log "Removing systemd service file..."
  rm -f "$SERVICE_FILE"
  systemctl daemon-reload
fi

# --- Remove Tailscale serve config ---
if command -v tailscale &>/dev/null; then
  log "Removing Tailscale serve configuration..."
  tailscale serve --https=3355 --bg off 2>/dev/null || true
fi

# --- Remove primary user sudoers ---
PRIMARY_USER=$(getent passwd 1000 | cut -d: -f1 2>/dev/null || echo "")
if [[ -n "$PRIMARY_USER" && -f "/etc/sudoers.d/${PRIMARY_USER}-nopasswd" ]]; then
  log "Removing sudoers for $PRIMARY_USER..."
  rm -f "/etc/sudoers.d/${PRIMARY_USER}-nopasswd"
fi

# --- Remove app directory ---
if [[ -d "$APP_DIR" ]]; then
  log "Removing application directory ($APP_DIR)..."
  rm -rf "$APP_DIR"
fi

# 旧インストール先 (/opt/debianui) が残っていれば削除する
if [[ -d /opt/debianui ]]; then
  log "Removing legacy application directory (/opt/debianui)..."
  rm -rf /opt/debianui
fi

# debian-UI が /etc に置いた設定 (Timeshift 除外リスト) を削除する
if [[ -f /etc/debianui/timeshift-excludes.json ]]; then
  log "Removing /etc/debianui/timeshift-excludes.json..."
  rm -f /etc/debianui/timeshift-excludes.json
  rmdir /etc/debianui 2>/dev/null || true
fi

# --- Done ---
echo ""
echo -e "${GREEN}============================================${NC}"
echo -e "${GREEN}  ✅ debian-UI Uninstalled${NC}"
echo -e "${GREEN}============================================${NC}"
echo ""
echo -e "  ${CYAN}Removed:${NC}"
echo -e "    - Systemd service: debianui.service"
echo -e "    - Sudoers: /etc/sudoers.d/${PRIMARY_USER}-nopasswd"
echo -e "    - Application: $APP_DIR (and legacy /opt/debianui)"
echo -e "    - Tailscale serve: HTTPS:3355"
echo ""
