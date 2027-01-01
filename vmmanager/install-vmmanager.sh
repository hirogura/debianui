#!/bin/bash
# VM Manager Web UI - 統合インストールスクリプト (Debian/Ubuntu <-> Arch/CachyOS 対応)
# 実行時に OS を判別し、apt / pacman を使い分ける。
# 使い方: sudo ./install-vmmanager.sh
set -e

GIT_REPO="https://github.com/hirogura/vmmanager.git"
GIT_BRANCH="main"
# debian-UI に同梱されたソースから導入する場合は VMMANAGER_LOCAL_SRC にそのディレクトリを指定する。
LOCAL_SRC="${VMMANAGER_LOCAL_SRC:-}"
# debian-UI の /vmmanager/ プロキシ経由で使うため、別ポート (8090) の公開は不要。
SKIP_SERVE="${VMMANAGER_SKIP_SERVE:-0}"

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
INSTALL_DIR="$TARGET_HOME/workspace/vmmanager/vmmanager-main"
SERVICE_NAME="vm-manage"
PORT=8090
NOVNC_DIR="/usr/share/novnc"
NOVNC_REPO="https://github.com/novnc/noVNC.git"



# ---- Rust バイナリ取得 ----
# GitHub Releases の musl 静的バイナリを優先取得し (sha256 検証付き)、
# 取得できない場合のみ同梱ソースから cargo build (musl 静的リンク) に
# フォールバックする。Python venv / Flask は不要 (websockify のみ外部コマンド)。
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



echo "=========================================="
echo " VM Manager Web UI - インストールスクリプト"
echo "=========================================="

if [ "$(id -u)" -ne 0 ]; then
    echo "エラー: このスクリプトは root で実行してください"
    exit 1
fi

# ---------- OS 判別 ----------
# DISTRO_FAMILY: debian (Debian/Ubuntu系) / arch (Arch/CachyOS系) / unknown
detect_distro() {
    local id="" id_like=""
    if [ -f /etc/os-release ]; then
        id=$(grep -E '^ID=' /etc/os-release | cut -d= -f2 | tr -d '"'"'" | tr '[:upper:]' '[:lower:]')
        id_like=$(grep -E '^ID_LIKE=' /etc/os-release | cut -d= -f2 | tr -d '"'"'" | tr '[:upper:]' '[:lower:]')
    fi
    case " ${id} ${id_like} " in
        *" arch "*|*" cachyos "*|*" manjaro "*|*" endeavouros "*|*" garuda "*)
            echo "arch" ;;
        *" debian "*|*" ubuntu "*|*" linuxmint "*|*" pop "*|*" raspbian "*)
            echo "debian" ;;
        *)
            if [ -f /etc/arch-release ]; then
                echo "arch"
            elif [ -f /etc/debian_version ]; then
                echo "debian"
            elif command -v pacman >/dev/null 2>&1; then
                echo "arch"
            elif command -v apt-get >/dev/null 2>&1; then
                echo "debian"
            else
                echo "unknown"
            fi
            ;;
    esac
}

DISTRO_FAMILY=$(detect_distro)
echo ""
echo " 検出ディストリビューション: ${DISTRO_FAMILY}"
if [ "${DISTRO_FAMILY}" = "unknown" ]; then
    echo "警告: 未対応のディストリビューションです。Debian系として続行しますが動作は保証されません。"
    DISTRO_FAMILY="debian"
fi

