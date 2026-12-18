#!/bin/bash
set -e

# debian-UI に同梱されたソースから導入する場合は DISKMANAGER_LOCAL_SRC にそのディレクトリを指定する。
# この場合は GitHub から clone せずローカルのファイルをコピーする。
LOCAL_SRC="${DISKMANAGER_LOCAL_SRC:-}"
# debian-UI の /diskmanager/ プロキシ経由で使うため、別ポート (3361) の公開は不要。
SKIP_SERVE="${DISKMANAGER_SKIP_SERVE:-0}"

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
DEFAULT_DIR="$TARGET_HOME/workspace/diskmanager/diskmanager-main"

INSTALL_DIR="${1:-$DEFAULT_DIR}"
GIT_REPO="https://github.com/hirogura/diskmanager.git"
PORT=3361
SERVICE_NAME="diskmanager"

info() { printf '\033[1;32m[install]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[install]\033[0m %s\n' "$*"; }

echo "=== Disk Manager Installer (GitHub) ==="

if [ "$(id -u)" -ne 0 ]; then
    echo "Error: This script must be run as root." >&2
    echo "例: sudo env DISKMANAGER_LOCAL_SRC=\"\$HOME/workspace/debianui/debianui-main/diskmanager\" DISKMANAGER_SKIP_SERVE=1 bash $0" >&2
    exit 1
fi

check_existing_repo() {
    if [ "$(git -C "$INSTALL_DIR" remote get-url --all origin)" != "$GIT_REPO" ]; then
        echo "Error: origin must point only to $GIT_REPO. No repository changes were made." >&2
        exit 1
    fi
    if [ "$(git -C "$INSTALL_DIR" symbolic-ref --quiet --short HEAD)" != "main" ]; then
        echo "Error: $INSTALL_DIR must be on the main branch. Switch branches manually." >&2
        exit 1
    fi
    local repo_status
    repo_status="$(git -C "$INSTALL_DIR" status --porcelain --untracked-files=all --ignore-submodules=none)" || exit 1
    if [ -n "$repo_status" ]; then
        echo "Error: $INSTALL_DIR has uncommitted or untracked changes. Save them before updating." >&2
        exit 1
    fi
}

if [ -z "$LOCAL_SRC" ] && [ -e "$INSTALL_DIR/.git" ]; then
    check_existing_repo
fi

echo "[1/5] Installing dependencies..."
# OS 判定（Debian/Ubuntu 系は apt、Arch/CachyOS 系は pacman を使用）
# /etc/os-release の ID / ID_LIKE と、利用可能なパッケージマネージャで判定する
OS_ID=""
OS_LIKE=""
if [ -f /etc/os-release ]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    OS_ID="${ID:-}"
    OS_LIKE="${ID_LIKE:-}"
fi

install_deps_debian() {
    apt-get update -qq
    apt-get install -y -qq python3 gddrescue smartmontools fdisk git clonezilla partclone rsync parted dosfstools ntfs-3g exfatprogs xfsprogs btrfs-progs e2fsprogs hdparm jq nvme-cli
}

install_deps_arch() {
    # CachyOS / Arch 系のパッケージ名に読み替える
    #   gddrescue -> ddrescue, fdisk -> util-linux (lsblk/blkid/fdisk 同梱), file 追加
    pacman -Sy --noconfirm --needed python ddrescue smartmontools util-linux file git clonezilla partclone rsync parted dosfstools ntfs-3g exfatprogs xfsprogs btrfs-progs e2fsprogs hdparm jq nvme-cli
}

if [ -n "$(echo " $OS_LIKE " | grep -i " arch ")" ] || [ "$OS_ID" = "arch" ] || [ "$OS_ID" = "cachyos" ]; then
    info "Detected Arch-based distribution (${OS_ID}). Using pacman..."
    install_deps_arch
elif command -v pacman >/dev/null 2>&1 && [ ! -x /usr/bin/apt-get ]; then
    # os-release が取れない Arch 系コンテナ等のフォールバック
    info "pacman detected. Using pacman..."
    install_deps_arch
elif [ "$OS_ID" = "debian" ] || [ "$OS_ID" = "ubuntu" ] || command -v apt-get >/dev/null 2>&1; then
    info "Detected Debian-based distribution (${OS_ID}). Using apt-get..."
    install_deps_debian
else
    echo "Error: Unsupported distribution (ID=${OS_ID} LIKE=${OS_LIKE})." >&2
     echo "Please install manually: python3, ddrescue(gddrescue), smartmontools, fdisk(util-linux), git, clonezilla, partclone, rsync, parted, hdparm, jq, nvme-cli" >&2
    exit 1
