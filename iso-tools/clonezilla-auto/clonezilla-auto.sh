#!/usr/bin/env bash
#
# clonezilla-auto.sh - Clonezilla Live ISO ループブートによる無人バックアップ/リストア
#
# debian-UI が無くても使える単体スクリプト。/iso にある Clonezilla Live ISO を
# GRUB のループブートで起動し、ocs-sr をバッチモードで自動実行する。
# 保存先/復元元は /iso パーティション、対象は EFI + (/boot) + ルート。
#
# 使い方:
#   ./clonezilla-auto.sh install-shortcuts   # デスクトップにショートカットを作成
#   ./clonezilla-auto.sh backup              # バックアップを予約して再起動
#   ./clonezilla-auto.sh restore             # イメージを選んでリストアを予約して再起動
#
# ダウンロードして使う場合:
#   curl -fsSLO https://raw.githubusercontent.com/hirogura/debianui/main/iso-tools/clonezilla-auto/clonezilla-auto.sh
#   chmod +x clonezilla-auto.sh
#   ./clonezilla-auto.sh install-shortcuts
#
set -euo pipefail

ISO_DIR="/iso"
IMAGE_PREFIX="debian"
GRUB_CUSTOM="/etc/grub.d/40_custom"
GRUB_DEFAULT_FILE="/etc/default/grub"
BACKUP_DIR="/root/grub-backups"
ENTRY_BEGIN="# BEGIN clonezilla-auto"
ENTRY_END="# END clonezilla-auto"
BACKUP_LABEL="Clonezilla Auto Backup"
RESTORE_LABEL="Clonezilla Auto Restore"
SELF="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")"

die() { echo "エラー: $*" >&2; exit 1; }

confirm() {
    local ans
    read -r -p "$1 [yes/N]: " ans
    case "${ans,,}" in
        yes|y) return 0 ;;
        *) return 1 ;;
    esac
}

usage() {
    cat <<'EOF'
使い方:
    ./clonezilla-auto.sh install-shortcuts   デスクトップにバックアップ/リストアの
                                             ショートカットを作成する
    ./clonezilla-auto.sh backup              バックアップを予約して再起動する
    ./clonezilla-auto.sh restore             イメージを選んでリストアを予約して再起動する

前提: /iso に Clonezilla Live ISO (clonezilla-live-*.iso) があり、
      /iso パーティションがマウントされていること。
      バックアップイメージは /iso 直下に debian-YYYY-MM-DD として保存されます。
EOF
}

# ---------- 共通の前提確認 ----------
ISO_DEV="" ISO_UUID="" ISO_FILE="" TARGETS=()
prepare() {
    [[ -d "$ISO_DIR" ]] || die "$ISO_DIR がありません"
    ISO_DEV=$(findmnt -n -o SOURCE --target "$ISO_DIR" 2>/dev/null | head -n 1)
    [[ -n "$ISO_DEV" ]] || die "$ISO_DIR がマウントされていません"
    ISO_UUID=$(sudo blkid -s UUID -o value "$ISO_DEV" 2>/dev/null || true)
    [[ -n "$ISO_UUID" ]] || die "$ISO_DIR パーティション ($ISO_DEV) の UUID を取得できません"
    ISO_FILE=$(ls "$ISO_DIR"/clonezilla-live-*.iso 2>/dev/null | LC_ALL=C sort | tail -n 1)
    [[ -n "$ISO_FILE" ]] || die "$ISO_DIR に clonezilla-live-*.iso がありません"
    # 対象: EFI (vfat の /boot/efi) + 別 /boot があればそれ + ルート
    TARGETS=()
    local efi_src efi_fs boot_src root_src
    efi_src=$(findmnt -n -o SOURCE /boot/efi 2>/dev/null | head -n 1 || true)
    efi_fs=$(findmnt -n -o FSTYPE /boot/efi 2>/dev/null | head -n 1 || true)
    [[ -n "$efi_src" && "$efi_fs" == "vfat" ]] && TARGETS+=("${efi_src%%\[*}")
    root_src=$(findmnt -n -o SOURCE / | head -n 1); root_src="${root_src%%\[*}"
    boot_src=$(findmnt -n -o SOURCE /boot 2>/dev/null | head -n 1 || true); boot_src="${boot_src%%\[*}"
    if [[ -n "$boot_src" && "$boot_src" != "$root_src" ]]; then
        TARGETS+=("$boot_src")
    fi
    TARGETS+=("$root_src")
}