echo ""
# CachyOS/Arch: pacman のデータベースロック対策。
# 別プロセスの pacman/pamac/yay/paru が動作中でなければ残留ロックを除去する。
# 「データベースをロックできません」対策 (stale /var/lib/pacman/db.lck)。
wait_for_pacman_lock() {
    local lock="/var/lib/pacman/db.lck"
    local waited=0
    local max_wait=120
    while [ -e "${lock}" ]; do
        if pgrep -x pacman >/dev/null 2>&1 \
            || pgrep -x pamac >/dev/null 2>&1 \
            || pgrep -x yay >/dev/null 2>&1 \
            || pgrep -x paru >/dev/null 2>&1 \
            || pgrep -x packagekitd >/dev/null 2>&1; then
            if [ "${waited}" -ge "${max_wait}" ]; then
                echo "エラー: pacman がロック中です (${lock})。他プロセス終了後に再実行してください"
                echo "  確認: pgrep -a pacman; pgrep -a pamac; ls -l ${lock}"
                exit 1
            fi
            echo "  pacman が使用中のため待機しています... (${waited}s/${max_wait}s)"
            sleep 5
            waited=$((waited + 5))
        else
            echo "  残留ロックを検出: ${lock} (pacman プロセスなしのため削除します)"
            rm -f "${lock}" || {
                echo "エラー: ${lock} を削除できません"
                exit 1
            }
            break
        fi
    done
}
# Debian/Ubuntu: apt/dpkg のロック・中断対策。
# Ubuntu の自動アップデート (unattended-upgrades) 実行中や、前回の apt/dist-upgrade
# が中断したまま再実行すると [1/9] で下記エラーになる:
#   E: dpkg was interrupted, you must manually run 'sudo dpkg --configure -a'
# を自動修復する。Arch 側の wait_for_pacman_lock と対になる処理。
# ロックファイルを実際に掴んでいるプロセスがあれば 0 を返す。
# fuser/lsof が無い環境でも動作する。アイドル中の packagekitd 等は
# ロックを保持していないため待機対象にならない (v.1.5.6)。
# /proc 走査時はプロセスが一瞬で終了して消えることがあるため、
# リダイレクト失敗のエラーを出さないよう 2>/dev/null を先に書く
# (v.1.5.7: "< file 2>/dev/null" の順だと bash が No such file を出す)。
apt_lock_held() {
    local pid locks
    for pid in $(ls /proc 2>/dev/null | grep -E '^[0-9]+$'); do
        [ "${pid}" = "$$" ] && continue
        locks=$(ls -l "/proc/${pid}/fd" 2>/dev/null) || continue
        case "${locks}" in
            *"/var/lib/dpkg/lock"*|*"/var/lib/apt/lists/lock"*|*"/var/cache/apt/archives/lock"*) return 0 ;;
        esac
    done
    return 1
}
# unattended-upgrades の shutdown 待機ヘルパー (--wait-for-signal) は
# 起動直後から常駐するが apt/dpkg のロックを保持しないため待機対象から除外する。
# 除外しないと Ubuntu では常時 busy 判定になり、待機上限で異常終了して
# アップデートが完了しない (v.1.5.5 の不具合)。
# また GNOME 系で常駐する packagekitd もアイドル時は対象外とし、
# 実際にロックを掴んでいる場合のみ apt_lock_held で検出する (v.1.5.6)。
# v.1.5.7: pgrep -f の複合パターン ('A|B|C') は [a] トリックが最初の選択肢にしか
# 効かず、パターン文字列自体に含まれる "/usr/bin/apt" 等に pgrep 自身がマッチして
# 自分自身を busy 判定する。PID が一瞬で消えるため "/proc/<pgrep自身>/cmdline:
# No such file" が出て、タイミング次第では誤って最大 180 秒待機する。
# このため pgrep を廃止し /proc 直接走査に統一した (CachyOS 側は不使用のため影響なし)。
apt_worker_busy() {
    local pid cmdline
    for pid in $(ls /proc 2>/dev/null | grep -E '^[0-9]+$'); do
        [ "${pid}" = "$$" ] && continue
        # 既に終了したプロセスは黙ってスキップ (エラー表示なし)
        [ -r "/proc/${pid}/cmdline" ] || continue
        cmdline=$(tr '\0' ' ' 2>/dev/null < "/proc/${pid}/cmdline") || continue
        [ -z "${cmdline}" ] && continue
        case "${cmdline}" in
            *--wait-for-signal*|*unattended-upgrade-shutdown*) continue ;;
            *apt.systemd.daily*|*/usr/bin/apt|*/usr/bin/apt\ *|*/usr/bin/apt-get|*/usr/bin/apt-get\ *|*/usr/bin/dpkg|*/usr/bin/dpkg\ *|*/usr/bin/unattended-upgrade*|*/usr/sbin/aptd*)
                return 0 ;;
        esac
    done
    return 1
}
wait_for_apt_lock() {
    local waited=0
    local max_wait=180
    # fuser が無い環境 (最小構成の Ubuntu 等) でも検出できるよう、
    # ロックファイル保持プロセス (fuser/lsof) と作業プロセス (/proc 走査) の両方を見る。
    # v.1.5.7: pgrep -f は自己マッチで誤検出するため使用しない。
    while true; do
        local busy=0
        if command -v fuser >/dev/null 2>&1; then
            if fuser /var/lib/dpkg/lock-frontend /var/lib/dpkg/lock /var/lib/apt/lists/lock /var/cache/apt/archives/lock >/dev/null 2>&1; then
                busy=1
            fi
        elif command -v lsof >/dev/null 2>&1; then
            if lsof -t /var/lib/dpkg/lock-frontend >/dev/null 2>&1 \
                || lsof -t /var/lib/dpkg/lock >/dev/null 2>&1 \
                || lsof -t /var/lib/apt/lists/lock >/dev/null 2>&1 \
                || lsof -t /var/cache/apt/archives/lock >/dev/null 2>&1; then
                busy=1
            fi
        # fuser/lsof が無い最小構成でも /proc 走査でロック保持を正確に判定する
        elif apt_lock_held; then
            busy=1
        fi
        # ロック取得直前の競合窓に備え、実作業プロセスの存在も見る
        if [ "${busy}" -eq 0 ] && apt_worker_busy; then
            busy=1
        fi
        if [ "${busy}" -eq 0 ]; then
            break
        fi
        if [ "${waited}" -ge "${max_wait}" ]; then
            echo "エラー: apt/dpkg がロック中です。他プロセス終了後に再実行してください"
            echo "  確認: ps aux | grep -E 'apt|dpkg|unattended-upgr' | grep -v grep"
            exit 1
        fi
        echo "  apt/dpkg が使用中のため待機しています... (${waited}s/${max_wait}s)"
        sleep 5
        waited=$((waited + 5))
    done
}
fix_dpkg_interrupted() {
    # Ubuntu アップデート中断後の残留状態を修復する。
    # dpkg --configure -a がエラーメッセージの指示そのもの。
    # apt-get install -f で壊れた依存も修復する。失敗しても set -e で落とさない。
    # v.1.5.7: クリーンインストール直後など中断が無い場合は何もせず即戻る。
    # 従来は無条件で apt-get install -f を回していたため、依存解決・needrestart
    # などで毎回時間がかかり「中断していないのに修復しています」と表示されていた。
    if ! dpkg_needs_repair; then
        echo "  dpkg の中断状態: なし (スキップ)"
        return 0
    fi
    echo "  dpkg の中断状態を確認・修復しています..."
    dpkg --configure -a || true
    DEBIAN_FRONTEND=noninteractive apt-get install -f -y || true
}
# dpkg の中断・破損が残っている場合のみ 0 を返す。
# 判定材料: dpkg --audit の出力 /var/lib/dpkg/updates の残留 / 要再インストール状態。
dpkg_needs_repair() {
    if dpkg --audit 2>/dev/null | grep -q .; then
        return 0
    fi
    if [ -d /var/lib/dpkg/updates ] && [ -n "$(ls -A /var/lib/dpkg/updates 2>/dev/null | grep -v '^tmp.i$')" ]; then
        return 0
    fi
    if dpkg -l 2>/dev/null | grep -qE '^..R|^i[UFHW]'; then
        return 0
    fi
    return 1
}
# "E: dpkg was interrupted" が出たら修復、ロック競合が出たら待機して
# 最大3回まで再試行するラッパー。set -e 下でも中断せず再実行する。
apt_update_with_retry() {
    local attempt=1 out rc
    while [ "${attempt}" -le 3 ]; do
        wait_for_apt_lock
        set +e
        out=$(apt-get update 2>&1)
        rc=$?
        set -e
        echo "${out}" | tail -n 5
        if [ "${rc}" -eq 0 ]; then
            return 0
        fi
        if echo "${out}" | grep -q "dpkg was interrupted"; then
            echo "  apt-get update で dpkg 中断を検出。修復して再試行します (${attempt}/3)"
            fix_dpkg_interrupted
            attempt=$((attempt + 1))
            continue
        fi
        if echo "${out}" | grep -qE "Could not get lock|Unable to acquire|locked by another|Resource unavailable"; then
            echo "  apt-get update でロック競合を検出。待機して再試行します (${attempt}/3)"
            sleep 10
            attempt=$((attempt + 1))
            continue
        fi
        # 3秒待ってネットワーク系の一時失敗にも再試行する
        if [ "${attempt}" -lt 3 ]; then
            echo "  apt-get update が失敗 (rc=${rc})。3秒後に再試行します (${attempt}/3)"
            sleep 3
        fi
        attempt=$((attempt + 1))
    done
    echo "エラー: apt-get update に失敗しました"
    return 1
}
apt_install_with_retry() {
    local attempt=1 out rc
    while [ "${attempt}" -le 3 ]; do
        wait_for_apt_lock
        set +e
        out=$(DEBIAN_FRONTEND=noninteractive apt-get install -y "$@" 2>&1)
        rc=$?
        set -e
        echo "${out}" | tail -n 5
        if [ "${rc}" -eq 0 ]; then
            return 0
        fi
        if echo "${out}" | grep -q "dpkg was interrupted"; then
            echo "  apt-get install で dpkg 中断を検出。修復して再試行します (${attempt}/3)"
            fix_dpkg_interrupted
            attempt=$((attempt + 1))
            continue
        fi
        if echo "${out}" | grep -qE "Could not get lock|Unable to acquire|locked by another|Resource unavailable"; then
            echo "  apt-get install でロック競合を検出。待機して再試行します (${attempt}/3)"
            sleep 10
            attempt=$((attempt + 1))
            continue
        fi
        attempt=$((attempt + 1))
    done
    echo "エラー: apt-get install に失敗しました: $*"
    return 1
}
if [ "${DISTRO_FAMILY}" = "arch" ]; then
    echo "[1/9] システムパッケージをインストール中... (pacman)"
    wait_for_pacman_lock
    pacman -Sy --needed --noconfirm \
        python \
        libvirt \
        websockify \
        qemu-desktop \
        qemu-system-x86 \
        qemu-img \
        edk2-ovmf \
        swtpm \
        dnsmasq \
        iptables \
        usbutils \
        sudo \
        curl \
        git \
        wget \
        psmisc \
        lsof \
        virt-firmware