fi

# systemd サービス用の Python バイナリを解決する（Debian: /usr/bin/python3、CachyOS: /usr/bin/python3 も存在）
PYTHON_BIN="$(command -v python3 || command -v python)"
if [ -z "$PYTHON_BIN" ]; then
    echo "Error: python3 not found after installing dependencies." >&2
    exit 1
fi

if [ -n "$LOCAL_SRC" ]; then
    echo "[2/5] Copying bundled Disk Manager source..."
    [ -f "$LOCAL_SRC/server.py" ] || { echo "Error: bundled source not found: $LOCAL_SRC" >&2; exit 1; }
    mkdir -p "$INSTALL_DIR"
    cp -a "$LOCAL_SRC/." "$INSTALL_DIR/"
else
    echo "[2/5] Downloading Disk Manager from GitHub..."
    if [ -e "$INSTALL_DIR/.git" ]; then
        echo "  Existing installation found. Updating from GitHub..."
        check_existing_repo
        git -C "$INSTALL_DIR" fetch --no-tags "$GIT_REPO" refs/heads/main
        git -C "$INSTALL_DIR" merge --ff-only --no-autostash --no-overwrite-ignore FETCH_HEAD
    else
        if [ -e "$INSTALL_DIR" ] && [ -n "$(ls -A "$INSTALL_DIR" 2>/dev/null)" ]; then
            echo "Error: $INSTALL_DIR already exists and is not empty." >&2
            echo "Please move it aside or remove it, then re-run this script." >&2
            exit 1
        fi
        git clone --branch main --single-branch "$GIT_REPO" "$INSTALL_DIR"
    fi
fi

echo "[3/5] Creating directories..."
mkdir -p "$INSTALL_DIR/logs"

echo "[4/5] Creating systemd service..."
cat > /etc/systemd/system/${SERVICE_NAME}.service << SVCEOF
[Unit]
Description=Disk Manager - Web-based disk management interface
After=network.target

[Service]
Type=simple
WorkingDirectory=${INSTALL_DIR}
ExecStart=${PYTHON_BIN} ${INSTALL_DIR}/server.py
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
SVCEOF

echo "[5/5] Enabling and starting service..."
systemctl daemon-reload
systemctl enable ${SERVICE_NAME}
systemctl restart ${SERVICE_NAME}

# ---- Tailscale serve（debian-UI 経由では不要なためスキップ可） ----
TAILNET_URL=""
if [ "$SKIP_SERVE" = "1" ]; then
    info "debian-UI の /diskmanager/ プロキシ経由で利用するため別ポートは公開しません。"
elif command -v tailscale >/dev/null 2>&1 && tailscale status >/dev/null 2>&1; then
    TAILNET_DNS="$(tailscale status --json 2>/dev/null | "$PYTHON_BIN" -c '
import sys, json
try:
    j = json.load(sys.stdin)
    print(((j.get("Self") or {}).get("DNSName") or "").rstrip("."))
except Exception:
    pass
' || true)"
    if [ -n "$TAILNET_DNS" ]; then
        info "Tailscale serve を設定中 (https://${TAILNET_DNS}:${PORT})..."
        if tailscale serve --bg --https=${PORT} http://127.0.0.1:${PORT} 2>/dev/null; then
            TAILNET_URL="https://${TAILNET_DNS}:${PORT}"
            info "Tailscale serve を設定しました: ${TAILNET_URL}"
            info "公開範囲: Tailnet 内のみ"
        else
            warn "tailscale serve の設定に失敗しました。手動で実行してください:"
            warn "  sudo tailscale serve --bg --https=${PORT} http://127.0.0.1:${PORT}"
        fi
    else
        warn "Tailnet の DNS 名を取得できませんでした。serve 設定は手動で行ってください。"
    fi
else
    info "Tailscale が見つかりません。HTTPS 公開しない場合はこのままで構いません。"
    info "設定する場合: sudo tailscale serve --bg --https=${PORT} http://127.0.0.1:${PORT}"
fi

echo ""
echo "=== Done! ==="
if [ "$SKIP_SERVE" = "1" ]; then
    echo "ブラウザ: debian-UI の右ペイン (Disk Manager タブ) から利用"
else
    echo "Disk Manager is running at http://localhost:${PORT}"
fi
if [ -n "$TAILNET_URL" ]; then
    echo "HTTPS (Tailnet only): ${TAILNET_URL}"
fi
echo ""
echo "Commands:"
echo "  systemctl status ${SERVICE_NAME}"
echo "  systemctl restart ${SERVICE_NAME}"
echo "  journalctl -u ${SERVICE_NAME} -f"