# ---------- GRUB エントリーを書いて次回起動に予約 ----------
arm_boot() {
    local label="$1" ocs_run="$2"
    local iso_name params block tmp
    iso_name="/$(basename "$ISO_FILE")"
    # toram は必須: ISO のあるパーティションを読み書きマウントし直すため
    params="boot=live union=overlay username=user config components quiet noswap noeject nofastboot ip=frommedia locales=en_US.UTF-8 keyboard-layouts=NONE toram ocs_lang=en_US.UTF-8 ocs_live_batch=\"yes\" ocs_final_action=reboot ocs_prerun=\"mount $ISO_DEV /home/partimag\" ocs_live_run=\"$ocs_run\""
    block=$(cat <<EOF
$ENTRY_BEGIN
menuentry "$label" {
    insmod part_gpt
    insmod lvm
    insmod ext2
    insmod loopback
    insmod iso9660
    search --no-floppy --fs-uuid --set=isodev $ISO_UUID
    set isofile="$iso_name"
    loopback loop (\$isodev)\$isofile
    linux  (loop)/live/vmlinuz $params findiso=\$isofile
    initrd (loop)/live/initrd.img
}
$ENTRY_END
EOF
)
    [[ -f "$GRUB_CUSTOM" ]] || die "$GRUB_CUSTOM がありません"
    sudo mkdir -p "$BACKUP_DIR"
    sudo cp "$GRUB_CUSTOM" "$BACKUP_DIR/40_custom.bak.$(date +%Y%m%d_%H%M%S)"
    tmp=$(mktemp)
    # 既存の clonezilla-auto ブロックを取り除いてから新しいブロックを末尾へ
    awk -v b="$ENTRY_BEGIN" -v e="$ENTRY_END" '
        $0 == b { skip = 1; next }
        $0 == e { skip = 0; next }
        !skip { print }
    ' "$GRUB_CUSTOM" > "$tmp"
    printf '\n%s\n' "$block" >> "$tmp"
    sudo cp "$tmp" "$GRUB_CUSTOM"
    rm -f "$tmp"
    # grub-reboot (1回限りのブート選択) には GRUB_DEFAULT=saved が必要
    if ! grep -qs '^GRUB_DEFAULT=saved' "$GRUB_DEFAULT_FILE"; then
        if grep -qs '^GRUB_DEFAULT=' "$GRUB_DEFAULT_FILE"; then
            sudo sed -i 's/^GRUB_DEFAULT=.*/GRUB_DEFAULT=saved/' "$GRUB_DEFAULT_FILE"
        else
            echo 'GRUB_DEFAULT=saved' | sudo tee -a "$GRUB_DEFAULT_FILE" >/dev/null
        fi
        echo "注: GRUB_DEFAULT=saved に変更しました"
    fi
    sudo update-grub
    sudo grub-reboot "$label"
    echo
    echo "準備完了。再起動すると「$label」で起動し、Clonezilla Live が自動処理します。"
    echo "処理が終わると自動で再起動して通常起動に戻ります。途中で電源を切らないでください。"
    if confirm "今すぐ再起動しますか?"; then
        sudo reboot
    else
        echo "再起動は後で手動で行ってください (次回起動時に実行されます)。"
    fi
}