else
    echo "[1/9] システムパッケージをインストール中... (apt)"
    export DEBIAN_FRONTEND=noninteractive
    wait_for_apt_lock
    fix_dpkg_interrupted
    apt_update_with_retry
    apt_install_with_retry -qq \
        python3 \
        libvirt-daemon \
        libvirt-daemon-system \
        libvirt-clients \
        qemu-system-x86 \
        qemu-utils \
        qemu-system-gui \
        qemu-system-modules-spice \
        ovmf \
        novnc \
        python3-websockify \
        usbutils \
        sudo \
        curl \
        git
    # Secure Boot 鍵登録用の virt-fw-vars (無ければ SB 要求 VM の作成時に明示エラー)。
    # ディストリビューションによりパッケージが無い場合があるため best-effort。
    # Debian には virt-firmware パッケージが無く、鍵登録済みテンプレート
    # (.ms.fd) で足りるため、候補がある場合のみ導入を試みる。
    if apt-cache policy virt-firmware 2>/dev/null | grep -q '候補: [0-9]'; then
        apt_install_with_retry -qq virt-firmware \
            || echo "警告: virt-firmware をインストールできませんでした。Secure Boot の鍵登録には手動導入が必要です"
    fi
fi

echo "[2/9] libvirtd サービスを有効化中..."
systemctl enable --now libvirtd.service
# 既定NATネットワーク (default) のサブネット衝突を回避して自動起動・起動する。
# ネストVM環境では外側の DHCP/NAT (例: 192.168.122.0/24) と virbr0 (既定 192.168.122.1)
# が同サブネット・同IPになり、ゲートウェイ/DNS (192.168.122.1) への経路が壊れる。
# virbr0 以外の NIC/ルートで使用中の /24 と衝突する場合は空きサブネットに付け替える。
ensure_default_net() {
    local candidates="192.168.124.1 192.168.123.1 192.168.125.1 10.20.30.1"
    local cur_ip="" cur_net="" candidate="" net24=""
    if virsh net-dumpxml default >/dev/null 2>&1; then
        cur_ip=$(virsh net-dumpxml default 2>/dev/null | grep -oP "(?<=<ip address=')[^']+" | head -n1)
    fi
    if [ -n "${cur_ip}" ]; then
        cur_net=$(echo "${cur_ip}" | cut -d. -f1-3).0/24
        # virbr0 以外で同サブネットを使っていなければ現状維持
        if ! ip -o route show | grep -v 'virbr0' | grep -q "${cur_net}" \
            && ! ip -o addr show | grep -v 'virbr0' | grep -q "${cur_ip}/"; then
            virsh net-autostart default >/dev/null 2>&1 || true
            virsh net-start default >/dev/null 2>&1 || true
            echo "  default ネットワーク: ${cur_ip} (衝突なし)"
            return 0
        fi
        echo "  警告: default ネット (${cur_ip}/${cur_net}) がホスト側と衝突しています。付け替えます"
    fi
    for candidate in ${candidates}; do
        net24=$(echo "${candidate}" | cut -d. -f1-3).0/24
        if ip -o route show | grep -q "${net24}"; then
            continue
        fi
        if ip -o addr show | grep -q "${candidate}/"; then
            continue
        fi
        # 衝突する既存 default ネットを破棄して作り直す
        virsh net-destroy default >/dev/null 2>&1 || true
        virsh net-undefine default >/dev/null 2>&1 || true
        virsh net-define /dev/stdin <<NETEOF >/dev/null
<network>
  <name>default</name>
  <forward mode='nat'/>
  <bridge name='virbr0' stp='on' delay='0'/>
  <ip address='${candidate}' netmask='255.255.255.0'>
    <dhcp>
      <range start='$(echo "${candidate}" | cut -d. -f1-3).2' end='$(echo "${candidate}" | cut -d. -f1-3).254'/>
    </dhcp>
  </ip>
</network>
NETEOF
        virsh net-autostart default >/dev/null 2>&1 || true
        virsh net-start default >/dev/null 2>&1 || true
        echo "  default ネットワークを ${candidate}/24 に付け替えました"
        return 0
    done
    # 空き候補が無い場合は従来通り起動だけ試みる
    virsh net-autostart default >/dev/null 2>&1 || true
    virsh net-start default >/dev/null 2>&1 || true
}
ensure_default_net

