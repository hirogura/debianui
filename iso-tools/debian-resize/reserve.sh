#!/usr/bin/env bash
#
# reserve.sh - Debian (ext4ルート / LVM ルート) 用 ISO パーティション作成の「予約」
#
# cachy-ui の scripts/create-isopart.sh は Btrfs をオンライン縮小するが、
# ext4 はオンライン縮小できない (resize2fs(8): "shrink an unmounted file
# system")。そのため本スクリプトはオンラインでは縮小せず、
#   - initramfs への実行時フック (resize2fs/sfdisk 同梱) の設置
#   - /etc/debian-isopart/job への一回限りの作業指示の記録
# だけを行い、実際の縮小は次回起動時 initramfs (ルート未マウント) で行う。
#
# 使い方:
#   sudo ./reserve.sh 10G            # 10GiB の ISO パーティションを予約
#   sudo ./reserve.sh 10G --drop-swapfile
#   sudo ./reserve.sh 10G --replace-swap-partition
#        # ルートの後ろにある swap パーティションを削除し、再起動後に
#        # 同じ容量の /swapfile を作成して swap 方式を移行する
#   sudo ./reserve.sh 10G --recreate-swap-partition
#        # swap パーティションを削除し、ISO パーティションの後ろに同じ容量・
#        # 同じ UUID で swap パーティションを作り直す (ルート容量が増えない)
#   sudo ./reserve.sh 10G --keep-swap-partition
#        # ルートの後ろの swap パーティションはそのまま残し、ルートを縮小して
#        # 空いた場所 (ルートと swap の間) に ISO パーティションを作る
#        # (Debian 既定インストールの「ルート + 末尾 swap」構成向け)
#   sudo ./reserve.sh --dry-run 10G  # 計画だけ表示 (何もしない)
#   sudo ./reserve.sh --cancel       # 予約を取り消す (縮小前のみ)
#
set -euo pipefail
export LC_ALL=C

ISO_LABEL="iso"
ISO_MOUNT="/iso"
MIN_ISO_BYTES=$((2 * 1024 ** 3))
MARGIN_BYTES=$((2 * 1024 ** 3))   # FS最小サイズに対して残す余裕
JOB_DIR="/etc/debian-isopart"
JOB_FILE="$JOB_DIR/job"
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

die() { echo "エラー: $*" >&2; exit 1; }
human() { numfmt --to=iec "$1" 2>/dev/null || echo "${1}B"; }

# initramfs の中身一覧を表示するコマンドを選ぶ。
# dracut 環境には lsinitramfs が無く lsinitrd のみがあり、
# initramfs-tools 環境にはその逆があるため、生成方式に合わせて優先順位を付ける。
pick_initrd_list_cmd() {
    if [[ "$1" == "dracut" ]]; then
        if command -v lsinitrd >/dev/null 2>&1; then echo lsinitrd; return 0; fi
        if command -v lsinitramfs >/dev/null 2>&1; then echo lsinitramfs; return 0; fi
    else
        if command -v lsinitramfs >/dev/null 2>&1; then echo lsinitramfs; return 0; fi
        if command -v lsinitrd >/dev/null 2>&1; then echo lsinitrd; return 0; fi
    fi
    return 1
}

usage() {
    cat <<'EOF'
使い方:
    sudo ./reserve.sh [オプション] ISOパーティションサイズ
    sudo ./reserve.sh --cancel

オプション:
    --dry-run          計画だけ表示して終了
    --drop-swapfile    /etc/fstab の swap ファイルを削除してから予約
                       (無い場合は FS がその分小さくできないことがある)
    --replace-swap-partition
                       ルート (PV) の後ろにある swap パーティションを削除し、
                       再起動後に同じ容量の /swapfile を作成して fstab に登録する
                       (swap パーティションが後ろにあると予約できない場合用)
    --recreate-swap-partition
                       ルート (PV) の後ろにある swap パーティションを削除し、
                       ISO パーティションの後ろに同じ容量・同じ UUID で
                       swap パーティションを作り直す (/swapfile 方式と違い
                       ルート容量・バックアップ容量が増えない。休止状態も維持)
    --keep-swap-partition
                       ルート (PV) の後ろにある swap パーティションを残したまま、
                       ルートを縮小して空いた場所 (ルートと swap の間) に
                       ISO パーティションを作る。swap の位置・容量・UUID・
                       fstab・GRUB の resume= はすべてそのまま
                       (Debian 既定の「ルート + 末尾 swap」構成向け)
    --cancel           予約 (job) を削除。縮小が始まる前にのみ有効
    --yes              最終確認プロンプトを省略 (スクリプト実行用)
    -h, --help         この表示

例: sudo ./reserve.sh 20G
サイズ表記: 10G / 10GiB / 512M / 10.5G など
EOF
}

# サイズ文字列をバイト数に変換する (小数可)
parse_size() {
    local s="${1^^}" num unit mult
    s="${s//IB/}"; s="${s%B}"
    if [[ ! "$s" =~ ^([0-9]+(\.[0-9]+)?)([KMGT])?$ ]]; then
        return 1
    fi
    num="${s%[KMGT]}"; unit="${s##*[0-9]}"
    case "$unit" in
        K) mult=1024 ;;
        M) mult=$((1024 ** 2)) ;;
        G) mult=$((1024 ** 3)) ;;
        T) mult=$((1024 ** 4)) ;;
        "") mult=1 ;;
        *) return 1 ;;
    esac
    awk -v n="$num" -v m="$mult" 'BEGIN { printf "%d", n * m }'
}