cmd_backup() {
    prepare
    local img_name ocs_run
    img_name="${IMAGE_PREFIX}-$(date +%Y-%m-%d)"
    [[ -d "$ISO_DIR/$img_name" ]] && img_name="${IMAGE_PREFIX}-$(date +%Y-%m-%d-%H%M%S)"
    echo "===== Clonezilla バックアップ ====="
    echo "保存先パーティション : $ISO_DEV ($ISO_DIR)"
    echo "イメージ名           : $img_name"
    echo "対象パーティション   : ${TARGETS[*]}"
    echo "使用ISO              : $ISO_FILE"
    echo "==================================="
    confirm "この内容でバックアップを予約しますか?" || die "キャンセルしました"
    ocs_run="ocs-sr -q2 -j2 -z1p -sc -p reboot -batch saveparts $img_name ${TARGETS[*]}"
    arm_boot "$BACKUP_LABEL" "$ocs_run"
}

cmd_restore() {
    prepare
    local -a images=()
    local d
    for d in "$ISO_DIR/$IMAGE_PREFIX"-*/; do
        [[ -d "$d" ]] && images+=("$(basename "$d")")
    done
    ((${#images[@]} > 0)) || die "$ISO_DIR に ${IMAGE_PREFIX}-* のバックアップイメージがありません"
    echo "===== Clonezilla リストア ====="
    echo "復元元パーティション : $ISO_DEV ($ISO_DIR)"
    echo "対象パーティション   : ${TARGETS[*]} (上書きされます)"
    echo "使用ISO              : $ISO_FILE"
    echo
    echo "イメージ一覧:"
    local i
    for i in "${!images[@]}"; do
        echo "  $((i + 1))) ${images[$i]}"
    done
    local sel image
    read -r -p "復元するイメージ番号 [${#images[@]}]: " sel
    sel="${sel:-${#images[@]}}"
    [[ "$sel" =~ ^[0-9]+$ ]] && ((sel >= 1 && sel <= ${#images[@]})) || die "番号が不正です: $sel"
    image="${images[$((sel - 1))]}"
    echo
    echo "警告: ${TARGETS[*]} の内容はイメージ「$image」の状態に上書きされます。"
    confirm "本当にリストアを予約しますか?" || die "キャンセルしました"
    local ocs_run="ocs-sr -g auto -k -scr -p reboot -batch restoreparts $image ${TARGETS[*]}"
    arm_boot "$RESTORE_LABEL" "$ocs_run"
}

cmd_install_shortcuts() {
    # スクリプト本体をホームへ置き、ショートカットから参照する
    local installed="$HOME/clonezilla-auto.sh"
    if [[ "$SELF" != "$installed" ]]; then
        cp "$SELF" "$installed"
        chmod +x "$installed"
        echo "スクリプトを $installed にコピーしました"
    fi
    local desktop
    desktop=$(xdg-user-dir DESKTOP 2>/dev/null || echo "$HOME/Desktop")
    mkdir -p "$desktop"
    local name label icon mode f
    for spec in "clonezilla-backup:Clonezilla バックアップ:drive-harddisk:backup" \
                "clonezilla-restore:Clonezilla リストア:edit-undo:restore"; do
        IFS=: read -r name label icon mode <<<"$spec"
        f="$desktop/$name.desktop"
        cat > "$f" <<EOF
[Desktop Entry]
Type=Application
Name=$label
Comment=Clonezilla Live ISO ループブートで自動${label#Clonezilla }する
Exec=$installed $mode
Icon=$icon
Terminal=true
Categories=System;
EOF
        chmod +x "$f"
        # Xfce の信頼確認ダイアログを出さない
        if command -v gio >/dev/null 2>&1; then
            gio set "$f" metadata::xfce-exe-checksum "$(sha256sum "$f" | cut -d' ' -f1)" 2>/dev/null || true
        fi
        echo "作成しました: $f"
    done
    echo "デスクトップのショートカットをダブルクリックするとターミナルが開き、確認後に予約・再起動します。"
}

case "${1:-}" in
    backup) cmd_backup ;;
    restore) cmd_restore ;;
    install-shortcuts) cmd_install_shortcuts ;;
    -h|--help|"") usage ;;
    *) usage >&2; die "不明なコマンド: $1" ;;
esac