# ホストFWが libvirt ブリッジ (virbr0) からの DHCP/DNS・NAT転送を遮断しないよう例外を入れる。
# CachyOS 実績: UFW が有効 (deny incoming/routed) だと DHCP (udp/67)・DNS (udp/53) が
# DROP され、ゲストが IP を取得できない。lxdbr0 には例外があったが virbr0 には無かった。
allow_virbr_firewall() {
    local br="${1:-virbr0}"
    # UFW (このホストの実績パターン)
    if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -qi "status: active"; then
        if ufw status verbose 2>/dev/null | grep -q "on ${br}"; then
            echo "  UFW: ${br} の例外は既に存在します"
        else
            echo "  UFW: ${br} からの入力・転送を許可します"
            ufw allow in on "${br}" >/dev/null 2>&1 || true
            ufw route allow in on "${br}" >/dev/null 2>&1 || true
        fi
    fi
    # firewalld (CachyOS の既定FW。稼働時のみ)
    if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
        if firewall-cmd --zone=trusted --list-interfaces 2>/dev/null | grep -qw "${br}"; then
            echo "  firewalld: ${br} は trusted ゾーン済みです"
        else
            echo "  firewalld: ${br} を trusted ゾーンに追加します"
            firewall-cmd --permanent --zone=trusted --add-interface="${br}" >/dev/null 2>&1 || true
            firewall-cmd --reload >/dev/null 2>&1 || true
        fi
    fi
}
allow_virbr_firewall virbr0