main() {
    local size_arg="" dry_run=0 drop_swap=0 replace_swap_part=0 recreate_swap_part=0 keep_swap_part=0 cancel=0 yes_flag=0
    while (($#)); do
        case "$1" in
            -h|--help) usage; exit 0 ;;
            --dry-run) dry_run=1 ;;
            --drop-swapfile) drop_swap=1 ;;
            --replace-swap-partition) replace_swap_part=1 ;;
            --recreate-swap-partition) recreate_swap_part=1; replace_swap_part=1 ;;
            --keep-swap-partition) keep_swap_part=1 ;;
            --cancel) cancel=1 ;;
            --yes) yes_flag=1 ;;
            -*) die "不明なオプション: $1" ;;
            *) [[ -z "$size_arg" ]] || die "引数が多すぎます: $*"; size_arg="$1" ;;
        esac
        shift
    done

    ((EUID == 0)) || die "root で実行してください (sudo ./reserve.sh ...)"
    if ((keep_swap_part == 1 && replace_swap_part == 1)); then
        die "--keep-swap-partition は --replace-swap-partition / --recreate-swap-partition と併用できません"
    fi

    if ((cancel)); then
        [[ -f "$JOB_FILE" ]] || die "予約はありません: $JOB_FILE"
        cp -a "$JOB_FILE" "$JOB_FILE.cancelled.$(date +%Y%m%d-%H%M%S)"
        rm -f "$JOB_FILE"
        echo "予約を取り消しました (縮小はまだ実行されていません)。"
        echo "initramfs フックは残りますが、job が無いので次回起動では何もしません。"
        if [[ -f "$JOB_DIR/swapfile.bytes" ]]; then
            echo "swap パーティションは削除済みのため、次回起動時に /swapfile が作成されます (debian-isopart-swapfile サービス)。"
        fi
        exit 0
    fi

    [[ -n "$size_arg" ]] || { usage >&2; die "ISO パーティションのサイズを指定してください"; }
    local ISO_BYTES
    ISO_BYTES=$(parse_size "$size_arg") || die "サイズの形式が不正です: $size_arg"
    ((ISO_BYTES >= MIN_ISO_BYTES)) || die "ISO パーティションは $(human $MIN_ISO_BYTES) 以上にしてください"

    # ---------- initrd 生成方式の判定 (initramfs-tools / dracut) ----------
    # update-initramfs が dracut のラッパーになっている環境では、
    # /etc/initramfs-tools/hooks 等は無視されるため dracut モジュール方式に切り替える。
    local INITRD_GEN=""
    if command -v update-initramfs >/dev/null 2>&1 && grep -qs "adapted for dracut" "$(command -v update-initramfs)"; then
        INITRD_GEN=dracut
    elif [[ -f /usr/share/initramfs-tools/hook-functions ]] && command -v update-initramfs >/dev/null 2>&1; then
        INITRD_GEN=initramfs-tools
    elif command -v dracut >/dev/null 2>&1; then
        INITRD_GEN=dracut
    fi
    [[ -n "$INITRD_GEN" ]] || die "initramfs を再構築できません (update-initramfs / dracut が見つかりません)"
    # 中身検証コマンドは生成方式で異なる (dracut: lsinitrd / initramfs-tools: lsinitramfs)
    local INITRD_LIST_CMD=""
    INITRD_LIST_CMD=$(pick_initrd_list_cmd "$INITRD_GEN" || true)
    [[ -n "$INITRD_LIST_CMD" ]] || die "initramfs の検証コマンド (lsinitrd / lsinitramfs) が見つかりません"
    if [[ "$INITRD_GEN" == "dracut" ]]; then
        for c in lsblk sfdisk resize2fs dumpe2fs blkid findmnt; do
            command -v "$c" >/dev/null || die "コマンドが見つかりません: $c"
        done
        command -v dracut >/dev/null || die "dracut コマンドが見つかりません"
        [[ -d /usr/lib/dracut/modules.d ]] || die "/usr/lib/dracut/modules.d がありません"
    else
        for c in lsblk sfdisk resize2fs dumpe2fs blkid findmnt update-initramfs; do
            command -v "$c" >/dev/null || die "コマンドが見つかりません: $c (initramfs-tools 環境で実行してください)"
        done
        [[ -d /etc/initramfs-tools/scripts ]] || die "/etc/initramfs-tools がありません (initramfs-tools 専用の仕組みです)"
    fi

    # ---------- 現在のルートを確認 ----------
    local ROOT_SRC ROOT_SRC_RAW ROOT_FSTYPE ROOT_UUID
    ROOT_SRC_RAW=$(findmnt -n -o SOURCE /)
    ROOT_SRC=$(readlink -f "$ROOT_SRC_RAW")
    ROOT_FSTYPE=$(findmnt -n -o FSTYPE /)
    [[ "$ROOT_FSTYPE" == "ext4" ]] || die "ルート FS が ext4 ではありません ($ROOT_FSTYPE)。この予約方式は ext4 専用です"
    ROOT_UUID=$(blkid -s UUID -o value "$ROOT_SRC" 2>/dev/null || lsblk -ndo UUID "$ROOT_SRC")
    [[ -n "$ROOT_UUID" ]] || die "ルートの UUID を取得できませんでした"

    [[ ! -f "$JOB_FILE" ]] || die "すでに予約があります ($JOB_FILE)。再起動するか --cancel してください"
    if grep -qE "^[^#]*[[:space:]]${ISO_MOUNT}[[:space:]]" /etc/fstab 2>/dev/null; then
        die "/etc/fstab に ${ISO_MOUNT} のエントリが既にあります"
    fi

    # ---------- ルートの形態 (通常パーティション / LVM) ----------
    # LVM の場合は「ルート LV を保持する単一 PV パーティション」を縮小対象にする。
    # 複数 PV・スナップショット・シンプールには未対応 (安全に停止する)。
    local MODE=plain VG_NAME="" LV_NAME="" LV_PATH="" PV_NODE="" PV_PART=""
    local LV_BYTES=0 OTHER_LV_BYTES=0 PE_SIZE_BYTES=0 PE_START_BYTES=0 LV_NEW_BYTES=0 PV_NEW_BYTES=0
    if command -v lvs >/dev/null 2>&1; then
        VG_NAME=$(lvs --noheadings --separator ' ' -o vg_name "$ROOT_SRC_RAW" 2>/dev/null | head -1 | tr -d '[:space:]' || true)
        LV_NAME=$(lvs --noheadings --separator ' ' -o lv_name "$ROOT_SRC_RAW" 2>/dev/null | head -1 | tr -d '[:space:]' || true)
    fi
    if [[ -n "$VG_NAME" && -n "$LV_NAME" ]]; then
        MODE=lvm
        for c in lvs pvs vgs lvresize pvresize; do
            command -v "$c" >/dev/null || die "LVM ルートですがコマンドが見つかりません: $c (lvm2 パッケージが必要です)"
        done
        LV_PATH=$(lvs --noheadings -o lv_path "$ROOT_SRC_RAW" 2>/dev/null | head -1 | tr -d '[:space:]')
        local origins first_chars pv_list
        origins=$(lvs --noheadings --select "vgname=$VG_NAME" -o origin 2>/dev/null | tr -d '[:space:]' | grep -v '^-' || true)
        [[ -z "$origins" ]] || die "VG $VG_NAME にスナップショット (origin: $origins) があるため対象外です"
        first_chars=$(lvs --noheadings --select "vgname=$VG_NAME" -o lv_attr 2>/dev/null | awk '{print substr($1,1,1)}')
        if grep -qE '^[tTsS]' <<<"$first_chars"; then
            die "VG $VG_NAME にシンプール/スナップショット属性の LV があるため対象外です"
        fi
        pv_list=$(pvs --noheadings --select "vgname=$VG_NAME" -o pv_name 2>/dev/null | grep -v '^[[:space:]]*$' || true)
        [[ -n "$pv_list" ]] || die "VG $VG_NAME の PV を特定できませんでした"
        if [[ "$pv_list" == *$'\n'* ]]; then
            die "VG $VG_NAME に複数の PV があるため対象外です (PV を1つにまとめてください)"
        fi
        PV_NODE=$(echo "$pv_list" | tr -d '[:space:]')
        [[ "$(lsblk -ndo TYPE "$PV_NODE" 2>/dev/null | head -1)" == "part" ]] || \
            die "PV $PV_NODE がパーティションではないため対象外です (ディスク全体 PV 等)"
        local _pv_disk_name
        _pv_disk_name=$(lsblk -ndo PKNAME "$PV_NODE" | head -1)
        PV_PART="$(basename "$PV_NODE")"; PV_PART="${PV_PART#$_pv_disk_name}"; PV_PART="${PV_PART#p}"
        [[ "$PV_PART" =~ ^[0-9]+$ ]] || die "PV パーティション番号を特定できませんでした: $PV_NODE"
        PE_SIZE_BYTES=$(vgs --noheadings --select "vgname=$VG_NAME" -o vg_extent_size --units b --nosuffix 2>/dev/null | head -1 | tr -d '[:space:]')
        PE_START_BYTES=$(pvs --noheadings -o pe_start --units b --nosuffix "$PV_NODE" 2>/dev/null | head -1 | tr -d '[:space:]')
        LV_BYTES=$(lvs --noheadings -o lv_size --units b --nosuffix "$ROOT_SRC_RAW" 2>/dev/null | head -1 | tr -d '[:space:]')
        [[ "$PE_SIZE_BYTES" =~ ^[0-9]+$ && "$LV_BYTES" =~ ^[0-9]+$ ]] || die "LVM サイズ情報 (PE/LV) を取得できませんでした"
        [[ "$PE_START_BYTES" =~ ^[0-9]+$ ]] || PE_START_BYTES=0
        OTHER_LV_BYTES=$(lvs --noheadings --select "vgname=$VG_NAME" -o lv_name,lv_size --units b --nosuffix 2>/dev/null \
            | awk -v me="$LV_NAME" '$1 != me {s += $2} END {print s+0}')
    fi

    # ---------- ディスク/パーティション形状 ----------
    # ROOT_START/ROOT_SECTORS は「縮小対象パーティション」を表す
    # (plain: ルートパーティション / lvm: PV パーティション)。
    local DISK_NAME PART_NAME ROOT_PART DISK ROOT_START ROOT_SECTORS DISK_SECTORS SECTOR_SIZE PTTYPE BLOCK_SIZE
    local SHAPE_SRC="$ROOT_SRC"
    [[ "$MODE" == "lvm" ]] && SHAPE_SRC="$PV_NODE"
    DISK_NAME=$(lsblk -ndo PKNAME "$SHAPE_SRC" | head -1)
    [[ -n "$DISK_NAME" ]] || die "ルートの親ディスクを特定できませんでした"
    DISK="/dev/$DISK_NAME"
    PART_NAME=$(basename "$SHAPE_SRC")
    if [[ "$MODE" == "lvm" ]]; then
        ROOT_PART="$PV_PART"
    else
        ROOT_PART="${PART_NAME#$DISK_NAME}"; ROOT_PART="${ROOT_PART#p}"
    fi
    [[ "$ROOT_PART" =~ ^[0-9]+$ ]] || die "パーティション番号を特定できませんでした: $PART_NAME"
    ROOT_START=$(cat "/sys/block/$DISK_NAME/$PART_NAME/start")
    ROOT_SECTORS=$(cat "/sys/block/$DISK_NAME/$PART_NAME/size")
    DISK_SECTORS=$(cat "/sys/block/$DISK_NAME/size")
    SECTOR_SIZE=$(cat "/sys/block/$DISK_NAME/queue/logical_block_size" 2>/dev/null || echo 512)
    PTTYPE=$(lsblk -ndo PTTYPE "$DISK" | head -1)
    [[ "$PTTYPE" == "gpt" ]] || die "GPT 以外のディスクは対象外です (PTTYPE=$PTTYPE)"
    BLOCK_SIZE=$(stat -f -c %S /)

    # ルートがディスク最後のパーティションであること (開始順ではなく終端順)
    # 例外: 後ろにあるのが swap パーティションのみの場合。
    #   --replace-swap-partition / --recreate-swap-partition: 予約の確定時に削除する
    #   --keep-swap-partition: そのまま残し、ルート縮小で空いた場所に ISO を作る
    local ROOT_END=$((ROOT_START + ROOT_SECTORS - 1)) pdir pname pend pfstype
    local -a TRAILING_SWAP_NODES=() TRAILING_SWAP_NUMS=()
    local TRAILING_SWAP_BYTES=0 pnum TRAILING_SWAP_UUID="" TRAILING_SWAP_LABEL=""
    for pdir in /sys/block/$DISK_NAME/*/; do
        [[ -f "$pdir/size" && -f "$pdir/start" ]] || continue
        pname=$(basename "$pdir")
        [[ "$pname" == "${DISK_NAME}p"* || "$pname" == "${DISK_NAME}"[0-9]* ]] || continue
        pend=$(( $(cat "$pdir/start") + $(cat "$pdir/size") - 1 ))
        ((pend <= ROOT_END)) && continue
        pfstype=$(lsblk -ndo FSTYPE "/dev/$pname" 2>/dev/null | head -1)
        if [[ "$pfstype" == "swap" ]]; then
            pnum="${pname#$DISK_NAME}"; pnum="${pnum#p}"
            TRAILING_SWAP_NODES+=("/dev/$pname")
            TRAILING_SWAP_NUMS+=("$pnum")
            if [[ -z "$TRAILING_SWAP_UUID" ]]; then
                TRAILING_SWAP_UUID=$(blkid -s UUID -o value "/dev/$pname" 2>/dev/null || true)
                TRAILING_SWAP_LABEL=$(blkid -s LABEL -o value "/dev/$pname" 2>/dev/null || true)
            fi
            TRAILING_SWAP_BYTES=$((TRAILING_SWAP_BYTES + $(cat "$pdir/size") * SECTOR_SIZE))
        else
            die "縮小対象 ($PART_NAME) の後ろにパーティション $pname (FSTYPE=${pfstype:-不明}) があります。後半に ISO を作れません"
        fi
    done
    if ((${#TRAILING_SWAP_NODES[@]} > 0)) && ((replace_swap_part == 0 && keep_swap_part == 0)); then
        die "縮小対象 ($PART_NAME) の後ろに swap パーティション ${TRAILING_SWAP_NODES[*]} があります。--keep-swap-partition を付けると swap を残したままルートと swap の間に ISO を作れます (他に --replace-swap-partition / --recreate-swap-partition もあります)"
    fi
    if ((keep_swap_part == 1)) && ((${#TRAILING_SWAP_NODES[@]} == 0)); then
        die "--keep-swap-partition が指定されましたが、縮小対象 ($PART_NAME) の後ろに swap パーティションがありません (オプション無しで予約できます)"
    fi

    # カーネルコマンドラインの resume= (休止状態からの復帰先) の扱い。
    # Debian インストーラーは swap パーティションを resume=UUID=... として
    # GRUB_CMDLINE_LINUX_DEFAULT に書くため、--replace-swap-partition で
    # その swap を削除する場合は resume= もあわせて外せば問題ない。
    # 削除しないデバイスが resume 先の場合は、休止イメージから古い FS 状態へ
    # 復帰して縮小結果を壊す恐れがあるため中止する。
    local RESUME_SPEC="" RESUME_NODE="" RESUME_ON_DELETED_SWAP=0
    RESUME_SPEC=$(tr ' ' '\n' < /proc/cmdline | sed -n 's/^resume=//p' | head -n 1)
    if [[ -n "$RESUME_SPEC" ]]; then
        case "$RESUME_SPEC" in
            UUID=*) RESUME_NODE=$(blkid -U "${RESUME_SPEC#UUID=}" 2>/dev/null || true) ;;
            LABEL=*) RESUME_NODE=$(blkid -L "${RESUME_SPEC#LABEL=}" 2>/dev/null || true) ;;
            /dev/*) RESUME_NODE=$(readlink -f "$RESUME_SPEC" 2>/dev/null || echo "$RESUME_SPEC") ;;
        esac
        local _swap_node
        for _swap_node in "${TRAILING_SWAP_NODES[@]:-}"; do
            [[ -n "$_swap_node" && "$RESUME_NODE" == "$_swap_node" ]] && RESUME_ON_DELETED_SWAP=1
        done
        if ((RESUME_ON_DELETED_SWAP == 1 && keep_swap_part == 1)); then
            : # swap を残すため resume= はそのまま。ただし休止イメージから古い FS 状態へ
              # 復帰しないよう、予約時と起動時 (premount) に swap を初期化して無効化する
        elif ((RESUME_ON_DELETED_SWAP == 1 && recreate_swap_part == 1)); then
            : # 同じ UUID で swap を作り直すため resume= はそのまま使える
        elif ((RESUME_ON_DELETED_SWAP == 1 && replace_swap_part == 1)); then
            : # 削除する swap が resume 先。予約時に GRUB の resume= を外す
        elif ((RESUME_ON_DELETED_SWAP == 1)); then
            die "カーネルコマンドラインの resume=$RESUME_SPEC は末尾の swap パーティション ($RESUME_NODE) を指しています。--keep-swap-partition (swap を残す) か --replace-swap-partition (swap 削除とあわせて GRUB の resume= も外す) を付けて予約できます"
        else
            die "カーネルコマンドラインに resume=$RESUME_SPEC があります。削除対象ではないデバイスが休止状態の復帰先のため、このままでは縮小できません。休止状態を使わない場合は /etc/default/grub の GRUB_CMDLINE_LINUX_DEFAULT から resume=... を外して update-grub し、再起動してから再実行してください"
        fi
    fi
    # --keep-swap-partition で resume 先 swap の休止イメージを無効化するための情報
    local RESUME_SWAP_NODE="" RESUME_SWAP_UUID="" RESUME_SWAP_LABEL=""
    if ((keep_swap_part == 1 && RESUME_ON_DELETED_SWAP == 1)); then
        RESUME_SWAP_NODE="$RESUME_NODE"
        RESUME_SWAP_UUID=$(blkid -s UUID -o value "$RESUME_NODE" 2>/dev/null || true)
        RESUME_SWAP_LABEL=$(blkid -s LABEL -o value "$RESUME_NODE" 2>/dev/null || true)
    fi
    if ((recreate_swap_part == 1)) && ((${#TRAILING_SWAP_NODES[@]} == 0)); then
        die "--recreate-swap-partition が指定されましたが、縮小対象 ($PART_NAME) の後ろに swap パーティションがありません"
    fi
    # /swapfile 方式に置き換える容量 (MiB 単位に切り捨て)。
    # swap パーティションを作り直す場合は swapfile を作らない。
    local SWAPFILE_BYTES=0
    if ((${#TRAILING_SWAP_NODES[@]} > 0)) && ((recreate_swap_part == 0 && keep_swap_part == 0)); then
        SWAPFILE_BYTES=$((TRAILING_SWAP_BYTES / 1024 / 1024 * 1024 * 1024))
        ((SWAPFILE_BYTES > 0)) || die "swap パーティションの容量を特定できませんでした"
    fi
    if lsblk -rno NAME,LABEL "$DISK" | awk -v l="$ISO_LABEL" '$2 == l' | grep -q .; then
        die "ラベル「$ISO_LABEL」のパーティションが既に存在します"
    fi

    # swap ファイル検出 (この VM は /swap/swap 2GiB)
    local SWAP_SRC=""
    SWAP_SRC=$(awk '$3 == "swap" && $1 ~ /^\// && $1 !~ /^\/dev\// {print $1; exit}' /etc/fstab 2>/dev/null || true)

    # ---------- 容量計算 ----------
    local ALIGN=$((1024 * 1024 / SECTOR_SIZE))
    local ISO_SECTORS=$(( (ISO_BYTES / SECTOR_SIZE + ALIGN - 1) / ALIGN * ALIGN ))
    local ROOT_NEW_SECTORS=$(( (ROOT_SECTORS - ISO_SECTORS - ALIGN) / ALIGN * ALIGN ))
    local ISO_START=$((ROOT_START + ROOT_NEW_SECTORS + ALIGN))
    local ISO_END=$((ISO_START + ISO_SECTORS - 1))
    local ROOT_NEW_BYTES=$((ROOT_NEW_SECTORS * SECTOR_SIZE))
    local ROOT_NEW_BLOCKS=$((ROOT_NEW_BYTES / BLOCK_SIZE))
    ((ROOT_NEW_SECTORS > 0)) || die "ISO サイズが大きすぎます"
    if [[ "$MODE" == "lvm" ]]; then
        # ROOT_NEW_SECTORS/ROOT_NEW_BYTES (上記) は PV の新サイズ。
        # LV/FS の新サイズは ISO 分だけ LV を縮める (PE サイズ単位に切り捨て)。
        PV_NEW_BYTES=$((ROOT_NEW_SECTORS * SECTOR_SIZE))
        LV_NEW_BYTES=$(( (LV_BYTES - ISO_SECTORS * SECTOR_SIZE) / PE_SIZE_BYTES * PE_SIZE_BYTES ))
        ((LV_NEW_BYTES > 0)) || die "ISO サイズが大きすぎます (LV を保持できません)"
        ((LV_NEW_BYTES + OTHER_LV_BYTES + PE_SIZE_BYTES <= PV_NEW_BYTES - PE_START_BYTES)) || \
            die "ISO サイズが大きすぎます: 縮小後の PV ($(human $PV_NEW_BYTES)) に全 LV (ルート縮小後 $(human $LV_NEW_BYTES) + その他 $(human $OTHER_LV_BYTES)) が収まりません"
        ROOT_NEW_BYTES=$LV_NEW_BYTES
        ROOT_NEW_BLOCKS=$((ROOT_NEW_BYTES / BLOCK_SIZE))
    fi
    ((ISO_END <= DISK_SECTORS - 34)) || die "ディスク後端 (GPT バックアップ領域) に収まりません"

    # swap パーティションを作り直す場合の配置 (ISO の後ろ、ディスク末尾側)。
    # 元の容量を基本とし、収まらない分だけ切り詰める (アライメント分)。
    local SWAP_START=0 SWAP_SECTORS=0
    if ((recreate_swap_part == 1)); then
        SWAP_START=$(( (ISO_END + 1 + ALIGN - 1) / ALIGN * ALIGN ))
        local _swap_avail=$((DISK_SECTORS - 34 - SWAP_START + 1))
        local _swap_want=$((TRAILING_SWAP_BYTES / SECTOR_SIZE))
        SWAP_SECTORS=$_swap_want
        ((SWAP_SECTORS > _swap_avail)) && SWAP_SECTORS=$_swap_avail
        SWAP_SECTORS=$((SWAP_SECTORS / ALIGN * ALIGN))
        ((SWAP_SECTORS * SECTOR_SIZE >= 512 * 1024 * 1024)) || \
            die "swap パーティションを作り直す空きが不足します (ISO サイズを小さくしてください)"
    fi

    # swap パーティションを swap ファイルに置き換える場合、縮小後のルートに
    # swap ファイル分の空き (と余裕) が残ることを確認する
    if ((SWAPFILE_BYTES > 0)); then
        local ROOT_USED_BYTES
        ROOT_USED_BYTES=$(df -B1 --output=used / | tail -1)
        if ((ROOT_NEW_BYTES - ROOT_USED_BYTES < SWAPFILE_BYTES + 512 * 1024 * 1024)); then
            die "swap ファイル ($(human $SWAPFILE_BYTES)) を置く空きが縮小後のルートに不足します (縮小後サイズ $(human $ROOT_NEW_BYTES) - 使用量 $(human $ROOT_USED_BYTES))。ISO サイズを小さくするか、不要なファイルを削除してから再実行してください"
        fi
    fi

    # swap ファイルを落とす場合のみ、見積もる前に削除する (明示オプション時だけ)
    if ((drop_swap)) && [[ -n "$SWAP_SRC" && -f "$SWAP_SRC" ]]; then
        if ((dry_run)); then
            echo "※ --dry-run: swap ファイル $SWAP_SRC を削除する予定です (実際には削除しません)"
        else
            local ans
            if ((yes_flag)); then
                ans=yes
            else
                read -r -p "swap ファイル $SWAP_SRC を削除して fstab から外します。よろしいですか? [yes/N]: " ans
            fi
            case "${ans,,}" in
                yes|y) ;;
                *) die "キャンセルしました" ;;
            esac
            cp -a /etc/fstab "/etc/fstab.bak.$(date +%Y%m%d-%H%M%S)"
            swapoff "$SWAP_SRC" 2>/dev/null || true
            rm -f "$SWAP_SRC"
            awk -v s="$SWAP_SRC" '$1 != s' /etc/fstab > /etc/fstab.tmp && cat /etc/fstab.tmp > /etc/fstab && rm -f /etc/fstab.tmp
            sync
            SWAP_SRC=""
            echo "swap ファイルを削除しました"
        fi
    fi

    # 最小 FS サイズの見積り (マウント中は失敗することがある。その場合は起動時にも再確認する)
    local MIN_BLOCKS="" MARGIN_BLOCKS=$(( (MARGIN_BYTES + BLOCK_SIZE - 1) / BLOCK_SIZE ))
    MIN_BLOCKS=$(resize2fs -P "$ROOT_SRC" 2>/dev/null | awk '/^Estimated minimum/{print $NF}' || true)
    if [[ "$MIN_BLOCKS" =~ ^[0-9]+$ ]]; then
        if ((ROOT_NEW_BLOCKS < MIN_BLOCKS + MARGIN_BLOCKS)); then
            # 現在の使用状況で指定できる ISO サイズの上限を割り出して案内する
            # (plain: ルートパーティション全体 / lvm: LV 全体から必要量を引いた残り)
            local CUR_BYTES=$((ROOT_SECTORS * SECTOR_SIZE))
            if [[ "$MODE" == "lvm" ]]; then
                CUR_BYTES=$LV_BYTES
            fi
            local MAX_ISO_BYTES=$((CUR_BYTES - (MIN_BLOCKS + MARGIN_BLOCKS) * BLOCK_SIZE))
            if ((MAX_ISO_BYTES < 0)); then MAX_ISO_BYTES=0; fi
            local MAX_ISO_GIB=$((MAX_ISO_BYTES / 1024 / 1024 / 1024))
            die "FS を $(human $ROOT_NEW_BYTES) まで縮められません (最小 $(human $((MIN_BLOCKS * BLOCK_SIZE))) + 余裕 $(human $MARGIN_BYTES) が必要)。現在の使用状況で指定できる ISO サイズは最大 ${MAX_ISO_GIB}GiB 程度です。swap ファイルの削除 (--drop-swapfile) や e4defrag / による断片化解消も検討してください"
        fi
    else
        echo "警告: resize2fs -P をマウント中に実行できませんでした。次回起動時に再確認します"
        local USED_BYTES
        USED_BYTES=$(df -B1 --output=used / | tail -1)
        if ((ROOT_NEW_BYTES < USED_BYTES + MARGIN_BYTES)); then
            local CUR_BYTES2=$((ROOT_SECTORS * SECTOR_SIZE))
            if [[ "$MODE" == "lvm" ]]; then
                CUR_BYTES2=$LV_BYTES
            fi
            local MAX_ISO_BYTES2=$((CUR_BYTES2 - USED_BYTES - MARGIN_BYTES))
            if ((MAX_ISO_BYTES2 < 0)); then MAX_ISO_BYTES2=0; fi
            local MAX_ISO_GIB2=$((MAX_ISO_BYTES2 / 1024 / 1024 / 1024))
            die "使用量 ($(human "$USED_BYTES")) + 余裕 ($(human $MARGIN_BYTES)) が必要です。現在の使用状況で指定できる ISO サイズは最大 ${MAX_ISO_GIB2}GiB 程度です。swap ファイルの削除 (--drop-swapfile) も検討してください"
        fi
    fi

    echo
    echo "===== 予約内容 (次回起動時に initramfs で実行) ====="
    echo "ディスク          : $DISK ($(human $((DISK_SECTORS * SECTOR_SIZE))))"
    if [[ "$MODE" == "lvm" ]]; then
        echo "モード            : LVM (VG=$VG_NAME, ルート LV=$LV_NAME, PV=$PV_NODE)"
        echo "縮小するルート LV  : $LV_PATH (ext4, UUID=$ROOT_UUID)"
        echo "  現在 (LV)        : $(human $LV_BYTES)"
        echo "  縮小後 (LV/FS)   : $(human $LV_NEW_BYTES) (${ROOT_NEW_BLOCKS} blocks)"
        echo "  その他 LV 合計   : $(human $OTHER_LV_BYTES) (そのまま保持)"
        echo "縮小する PV       : $PV_NODE 現在 $(human $((ROOT_SECTORS * SECTOR_SIZE))) → 縮小後 $(human $PV_NEW_BYTES)"
    else
        echo "縮小するルート     : $ROOT_SRC (ext4, UUID=$ROOT_UUID)"
        echo "  現在              : $(human $((ROOT_SECTORS * SECTOR_SIZE)))"
        echo "  縮小後            : $(human $ROOT_NEW_BYTES) (${ROOT_NEW_BLOCKS} blocks)"
    fi
    echo "作成する ISO      : 後半 ${ISO_START}s-${ISO_END}s ($(human $((ISO_SECTORS * SECTOR_SIZE))), ext4 ラベル: $ISO_LABEL)"
    echo "マウント先 (次回)  : $ISO_MOUNT (fstab に UUID で登録)"
    if ((SWAPFILE_BYTES > 0)); then
        echo "swap の置き換え   : swap パーティション ${TRAILING_SWAP_NODES[*]} を予約確定時に削除し、"
        echo "                    再起動後に同じ容量 $(human $SWAPFILE_BYTES) の /swapfile を作成して fstab に登録します"
        if ((RESUME_ON_DELETED_SWAP == 1)); then
            echo "                    あわせて GRUB の resume=$RESUME_SPEC を外し (update-grub)、"
            echo "                    initramfs の resume 設定も無効化します (休止状態は使えなくなります)"
        fi
    fi
    if ((recreate_swap_part == 1)); then
        echo "swap の作り直し   : swap パーティション ${TRAILING_SWAP_NODES[*]} を予約確定時に削除し、"
        echo "                    再起動時に ISO パーティションの後ろへ $(human $((SWAP_SECTORS * SECTOR_SIZE))) の"
        echo "                    swap パーティションを作り直します (UUID は元のまま: ${TRAILING_SWAP_UUID:-新規})"
        echo "                    ルート容量は増えず、休止状態 (resume=) もそのまま使えます"
    fi
    if ((keep_swap_part == 1)); then
        echo "swap の保持       : swap パーティション ${TRAILING_SWAP_NODES[*]} はそのまま残します"
        echo "                    (位置・容量・UUID・fstab・GRUB の resume= は変更しません)"
        if [[ -n "$RESUME_SWAP_NODE" ]]; then
            echo "                    休止イメージから古い状態へ復帰しないよう、予約時と再起動時に"
            echo "                    $RESUME_SWAP_NODE を同じ UUID で初期化します (予約後は再起動完了まで"
            echo "                    休止状態を使わないでください。使った場合、そのセッションは破棄されます)"
        fi
    fi
    [[ -n "$SWAP_SRC" ]] && echo "swap ファイル       : $SWAP_SRC はそのまま残します (縮小の妨げになる場合は起動時に中止)"
    echo "=================================================="

    if ((dry_run)); then
        echo "--dry-run のため何も変更しません"
        exit 0
    fi

    if ((yes_flag)); then
        echo "(--yes のため確認を省略します)"
    else
        read -r -p "この内容で予約してよいですか? [yes/N]: " ans
        case "${ans,,}" in
            yes|y) ;;
            *) die "キャンセルしました" ;;
        esac
    fi

    # ---------- バックアップ ----------
    mkdir -p "$JOB_DIR" /root/debian-isopart
    local STAMP=$(date +%Y%m%d-%H%M%S)
    sfdisk -d "$DISK" > "/root/debian-isopart/partition-table.$STAMP.txt"
    cp -a "/root/debian-isopart/partition-table.$STAMP.txt" "$JOB_DIR/partition-table.before.txt"
    cp -a /etc/fstab "/root/debian-isopart/fstab.$STAMP"
    echo "パーティションテーブルをバックアップしました:"
    echo "  /root/debian-isopart/partition-table.$STAMP.txt"

    # ---------- initramfs フックを設置して再構築 ----------
    if [[ "$INITRD_GEN" == "dracut" ]]; then
        local mod_setup_src="$SCRIPT_DIR/dracut-module-setup.sh"
        local mod_wrapper_src="$SCRIPT_DIR/dracut-premount-wrapper.sh"
        local mod_premount_src="$SCRIPT_DIR/dracut-premount.sh"
        [[ -f "$mod_setup_src" && -f "$mod_wrapper_src" && -f "$mod_premount_src" ]] || \
            die "dracut モジュールファイルが見つかりません: $SCRIPT_DIR"
        local mod_dst=/usr/lib/dracut/modules.d/99debian-isopart
        if [[ -e "$mod_dst/module-setup.sh" ]]; then
            cp -a "$mod_dst" "/root/debian-isopart/99debian-isopart.bak.$STAMP"
        fi
        mkdir -p "$mod_dst"
        install -m 0755 "$mod_setup_src" "$mod_dst/module-setup.sh"
        install -m 0755 "$mod_wrapper_src" "$mod_dst/debian-isopart-wrapper.sh"
        install -m 0755 "$mod_premount_src" "$mod_dst/debian-isopart-premount.sh"
        # 明示的なモジュール一覧設定がある環境でも確実に含まれるよう drop-in を置く
        local dracut_conf_dst=/etc/dracut.conf.d/99-debian-isopart.conf
        local dracut_conf_content='add_dracutmodules+=" debian-isopart "'
        if [[ -e "$dracut_conf_dst" ]] && ! grep -qs debian-isopart "$dracut_conf_dst"; then
            cp -a "$dracut_conf_dst" "/root/debian-isopart/99-debian-isopart.conf.bak.$STAMP"
        fi
        if [[ ! -e "$dracut_conf_dst" ]] || ! grep -qs debian-isopart "$dracut_conf_dst"; then
            echo "$dracut_conf_content" > "$dracut_conf_dst"
        fi
    else
        local hook_src="$SCRIPT_DIR/initramfs-hook" premount_src="$SCRIPT_DIR/initramfs-local-premount"
        [[ -f "$hook_src" && -f "$premount_src" ]] || die "フックファイルが見つかりません: $SCRIPT_DIR"
        local hook_dst=/etc/initramfs-tools/hooks/debian-isopart
        local premount_dst=/etc/initramfs-tools/scripts/local-premount/debian-isopart
        for pair in "$hook_src:$hook_dst" "$premount_src:$premount_dst"; do
            local src="${pair%%:*}" dst="${pair##*:}"
            if [[ -e "$dst" ]] && ! cmp -s "$src" "$dst"; then
                # バックアップは scripts/hooks ディレクトリ内には置かない
                # (initramfs-tools が全ファイルをスクリプトとして取り込むため)
                cp -a "$dst" "/root/debian-isopart/$(basename "$dst").bak.$STAMP"
            fi
            install -m 0755 "$src" "$dst"
            # 旧方式で残った .bak.* があれば取り除く (initramfs への混入防止)
            rm -f "${dst}".bak.*
        done
    fi

    # swap パーティションを削除する場合、initramfs 再構築の前に resume 設定を
    # 無効化する。再構築後に書くと、今回の initramfs に旧 UUID が残って
    # local-premount/resume がデバイスを探し約30秒起動が遅れる。
    if ((recreate_swap_part == 1)) && [[ -n "$TRAILING_SWAP_UUID" ]]; then
        # 同じ UUID で swap を作り直すため、resume 設定はその UUID を指したままにする
        mkdir -p /etc/initramfs-tools/conf.d
        printf 'RESUME=UUID=%s\n' "$TRAILING_SWAP_UUID" > /etc/initramfs-tools/conf.d/resume
    fi
    if ((SWAPFILE_BYTES > 0)); then
        mkdir -p /etc/initramfs-tools/conf.d
        printf 'RESUME=none\n' > /etc/initramfs-tools/conf.d/resume
        if ((RESUME_ON_DELETED_SWAP == 1)); then
            echo ">>> GRUB の resume=$RESUME_SPEC を外します (削除する swap が復帰先のため)..."
            local grub_file
            for grub_file in /etc/default/grub /etc/default/grub.d/*.cfg; do
                [[ -f "$grub_file" ]] || continue
                grep -qs 'resume=' "$grub_file" || continue
                cp -a "$grub_file" "/root/debian-isopart/$(basename "$grub_file").bak.$STAMP"
                sed -i -E "s/([=\"'])resume=[^[:space:]\"']*[[:space:]]*/\1/; s/[[:space:]]resume=[^[:space:]\"']*//g" "$grub_file"
                echo "  $grub_file から resume= を除去しました (バックアップ: /root/debian-isopart/$(basename "$grub_file").bak.$STAMP)"
            done
            if command -v update-grub >/dev/null 2>&1; then
                update-grub || die "update-grub に失敗しました (GRUB 設定を確認してください)"
            elif command -v grub-mkconfig >/dev/null 2>&1; then
                grub-mkconfig -o /boot/grub/grub.cfg || die "grub-mkconfig に失敗しました (GRUB 設定を確認してください)"
            else
                echo "警告: update-grub / grub-mkconfig が見つかりません。手動で GRUB 設定を再生成してください"
            fi
        fi
    fi

    echo ">>> initramfs を再構築中 (全カーネル分)..."
    if command -v update-initramfs >/dev/null 2>&1; then
        update-initramfs -u -k all
    else
        local _kv_ok=1 _kvd _kver
        for _kvd in /lib/modules/*/; do
            [[ -d "$_kvd" ]] || continue
            _kver=$(basename "$_kvd")
            dracut -f "/boot/initrd.img-$_kver" "$_kver" || _kv_ok=0
        done
        ((_kv_ok == 1)) || die "dracut による initramfs 再構築に失敗しました"
    fi

    # 再構築後の initramfs に必要なものが入ったか検証する
    # lsinitrd / lsinitramfs の出力はどちらも「権限 ... パス」形式の一覧なので共通の grep で判定できる
    [[ -n "$INITRD_LIST_CMD" ]] || die "initramfs の検証コマンド (lsinitrd / lsinitramfs) が見つかりません"
    local img ok=0 found=0
    for img in /boot/initrd.img-*; do
        [[ -f "$img" ]] || continue
        found=1
        local listing
        listing=$("$INITRD_LIST_CMD" "$img" 2>/dev/null || true)
        local need_ok=1
        if [[ "$INITRD_GEN" == "dracut" ]]; then
            grep -q "hooks/pre-mount/00-debian-isopart-wrapper.sh" <<<"$listing" || need_ok=0
        else
            grep -q "scripts/local-premount/debian-isopart" <<<"$listing" || need_ok=0
        fi
        grep -q "resize2fs" <<<"$listing" || need_ok=0
        grep -q "sfdisk" <<<"$listing" || need_ok=0
        grep -q "mke2fs" <<<"$listing" || need_ok=0
        if [[ "$MODE" == "lvm" ]]; then
            # lvm バイナリの配置先は環境により usr/sbin/lvm / usr/bin/lvm の両方あり得る
            grep -Eq '/lvm$' <<<"$listing" || need_ok=0
        fi
        if [[ $need_ok -eq 1 ]]; then
            ok=1
        else
            echo "警告: $img に必要なツールが揃っていません"
        fi
    done
    ((found == 1)) || die "/boot/initrd.img-* が見つかりません (initramfs-tools 環境ではありません)"
    ((ok == 1)) || die "initramfs の検証に失敗しました。job は書きません (まずフックを確認してください)"

    # ---------- swap パーティションを swap ファイルへ置き換える場合 ----------
    # initramfs の検証が済んだこの時点で、後ろの swap パーティションを削除する。
    # (失敗しても job はまだ書かない。パーティションテーブルと fstab の
    #  バックアップはバックアップ手順で取得済み。)
    if ((SWAPFILE_BYTES > 0 || recreate_swap_part == 1)); then
        if ((recreate_swap_part == 1)); then
            echo ">>> swap パーティションを削除します (再起動時に ISO の後ろへ作り直します)..."
        else
            echo ">>> swap パーティションを削除して swap ファイル方式へ移行します..."
        fi
        local swap_node swap_uuid
        for swap_node in "${TRAILING_SWAP_NODES[@]}"; do
            swap_uuid=$(blkid -s UUID -o value "$swap_node" 2>/dev/null || true)
            swapoff "$swap_node" 2>/dev/null || true
            if ((recreate_swap_part == 0)); then
                if [[ -n "$swap_uuid" ]]; then
                    awk -v s="UUID=$swap_uuid" '$3 != "swap" || $1 != s' /etc/fstab > /etc/fstab.tmp && cat /etc/fstab.tmp > /etc/fstab && rm -f /etc/fstab.tmp
                fi
                awk -v s="$swap_node" '$3 != "swap" || $1 != s' /etc/fstab > /etc/fstab.tmp && cat /etc/fstab.tmp > /etc/fstab && rm -f /etc/fstab.tmp
            else
                # 作り直し時は同じ UUID になるため UUID 指定の fstab 行は残し、
                # デバイスパス指定の行だけ UUID 指定へ寄せる
                awk -v s="$swap_node" '$3 != "swap" || $1 != s' /etc/fstab > /etc/fstab.tmp && cat /etc/fstab.tmp > /etc/fstab && rm -f /etc/fstab.tmp
                if [[ -n "$swap_uuid" ]] && ! grep -qs "^UUID=$swap_uuid[[:space:]]" /etc/fstab; then
                    printf 'UUID=%s none swap sw 0 0\n' "$swap_uuid" >> /etc/fstab
                fi
            fi
        done
        sync
        local si
        for ((si = 0; si < ${#TRAILING_SWAP_NUMS[@]}; si++)); do
            sfdisk --delete "$DISK" "${TRAILING_SWAP_NUMS[$si]}" \
                || die "swap パーティション ${TRAILING_SWAP_NUMS[$si]} の削除に失敗しました"
            echo "  swap パーティション ${TRAILING_SWAP_NUMS[$si]} (${TRAILING_SWAP_NODES[$si]}) を削除しました"
        done
        sync
        partprobe "$DISK" 2>/dev/null || true

        if ((recreate_swap_part == 1)); then
            echo "  再起動時に swap パーティション ($(human $((SWAP_SECTORS * SECTOR_SIZE)))) を作り直します"
        else
        # 再起動後に /swapfile を作成するワンショットサービスを用意する
        # (マーカーが消えたら ConditionPathExists で二度と動かない)
        mkdir -p /usr/local/lib
        cat > /usr/local/lib/debian-isopart-swapfile.sh <<'EOS'
#!/bin/bash
# debian-isopart: swap パーティション削除後に /swapfile を作成する (一回限り)
set -u
SIZE_FILE=/etc/debian-isopart/swapfile.bytes
[ -f "$SIZE_FILE" ] || exit 0
SIZE=$(cat "$SIZE_FILE" 2>/dev/null || true)
if ! [[ "$SIZE" =~ ^[0-9]+$ ]] || ((SIZE <= 0)); then
    echo "invalid swapfile size: $SIZE" >&2
    exit 1
fi
if ! swapon --show=NAME -n 2>/dev/null | grep -qx '/swapfile'; then
    if [ ! -f /swapfile ]; then
        fallocate -l "$SIZE" /swapfile || exit 1
        chmod 600 /swapfile || exit 1
        mkswap /swapfile >/dev/null || exit 1
    fi
    grep -qs '^/swapfile[[:space:]]' /etc/fstab || printf '/swapfile none swap sw 0 0\n' >> /etc/fstab
fi
swapon /swapfile 2>/dev/null || true
rm -f "$SIZE_FILE"
EOS
        chmod 0755 /usr/local/lib/debian-isopart-swapfile.sh
        cat > /etc/systemd/system/debian-isopart-swapfile.service <<'EOU'
[Unit]
Description=debian-isopart: create swapfile after ISO partition reservation
After=local-fs.target
ConditionPathExists=/etc/debian-isopart/swapfile.bytes

[Service]
Type=oneshot
ExecStart=/usr/local/lib/debian-isopart-swapfile.sh

[Install]
WantedBy=multi-user.target
EOU
        printf '%s\n' "$SWAPFILE_BYTES" > "$JOB_DIR/swapfile.bytes"
        chmod 0644 "$JOB_DIR/swapfile.bytes"
        systemctl daemon-reload
        systemctl enable debian-isopart-swapfile.service >/dev/null 2>&1 \
            || die "swapfile 作成サービスの有効化に失敗しました"
        echo "  再起動後に /swapfile ($(human $SWAPFILE_BYTES)) を作成します (debian-isopart-swapfile.service)"
        fi
        # initramfs の resume 設定と GRUB の resume= 除去は、
        # initramfs 再構築の前に実施済み。
    fi

    # --keep-swap-partition で resume 先 swap がある場合、古い休止イメージを
    # 無効化する (同じ UUID・ラベルで mkswap し直して swap を有効化し直す)。
    # 予約後に休止状態を使った場合に備え、起動時 premount でも同じ初期化を行う。
    if [[ -n "$RESUME_SWAP_NODE" ]]; then
        echo ">>> 休止イメージを無効化します ($RESUME_SWAP_NODE を同じ UUID で初期化)..."
        swapoff "$RESUME_SWAP_NODE" || die "swapoff $RESUME_SWAP_NODE に失敗しました (メモリ不足の可能性があります。job は書いていません)"
        if [[ -n "$RESUME_SWAP_UUID" && -n "$RESUME_SWAP_LABEL" ]]; then
            mkswap -U "$RESUME_SWAP_UUID" -L "$RESUME_SWAP_LABEL" "$RESUME_SWAP_NODE" >/dev/null || die "mkswap $RESUME_SWAP_NODE に失敗しました"
        elif [[ -n "$RESUME_SWAP_UUID" ]]; then
            mkswap -U "$RESUME_SWAP_UUID" "$RESUME_SWAP_NODE" >/dev/null || die "mkswap $RESUME_SWAP_NODE に失敗しました"
        else
            mkswap "$RESUME_SWAP_NODE" >/dev/null || die "mkswap $RESUME_SWAP_NODE に失敗しました"
        fi
        swapon "$RESUME_SWAP_NODE" || echo "警告: swapon $RESUME_SWAP_NODE に失敗しました (再起動時に fstab から有効化されます)"
    fi

    # ---------- job を記録 (最後に書く: ここから先は次回起動で自動実行) ----------
    # ISO パーティション番号は空き番号の最小 (ルート番号+1 が空きとは限らない)
    local -A used_parts=()
    local qdir qname qnum
    for qdir in /sys/block/$DISK_NAME/*/; do
        [[ -f "$qdir/size" && -f "$qdir/start" ]] || continue
        qname=$(basename "$qdir")
        qnum="${qname#$DISK_NAME}"; qnum="${qnum#p}"
        [[ "$qnum" =~ ^[0-9]+$ ]] && used_parts[$qnum]=1
    done
    local ISO_PART=1
    while [[ -n "${used_parts[$ISO_PART]:-}" ]]; do ISO_PART=$((ISO_PART + 1)); done
    local SWAP_PART=0
    if ((recreate_swap_part == 1)); then
        SWAP_PART=1
        while [[ -n "${used_parts[$SWAP_PART]:-}" || $SWAP_PART -eq $ISO_PART ]]; do
            SWAP_PART=$((SWAP_PART + 1))
        done
    fi
    cat > "$JOB_FILE.tmp" <<EOF
VERSION=1
ATTEMPTS=0
ROOT_UUID=$ROOT_UUID
DISK=$DISK
ROOT_PART=$ROOT_PART
ROOT_PART_NODE=$SHAPE_SRC
MODE=$MODE
VG_NAME=$VG_NAME
LV_NAME=$LV_NAME
PV_NODE=$PV_NODE
PV_PART=$PV_PART
PE_SIZE_BYTES=$PE_SIZE_BYTES
LV_NEW_BYTES=$LV_NEW_BYTES
PV_NEW_BYTES=$PV_NEW_BYTES
ROOT_START=$ROOT_START
ROOT_OLD_SECTORS=$ROOT_SECTORS
ROOT_NEW_SECTORS=$ROOT_NEW_SECTORS
ROOT_NEW_BLOCKS=$ROOT_NEW_BLOCKS
ROOT_MARGIN_BLOCKS=$MARGIN_BLOCKS
BLOCK_SIZE=$BLOCK_SIZE
SECTOR_SIZE=$SECTOR_SIZE
ISO_PART=$ISO_PART
ISO_START=$ISO_START
ISO_SECTORS=$ISO_SECTORS
SWAPFILE_BYTES=$SWAPFILE_BYTES
SWAP_PART=$SWAP_PART
SWAP_START=$SWAP_START
SWAP_SECTORS=$SWAP_SECTORS
SWAP_UUID=$TRAILING_SWAP_UUID
SWAP_LABEL=$TRAILING_SWAP_LABEL
KEEP_SWAP_PART=$keep_swap_part
RESUME_SWAP_NODE=$RESUME_SWAP_NODE
RESUME_SWAP_UUID=$RESUME_SWAP_UUID
RESUME_SWAP_LABEL=$RESUME_SWAP_LABEL
ISO_LABEL=$ISO_LABEL
ISO_MOUNT=$ISO_MOUNT
EOF
    chmod 0644 "$JOB_FILE.tmp"
    mv "$JOB_FILE.tmp" "$JOB_FILE"
    sync

    echo
    echo "===== 予約完了 ====="
    echo "次回の再起動で initramfs が以下を自動実行します:"
    if [[ "$MODE" == "lvm" ]]; then
        echo "  1. ext4 ルート LV と PV を縮小"
        echo "  2. PV パーティションを縮小し、ディスク後半に ext4 (ラベル: $ISO_LABEL) を作成"
    else
        echo "  1. ext4 ルートを $(human $ROOT_NEW_BYTES) に縮小"
        echo "  2. パーティションを縮小し、ディスク後半に ext4 (ラベル: $ISO_LABEL) を作成"
    fi
    echo "  3. /etc/fstab へ登録し、job を削除"
    if ((SWAPFILE_BYTES > 0)); then
        echo "再起動後に debian-isopart-swapfile サービスが /swapfile ($(human $SWAPFILE_BYTES)) を作成して swap を有効化します。"
    fi
    if ((recreate_swap_part == 1)); then
        echo "再起動時に ISO パーティションの後ろへ swap パーティション ($(human $((SWAP_SECTORS * SECTOR_SIZE)))) を作り直します。"
    fi
    if ((keep_swap_part == 1)); then
        echo "swap パーティション ${TRAILING_SWAP_NODES[*]} はそのまま残ります。再起動完了まで休止状態は使わないでください。"
    fi
    echo "再起動してください。途中で電源を切らないでください。"
    echo "中止したい場合は再起動前に: sudo ./reserve.sh --cancel"
}

main "$@"