echo "[3/9] ストレージプールを設定中..."
VM_DIR="$TARGET_HOME/workspace/vmmanager/vm"
LEGACY_VM_DIR="/opt/vm"
# 新パスでは親ディレクトリがまだ無いことがある。btrfs subvolume create は
# 親が存在しないと失敗し、set -e でインストール全体が途中終了するため先に作成する。
mkdir -p "$(dirname "$VM_DIR")"
# Btrfs 上では VM イメージ用に $VM_DIR をサブボリューム化する (主に CachyOS 想定だが他 distro でも有効)。
# 理由: (1) snapper 等の親スナップショットから除外して肥大化を防ぐ
#       (2) COW/圧縮を無効化して qcow2/raw の断片化・速度低下を防ぐ
# ネストしたサブボリュームは fstab 不要で自動的にマウントされる。
if findmnt -n -o FSTYPE -T "$TARGET_HOME/workspace" 2>/dev/null | grep -qi '^btrfs$' \
    || stat -f -c %T "$TARGET_HOME/workspace" 2>/dev/null | grep -qi btrfs; then
    echo "  Btrfs を検出: ${VM_DIR} をサブボリュームとして用意します"
    if [ -e "${VM_DIR}" ] && ! btrfs subvolume show "${VM_DIR}" >/dev/null 2>&1; then
        if [ -d "${VM_DIR}" ] && [ -z "$(ls -A "${VM_DIR}" 2>/dev/null)" ]; then
            echo "  空の通常ディレクトリをサブボリュームに置き換えます"
            rmdir "${VM_DIR}"
        elif [ -e "${VM_DIR}" ]; then
            BACKUP="${VM_DIR}.bak.$(date +%Y%m%d%H%M%S)"
            echo "  既存の ${VM_DIR} は通常ディレクトリのため ${BACKUP} に退避します"
            # プールが掴んでいると mv/rmdir できないため先に停止する
            virsh pool-destroy default >/dev/null 2>&1 || true
            mv "${VM_DIR}" "${BACKUP}"
            echo "  退避先: ${BACKUP} (内容確認後に手動で戻すか削除してください)"
        fi
    fi
    if [ ! -e "${VM_DIR}" ]; then
        btrfs subvolume create "${VM_DIR}"
    fi
    # VM イメージは COW・圧縮なしが定石。空の状態で NOCOW 継承フラグを付与する。
    # 既存ファイルがある場合も以降の新規ファイルには継承される。
    chattr +C "${VM_DIR}" 2>/dev/null || echo "  警告: chattr +C に失敗しました (COW 無効化をスキップ)"
    btrfs property set "${VM_DIR}" compression none >/dev/null 2>&1 || true
    echo "  サブボリューム確認:"
    btrfs subvolume show "${VM_DIR}" | head -n 8 || true
    lsattr -d "${VM_DIR}" || true
fi
mkdir -p "$VM_DIR"
# 旧 /opt/vm にイメージが残っていて新ディレクトリが空なら内容を移行する
if [ -d "$LEGACY_VM_DIR" ] && [ -z "$(ls -A "$VM_DIR" 2>/dev/null)" ]; then
    echo "  旧 VM データ ($LEGACY_VM_DIR) を $VM_DIR へ移行します"
    cp -a "$LEGACY_VM_DIR"/. "$VM_DIR"/ 2>/dev/null || true
fi
# Arch では libvirt グループ、Debian 互換で libvirt-qemu も試す
if getent group libvirt >/dev/null 2>&1; then
    chown root:libvirt "$VM_DIR" 2>/dev/null || chown root:libvirt-qemu "$VM_DIR" 2>/dev/null || true
else
    chown root:libvirt-qemu "$VM_DIR" 2>/dev/null || true
fi
chmod 775 "$VM_DIR"

# QEMU 実行ユーザーがストレージプールまでの親ディレクトリを通過できるようにする。
# $HOME が 700 (drwx------) のときは qcow2 の所有者/mode が正しくても、
# libvirt が "Cannot access storage file ... (as uid:...): Permission denied" を返す。
QEMU_USER=$(sed -n 's/^[[:space:]]*user[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' \
    /etc/libvirt/qemu.conf 2>/dev/null | head -n1)
if ! id "$QEMU_USER" >/dev/null 2>&1; then
    QEMU_USER=""
    # qemu.conf に明示設定が無いディストリでは既定ユーザーを試す。
    for candidate in libvirt-qemu qemu; do
        if id "$candidate" >/dev/null 2>&1; then
            QEMU_USER="$candidate"
            break
        fi
    done
fi
if [ -n "$QEMU_USER" ]; then
    if command -v setfacl >/dev/null 2>&1; then
        # VM_DIR 自体はグループ権限で読めるため、通過が必要な親のみを対象にする。
        acl_ok=0
        acl_dir=$(dirname "$VM_DIR")
        while [ -n "$acl_dir" ] && [ "$acl_dir" != "/" ]; do
            if setfacl -m "u:${QEMU_USER}:x" "$acl_dir" 2>/dev/null; then
                acl_ok=1
            fi
            acl_dir=$(dirname "$acl_dir")
        done
        if [ "$acl_ok" -eq 1 ]; then
            echo "  QEMU 実行ユーザー (${QEMU_USER}) に親ディレクトリの通過権限を付与しました"
        else
            echo "  警告: 親ディレクトリに ACL を付与できませんでした (ファイルシステム要確認)" >&2
        fi
    else
        echo "  警告: setfacl が無いため QEMU 実行ユーザーの通過権限を付与できませんでした" >&2
    fi
fi

# default プールを $VM_DIR に向ける（無ければ作成）
DEFAULT_TARGET=""
if virsh pool-info default >/dev/null 2>&1; then
    DEFAULT_TARGET=$(virsh pool-dumpxml default | grep -oP '(?<=<path>)[^<]+' | head -n1)
fi
if [ -z "${DEFAULT_TARGET}" ] || [ "${DEFAULT_TARGET}" != "$VM_DIR" ]; then
    if virsh pool-info default >/dev/null 2>&1; then
        virsh pool-destroy default >/dev/null 2>&1 || true
        virsh pool-undefine default >/dev/null 2>&1 || true
    fi
    virsh pool-define-as default dir --target "$VM_DIR"
    virsh pool-autostart default
fi
virsh pool-start default >/dev/null 2>&1 || true
echo "  default プール: $VM_DIR"

# /iso があれば iso プールを追加
if [ -d /iso ]; then
    if ! virsh pool-info iso >/dev/null 2>&1; then
        virsh pool-define-as iso dir --target /iso
        virsh pool-autostart iso
        virsh pool-start iso >/dev/null 2>&1 || true
        echo "  iso プール: /iso を追加しました"
    else
        echo "  iso プール: 既に存在します"
    fi
fi

echo "[4/9] Tailscale をインストール中..."
if ! command -v tailscale >/dev/null 2>&1; then
    if [ "${DISTRO_FAMILY}" = "arch" ]; then
        wait_for_pacman_lock
        pacman -S --needed --noconfirm tailscale
    else
        curl -fsSL https://tailscale.com/install.sh | sh
    fi
fi
systemctl enable --now tailscaled.service >/dev/null 2>&1 || true

echo "[5/9] アプリケーションを GitHub から取得中..."
if ! command -v git >/dev/null 2>&1; then
    echo "  git が未インストールのためインストールします..."
    if [ "${DISTRO_FAMILY}" = "arch" ]; then
        wait_for_pacman_lock
        pacman -S --needed --noconfirm git
    else
        wait_for_apt_lock
        fix_dpkg_interrupted
        apt_install_with_retry -qq git
    fi
fi
if [ -n "${LOCAL_SRC}" ]; then
    echo "同梱ソースをコピーします: ${LOCAL_SRC} -> ${INSTALL_DIR}"
    [ -f "${LOCAL_SRC}/app.py" ] || { echo "エラー: 同梱ソースが見つかりません: ${LOCAL_SRC}" >&2; exit 1; }
    mkdir -p "${INSTALL_DIR}"
    tar -C "${LOCAL_SRC}" --exclude='rust/target' --exclude='vmmanager' --exclude='venv' -cf - . | tar -C "${INSTALL_DIR}" -xf -
else
    if [ -d "${INSTALL_DIR}/.git" ]; then
        echo "既存のリポジトリを更新します: ${INSTALL_DIR}"
        git -C "${INSTALL_DIR}" remote set-url origin "${GIT_REPO}"
        git -C "${INSTALL_DIR}" fetch origin
        git -C "${INSTALL_DIR}" reset --hard "origin/${GIT_BRANCH}"
    else
        if [ -e "${INSTALL_DIR}" ]; then
            echo "エラー: ${INSTALL_DIR} が存在しますが Git リポジトリではありません。"
            echo "既存のディレクトリを退避してから再実行してください。"
            exit 1
        fi
        git clone -b "${GIT_BRANCH}" "${GIT_REPO}" "${INSTALL_DIR}"
    fi
fi

echo "[6/9] Rust バイナリを取得中... (Release 優先、venv 不要)"
fetch_rust_binary "vmmanager-x86_64-unknown-linux-musl" "${INSTALL_DIR}/vmmanager" "${INSTALL_DIR}/rust" "vmmanager"

echo "[7/9] websockify を確認中..."
if ! command -v websockify >/dev/null 2>&1; then
    echo "警告: websockify が見つかりません。VNCコンソールを使う場合はインストールしてください"
fi

if [ "${DISTRO_FAMILY}" = "arch" ]; then
    echo "[7b/9] noVNC を配置中... (${NOVNC_DIR})"
    if [ -n "${LOCAL_SRC}" ] && [ -d "${LOCAL_SRC}/novnc/core" ]; then
        # debian-UI に同梱された noVNC を使う (外部リポジトリに取得しない)
        mkdir -p "${NOVNC_DIR}"
        cp -a "${LOCAL_SRC}/novnc/." "${NOVNC_DIR}/"
        echo "  同梱の noVNC をコピーしました"
    elif [ ! -d "${NOVNC_DIR}/core" ]; then
        rm -rf "${NOVNC_DIR}"
        git clone --depth 1 "${NOVNC_REPO}" "${NOVNC_DIR}"
    else
        echo "  noVNC は既に存在します"
    fi
fi

echo "[8/9] systemd サービスを設定中..."
cat > "/etc/systemd/system/${SERVICE_NAME}.service" << SVCEOF
[Unit]
Description=VM Manager Web UI
After=libvirtd.service
Requires=libvirtd.service

[Service]
Type=simple
User=root
WorkingDirectory=${INSTALL_DIR}
ExecStart=${INSTALL_DIR}/vmmanager
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
SVCEOF
systemctl daemon-reload
systemctl enable --now "${SERVICE_NAME}.service"

if [ "${SKIP_SERVE}" = "1" ]; then
  echo "[9/9] debian-UI の /vmmanager/ プロキシ経由で利用するため、別ポートの公開は行いません。"
else
  echo "[9/9] Tailscale serve で HTTPS 公開を設定中..."
  echo "  ※ アプリは 127.0.0.1 のみで待ち受け、LAN からは直接アクセスできません。"
  echo "  ※ Tailnet 内からのみ HTTPS でアクセスできます。"
  tailscale up
  tailscale serve --bg --yes --https="${PORT}" "http://127.0.0.1:${PORT}"
  tailscale serve --bg --yes --https="${PORT}" --set-path="/websockify" "http://127.0.0.1:6080"
fi

echo ""
echo "=========================================="
echo " インストール完了！"
echo "=========================================="
echo ""
echo " サービス状態:"
systemctl is-active "${SERVICE_NAME}.service"
echo ""
FQDN=$(tailscale status --json 2>/dev/null | python3 -c "import sys,json;print(json.load(sys.stdin)['Self']['DNSName'].strip('.'))" 2>/dev/null || true)
if [ -z "${FQDN}" ]; then
    FQDN=$(hostname)
fi
echo " アクセスURL: https://${FQDN}:${PORT}"
echo ""
echo " ※ この URL は Tailnet 内からのみアクセスできます（LAN からはアクセス不可）"
echo ""
