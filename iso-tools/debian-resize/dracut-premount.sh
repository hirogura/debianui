#!/bin/bash
#
# debian-isopart (dracut pre-mount)
#
# initramfs-local-premount (initramfs-tools) と同じ処理を dracut 用に調整したもの。
# dracut-pre-mount からはラッパー経由でサブプロセスとして実行されるため、
# ここでの exit は dracut 本体に影響しない。
#
# /etc/debian-isopart/job がある起動回にだけ、ルート FS がまだマウント
# されていない pre-mount 段階で ext4 の縮小 + GPT 後半への ISO
# パーティション作成を行う。job が無ければ何もしない。
#
# 冪等性: 現在の FS ブロック数 / パーティションサイズ / テーブル内容から
# 済んでいる手順を判定するので、途中で電源が落ちても次回起動で続きから
# 再開できる。縮小前に検証に失敗した場合は job を job.failed に退避して
# 通常起動する (ループしない)。縮小開始後に失敗した場合は job を残し、
# 「FS は小さいがパーティションは従来サイズ」という安全な状態で通常
# 起動し、次回起動で再開する。
#
# 安全側の順序: 必ず FS縮小 -> パーティション縮小 -> 新規作成 の順。
# 逆順 (パーティション先行) はデータを壊すので絶対にしない。

PREREQ=""

prereqs()
{
	echo "${PREREQ}"
}

case "${1}" in
	prereqs)
		prereqs
		exit 0
		;;
esac

command -v getarg >/dev/null 2>&1 || . /lib/dracut-lib.sh 2>/dev/null || true
if ! command -v getarg >/dev/null 2>&1; then
	# dracut-lib を読めない環境向けの最小実装 (/proc/cmdline を解析)
	getarg() {
		local _a
		for _a in $(cat /proc/cmdline 2>/dev/null); do
			case "$_a" in
				"$1"*) printf '%s' "${_a#"$1"}"; return 0 ;;
			esac
		done
		return 1
	}
fi
ROOTDEV=$(getarg root= 2>/dev/null || true)
[ -n "${ROOTDEV}" ] || ROOTDEV="${ROOT:-}"
[ -n "${ROOTDEV}" ] || exit 0
command -v resize2fs >/dev/null 2>&1 || [ -x /usr/sbin/resize2fs ] || [ -x /sbin/resize2fs ] || exit 0
[ -e /run/debian-isopart.started ] && exit 0

JOB_MNT=/mnt/debian-isopart
JOB_REL=etc/debian-isopart/job
JOB=""
MOUNTED=""
CHANGED=0
LOG=/run/debian-isopart.log
: > "${LOG}" 2>/dev/null || LOG=/dev/null

logmsg()
{
	echo "debian-isopart: $*" >>"${LOG}" 2>/dev/null
	echo "debian-isopart: $*" >&2
}

mount_job()
{
	# $1 = ro | rw
	[ "${MOUNTED}" = "$1" ] && return 0
	if [ -n "${MOUNTED}" ]; then
		umount "${JOB_MNT}" 2>/dev/null || umount -l "${JOB_MNT}" 2>/dev/null
		MOUNTED=""
	fi
	mkdir -p "${JOB_MNT}" 2>/dev/null
	mount -t ext4 -o "$1" "${ROOT}" "${JOB_MNT}" 2>>"${LOG}" || return 1
	MOUNTED="$1"
	JOB="${JOB_MNT}/${JOB_REL}"
	return 0
}

unmount_job()
{
	if [ -n "${MOUNTED}" ]; then
		umount "${JOB_MNT}" 2>/dev/null || umount -l "${JOB_MNT}" 2>/dev/null
		MOUNTED=""
	fi
}

# ログを永続化する (initramfs の /run は起動後に消えるため)
save_log()
{
	if mount_job rw; then
		mkdir -p "${JOB_MNT}/var/log" 2>/dev/null
		cp "${LOG}" "${JOB_MNT}/var/log/debian-isopart.log" 2>/dev/null
		sync 2>/dev/null
		unmount_job
	fi
}

# 致命的でない失敗: job を残す (縮小後は次回起動で再開できる)
fail_resume()
{
	echo "debian-isopart: 中断しました: $*" >&2
	echo "debian-isopart: 次回起動時に続きから再開します (そのまま起動を続けます)" >&2
	echo "debian-isopart: 中断: $*" >>"${LOG}" 2>/dev/null
	cat "${LOG}" >&2 2>/dev/null
	save_log
	unmount_job
	exit 0
}

# 縮小前の検証失敗: job を退避して二度と自動実行しない
fail_before_change()
{
	echo "debian-isopart: 中止します ($*): パーティションは変更していません" >&2
	echo "debian-isopart: 中止: $*" >>"${LOG}" 2>/dev/null
	cat "${LOG}" >&2 2>/dev/null
	if mount_job rw; then
		mkdir -p "${JOB_MNT}/etc/debian-isopart" "${JOB_MNT}/var/log" 2>/dev/null
		[ -f "${JOB}" ] && mv "${JOB}" "${JOB_MNT}/etc/debian-isopart/job.failed" 2>/dev/null
		cp "${LOG}" "${JOB_MNT}/var/log/debian-isopart.log" 2>/dev/null
		sync 2>/dev/null
	fi
	unmount_job
	exit 0
}

is_num()
{
	case "$1" in
		''|*[!0-9]*) return 1 ;;
		*) return 0 ;;
	esac
}

# パーティションの開始セクタ/サイズを取得する (sysfs 優先、取れなければ sfdisk -d から)
# $1=パーティションのデバイスパス $2=start|size
part_sectors_info()
{
	_psi_name="${1##*/}"
	_psi_val=$(cat "/sys/block/${DISK_NAME}/${_psi_name}/$2" 2>/dev/null)
	if is_num "${_psi_val}"; then
		printf '%s' "${_psi_val}"
		return 0
	fi
	_psi_sfdisk="${SFDISK:-}"
	[ -n "${_psi_sfdisk}" ] || _psi_sfdisk=$(command -v sfdisk 2>/dev/null || echo /usr/sbin/sfdisk)
	_psi_line=$("${_psi_sfdisk}" -d "${DISK}" 2>/dev/null | grep "^$1[[:space:]]*:")
	printf '%s' "${_psi_line}" | sed -n "s/.*[[:space:]]$2=[[:space:]]*\([0-9][0-9]*\).*/\1/p"
}

fsck_root()
{
	# e2fsck: 0=正常 1=修正済み は可、それ以外は中止
	/sbin/e2fsck -f -y "${ROOT}" >>"${LOG}" 2>&1
	_rc=$?
	[ "${_rc}" -le 1 ] && return 0
	return 1
}

# ---- ROOT を解決する ----
# dracut pre-mount 時点では root= は "UUID=..." 等のままの場合があるため findfs で解決する。
if [ ! -b "${ROOTDEV}" ]; then
	_r=$(findfs "${ROOTDEV}" 2>/dev/null || true)
	[ -n "${_r}" ] && ROOTDEV="${_r}"
fi
if [ ! -b "${ROOTDEV}" ]; then
	echo "debian-isopart: root デバイスを解決できません (${ROOTDEV})。何もしません" >>"${LOG}" 2>/dev/null
	exit 0
fi
ROOT="${ROOTDEV}"
echo "debian-isopart: root device = ${ROOT}" >>"${LOG}" 2>/dev/null

# ---- job を読むためだけにルートを一時 ro マウント ----
mkdir -p "${JOB_MNT}" 2>/dev/null
if ! mount -t ext4 -o ro "${ROOT}" "${JOB_MNT}" 2>>"${LOG}"; then
	# ジャーナル回復が必要な等の理由で ro マウントできない場合があるため、
	# e2fsck してから一度だけ再試行する (checkfs より前なので自分で行う)
	fsck_root || exit 0
	mount -t ext4 -o ro "${ROOT}" "${JOB_MNT}" 2>>"${LOG}" || exit 0
fi
MOUNTED=ro
JOB="${JOB_MNT}/${JOB_REL}"
[ -f "${JOB}" ] || { unmount_job; exit 0; }
touch /run/debian-isopart.started 2>/dev/null

ATTEMPTS=0
while IFS='=' read -r _k _v; do
	case "${_k}" in
		ROOT_UUID) ROOT_UUID="$_v" ;;
		DISK) DISK="$_v" ;;
		ROOT_PART) ROOT_PART="$_v" ;;
		ROOT_PART_NODE) ROOT_PART_NODE="$_v" ;;
		ROOT_START) ROOT_START="$_v" ;;
		ROOT_OLD_SECTORS) ROOT_OLD_SECTORS="$_v" ;;
		ROOT_NEW_SECTORS) ROOT_NEW_SECTORS="$_v" ;;
		ROOT_NEW_BLOCKS) ROOT_NEW_BLOCKS="$_v" ;;
		ROOT_MARGIN_BLOCKS) ROOT_MARGIN_BLOCKS="$_v" ;;
		MODE) MODE="$_v" ;;
		VG_NAME) VG_NAME="$_v" ;;
		LV_NAME) LV_NAME="$_v" ;;
		PV_NODE) PV_NODE="$_v" ;;
		PV_PART) PV_PART="$_v" ;;
		PE_SIZE_BYTES) PE_SIZE_BYTES="$_v" ;;
		LV_NEW_BYTES) LV_NEW_BYTES="$_v" ;;
		PV_NEW_BYTES) PV_NEW_BYTES="$_v" ;;
		SECTOR_SIZE) SECTOR_SIZE="$_v" ;;
		ISO_PART) ISO_PART="$_v" ;;
		ISO_START) ISO_START="$_v" ;;
		ISO_SECTORS) ISO_SECTORS="$_v" ;;
		SWAP_PART) SWAP_PART="$_v" ;;
		SWAP_START) SWAP_START="$_v" ;;
		SWAP_SECTORS) SWAP_SECTORS="$_v" ;;
		SWAP_UUID) SWAP_UUID="$_v" ;;
		SWAP_LABEL) SWAP_LABEL="$_v" ;;
		KEEP_SWAP_PART) KEEP_SWAP_PART="$_v" ;;
		RESUME_SWAP_NODE) RESUME_SWAP_NODE="$_v" ;;
		RESUME_SWAP_UUID) RESUME_SWAP_UUID="$_v" ;;
		RESUME_SWAP_LABEL) RESUME_SWAP_LABEL="$_v" ;;
		ISO_LABEL) ISO_LABEL="$_v" ;;
		ISO_MOUNT) ISO_MOUNT="$_v" ;;
		ATTEMPTS) ATTEMPTS="$_v" ;;
	esac
done < "${JOB}"

for _v in "${ROOT_PART}" "${ROOT_START}" "${ROOT_OLD_SECTORS}" "${ROOT_NEW_SECTORS}" \
          "${ROOT_NEW_BLOCKS}" "${ROOT_MARGIN_BLOCKS}" "${ISO_PART}" "${ISO_START}" "${ISO_SECTORS}"; do
	is_num "${_v}" || fail_before_change "job の数値が不正です (${_v})"
done
is_num "${ATTEMPTS}" || ATTEMPTS=0
[ -n "${DISK:-}" ] && [ -n "${ROOT_UUID:-}" ] || fail_before_change "job に DISK/ROOT_UUID がありません"
[ "${ISO_LABEL:-iso}" = "iso" ] || ISO_LABEL=iso
[ -n "${ISO_MOUNT:-}" ] || ISO_MOUNT=/iso

case "${DISK}" in
	*[0-9]) ISO_NODE="${DISK}p${ISO_PART}" ;;
	*) ISO_NODE="${DISK}${ISO_PART}" ;;
esac
# swap パーティション作り直し (job に SWAP_SECTORS がある場合のみ)
case "${SWAP_SECTORS:-}" in ''|*[!0-9]*) SWAP_SECTORS=0 ;; esac
SWAP_NODE=""
if [ "${SWAP_SECTORS}" -gt 0 ]; then
	is_num "${SWAP_PART:-}" && is_num "${SWAP_START:-}" || \
		fail_before_change "job の swap 作り直し情報が不正です"
	case "${DISK}" in
		*[0-9]) SWAP_NODE="${DISK}p${SWAP_PART}" ;;
		*) SWAP_NODE="${DISK}${SWAP_PART}" ;;
	esac
fi

# ルートの取り違え防止
_cur_uuid=$(blkid -s UUID -o value "${ROOT}" 2>/dev/null)
[ "${_cur_uuid}" = "${ROOT_UUID}" ] || fail_before_change "UUID 不一致 job=${ROOT_UUID} actual=${_cur_uuid}"
[ -b "${ROOT}" ] || fail_before_change "root device ${ROOT} がありません"
[ -b "${DISK}" ] || fail_before_change "disk ${DISK} がありません"

if [ "${MODE:-plain}" = "lvm" ]; then
	[ -n "${PV_NODE:-}" ] && [ -n "${PV_PART:-}" ] && [ -n "${LV_NEW_BYTES:-}" ] || \
		fail_before_change "job に LVM 用情報がありません"
	is_num "${PV_PART}" || fail_before_change "job の PV_PART が不正です"
	is_num "${LV_NEW_BYTES}" || fail_before_change "job の LV_NEW_BYTES が不正です"
	{ command -v lvm >/dev/null 2>&1 || command -v lvresize >/dev/null 2>&1 || [ -x /usr/sbin/lvm ]; } || \
		fail_before_change "initramfs に lvm コマンドがありません"
	[ -b "${PV_NODE}" ] || fail_before_change "PV デバイス ${PV_NODE} がありません"
fi

DISK_NAME="${DISK##*/}"
if [ "${MODE:-plain}" = "lvm" ]; then
	# 縮小対象パーティションは PV パーティション
	PART_NAME="${PV_NODE##*/}"
	PART_DEV="${PV_NODE}"
else
	PART_NAME="${ROOT##*/}"
	PART_DEV="${ROOT}"
fi
udevadm settle --timeout=10 >/dev/null 2>&1 || true
CUR_START=$(part_sectors_info "${PART_DEV}" start)
CUR_SECTORS=$(part_sectors_info "${PART_DEV}" size)
is_num "${CUR_START}" && is_num "${CUR_SECTORS}" || fail_before_change "現在サイズを取得できません (disk=${DISK_NAME} part=${PART_NAME} dev=${PART_DEV} start='${CUR_START}' sectors='${CUR_SECTORS}' mode=${MODE:-plain})"
[ "${CUR_START}" = "${ROOT_START}" ] || fail_before_change "ルート開始位置が想定と違います ${CUR_START} != ${ROOT_START}"

logmsg "job を検出しました (attempt ${ATTEMPTS}): root ${ROOT_NEW_BLOCKS} blocks / iso start=${ISO_START} sectors=${ISO_SECTORS}"
# BusyBox 版 mkswap は -U を持たないため、本物 (debian-mkswap / /usr/sbin/mkswap) を優先する
if [ -x /usr/sbin/debian-mkswap ]; then MKSWAP=/usr/sbin/debian-mkswap
elif [ -x /usr/sbin/mkswap ]; then MKSWAP=/usr/sbin/mkswap
else MKSWAP=mkswap; fi
unmount_job

RESIZE2FS=$(command -v resize2fs 2>/dev/null || echo /usr/sbin/resize2fs)
command -v sfdisk >/dev/null 2>&1 || SFDISK=/sbin/sfdisk
SFDISK=${SFDISK:-$(command -v sfdisk 2>/dev/null || echo /sbin/sfdisk)}

# --keep-swap-partition: resume 先 swap に休止イメージが残っていると、縮小後に
# 古い FS 状態へ復帰して壊す恐れがある。縮小前に同じ UUID で初期化して無効化する
# (resume スクリプトはこの後に実行され、イメージが無いので通常起動になる)。
if [ "${KEEP_SWAP_PART:-0}" = "1" ] && [ -n "${RESUME_SWAP_NODE:-}" ] && [ -b "${RESUME_SWAP_NODE}" ]; then
	if [ "$(blkid -s TYPE -o value "${RESUME_SWAP_NODE}" 2>/dev/null)" = "swap" ]; then
		[ -x "${MKSWAP}" ] || command -v mkswap >/dev/null 2>&1 || fail_before_change "initramfs に mkswap がありません (休止イメージを無効化できません)"
		logmsg "休止イメージを無効化します (${RESUME_SWAP_NODE} を同じ UUID で初期化)..."
		if [ -n "${RESUME_SWAP_UUID:-}" ] && [ -n "${RESUME_SWAP_LABEL:-}" ]; then
			"${MKSWAP}" -U "${RESUME_SWAP_UUID}" -L "${RESUME_SWAP_LABEL}" "${RESUME_SWAP_NODE}" >>"${LOG}" 2>&1 || fail_before_change "mkswap ${RESUME_SWAP_NODE} に失敗しました"
		elif [ -n "${RESUME_SWAP_UUID:-}" ]; then
			"${MKSWAP}" -U "${RESUME_SWAP_UUID}" "${RESUME_SWAP_NODE}" >>"${LOG}" 2>&1 || fail_before_change "mkswap ${RESUME_SWAP_NODE} に失敗しました"
		else
			"${MKSWAP}" "${RESUME_SWAP_NODE}" >>"${LOG}" 2>&1 || fail_before_change "mkswap ${RESUME_SWAP_NODE} に失敗しました"
		fi
	fi
fi

# ---- 1. FS を縮小 (必要な場合のみ) ----
CUR_BLOCKS=$(dumpe2fs -h "${ROOT}" 2>/dev/null | sed -n 's/^Block count:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
is_num "${CUR_BLOCKS}" || fail_before_change "FS ブロック数を取得できません (dumpe2fs)"

if [ "${CUR_BLOCKS}" -gt "${ROOT_NEW_BLOCKS}" ]; then
	fsck_root || fail_before_change "e2fsck が失敗しました"
	MIN_BLOCKS=$("${RESIZE2FS}" -P "${ROOT}" 2>/dev/null | sed -n 's/^Estimated minimum size of the filesystem:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
	if is_num "${MIN_BLOCKS}"; then
		[ "${ROOT_NEW_BLOCKS}" -ge $((MIN_BLOCKS + ROOT_MARGIN_BLOCKS)) ] || \
			fail_before_change "FS が小さすぎます (最小 ${MIN_BLOCKS} + 余裕 ${ROOT_MARGIN_BLOCKS} > ${ROOT_NEW_BLOCKS})"
	fi
	CHANGED=1
	logmsg "ext4 を ${ROOT_NEW_BLOCKS} blocks に縮小中..."
	"${RESIZE2FS}" -p "${ROOT}" "${ROOT_NEW_BLOCKS}" >>"${LOG}" 2>&1 || \
		fail_resume "resize2fs が失敗しました"
	fsck_root || fail_resume "縮小後の e2fsck が失敗しました"
elif [ "${CUR_BLOCKS}" -ne "${ROOT_NEW_BLOCKS}" ]; then
	fail_before_change "FS サイズが想定外です current=${CUR_BLOCKS} expected=${ROOT_NEW_BLOCKS}"
fi

# ---- 1b. (LVM の場合のみ) ルート LV と PV を縮小 ----
# 順序: FS縮小 (済) -> LV縮小 -> PV縮小 -> パーティション縮小 の順を守る。
if [ "${MODE:-plain}" = "lvm" ]; then
	case "${SECTOR_SIZE:-}" in
		''|*[!0-9]*) SECTOR_SIZE=512 ;;
	esac
	LVM_BIN=$(command -v lvm 2>/dev/null || echo /usr/sbin/lvm)

	CUR_LV_BYTES=$("${LVM_BIN}" lvs --noheadings --units b --nosuffix -o lv_size "${ROOT}" 2>/dev/null | tr -d '[:space:]')
	is_num "${CUR_LV_BYTES}" || fail_resume "LV サイズを取得できませんでした (lvs)"
	if [ "${CUR_LV_BYTES}" -gt "${LV_NEW_BYTES}" ]; then
		NEW_MIB=$((LV_NEW_BYTES / 1048576))
		logmsg "ルート LV を ${NEW_MIB}MiB に縮小中..."
		"${LVM_BIN}" lvresize -f -L "${NEW_MIB}M" "${ROOT}" >>"${LOG}" 2>&1 || \
			fail_resume "lvresize によるルート LV 縮小に失敗しました"
		sync 2>/dev/null
		CUR_LV_BYTES=$("${LVM_BIN}" lvs --noheadings --units b --nosuffix -o lv_size "${ROOT}" 2>/dev/null | tr -d '[:space:]')
		[ "${CUR_LV_BYTES}" = "${LV_NEW_BYTES}" ] || \
			fail_resume "LV 縮小後のサイズが想定外です current=${CUR_LV_BYTES} expected=${LV_NEW_BYTES}"
	elif [ "${CUR_LV_BYTES}" -ne "${LV_NEW_BYTES}" ]; then
		fail_resume "LV サイズが想定外です current=${CUR_LV_BYTES} expected=${LV_NEW_BYTES}"
	fi

	PV_NEW_BYTES=$((ROOT_NEW_SECTORS * SECTOR_SIZE))
	CUR_PV_SECTORS=$(part_sectors_info "${PV_NODE}" size)
	is_num "${CUR_PV_SECTORS}" || fail_resume "PV サイズを取得できませんでした"
	CUR_PV_BYTES=$((CUR_PV_SECTORS * SECTOR_SIZE))
	if [ "${CUR_PV_BYTES}" -gt "${PV_NEW_BYTES}" ]; then
		PV_NEW_MIB=$((PV_NEW_BYTES / 1048576))
		logmsg "PV を ${PV_NEW_MIB}MiB に縮小中..."
		"${LVM_BIN}" pvresize -y --setphysicalvolumesize "${PV_NEW_MIB}M" "${PV_NODE}" >>"${LOG}" 2>&1 || \
			fail_resume "pvresize が失敗しました。他の LV のエクステントが PV 末尾にある場合は、起動後にオンラインで pvmove してから再起動してください (job は残り次回起動で再開します)"
		sync 2>/dev/null
	fi
fi

# ---- 2. パーティションを縮小 (必要な場合のみ) ----
# LVM 環境では LV がアクティブなため sfdisk が「使用中」で止まる。
# この時点ではルート FS は未マウント (オフライン縮小済み) が保証できるため --force で上書きする。
CUR_SECTORS=$(part_sectors_info "${PART_DEV}" size)
if [ "${CUR_SECTORS}" = "${ROOT_OLD_SECTORS}" ]; then
	CHANGED=1
	logmsg "パーティション ${ROOT_PART} を ${ROOT_NEW_SECTORS} sectors に縮小中..."
	printf 'size=%s\n' "${ROOT_NEW_SECTORS}" | "${SFDISK}" --force -N "${ROOT_PART}" "${DISK}" >>"${LOG}" 2>&1 || \
		fail_resume "sfdisk によるパーティション縮小に失敗しました"
	sync 2>/dev/null
elif [ "${CUR_SECTORS}" != "${ROOT_NEW_SECTORS}" ]; then
	fail_before_change "パーティションサイズが想定外です current=${CUR_SECTORS}"
fi
{ partprobe "${DISK}" >/dev/null 2>&1 || blockdev --rereadpt "${DISK}" >/dev/null 2>&1 || true; }

# ---- 3. 後半パーティションを作成 (テーブルに無ければ) ----
if ! "${SFDISK}" -d "${DISK}" 2>/dev/null | grep -Eq "start=[[:space:]]*${ISO_START},"; then
	CHANGED=1
	logmsg "ISO パーティションを作成中 (start=${ISO_START} size=${ISO_SECTORS})..."
	printf 'start=%s,size=%s,type=linux,name="iso"\n' "${ISO_START}" "${ISO_SECTORS}" | \
		"${SFDISK}" --force --append "${DISK}" >>"${LOG}" 2>&1 || \
		fail_resume "sfdisk による ISO パーティション作成に失敗しました"
	sync 2>/dev/null
fi
{ partprobe "${DISK}" >/dev/null 2>&1 || blockdev --rereadpt "${DISK}" >/dev/null 2>&1 || true; }
udevadm trigger >/dev/null 2>&1 || true
udevadm settle --timeout=10 >/dev/null 2>&1 || true

_i=0
while [ ! -b "${ISO_NODE}" ] && [ "${_i}" -lt 20 ]; do
	sleep 0.5 2>/dev/null || sleep 1
	_i=$((_i + 1))
done

# /dev ノードだけ無い場合は sysfs から手動でノードを作る (カーネル側に
# パーティションが登録されている場合のみ効く)
case "${DISK}" in
	*[0-9]) _iso_part_name="${DISK_NAME}p${ISO_PART}" ;;
	*) _iso_part_name="${DISK_NAME}${ISO_PART}" ;;
esac
if [ ! -b "${ISO_NODE}" ] && [ -e "/sys/block/${DISK_NAME}/${_iso_part_name}/dev" ]; then
	_dev=$(cat "/sys/block/${DISK_NAME}/${_iso_part_name}/dev" 2>/dev/null)
	[ -n "${_dev}" ] && mknod "${ISO_NODE}" b "${_dev%%:*}" "${_dev##*:}" 2>/dev/null
fi

if [ ! -b "${ISO_NODE}" ]; then
	# カーネルが新しいテーブルを読み直せていない。自動で1回だけ再起動を試み、
	# ダメなら通常起動に戻す (再起動ループにはしない)
	if [ "${ATTEMPTS}" -lt 2 ] && mount_job rw; then
		sed -i "s/^ATTEMPTS=.*/ATTEMPTS=$((ATTEMPTS + 1))/" "${JOB}" 2>/dev/null
		sync 2>/dev/null
		unmount_job
		logmsg "新パーティションが見えません。カーネル再読込のため再起動します..."
		sleep 2 2>/dev/null
		reboot -f 2>/dev/null
		logmsg "再起動できませんでした。このまま起動します (次回起動で再開します)"
	else
		logmsg "新パーティションが見えません。このまま起動します (次回起動で再開します)"
	fi
	exit 0
fi

# ---- 4. フォーマット (未フォーマットの場合のみ) ----
# 注意: initramfs の mke2fs は BusyBox アプレットの場合があり -t 非対応。
# hook で同梱した本物 (debian-mke2fs) を優先し、無ければ mkfs.ext4 (BusyBox) を使う。
ISO_TYPE=$(blkid -s TYPE -o value "${ISO_NODE}" 2>/dev/null)
ISO_CUR_LABEL=$(blkid -s LABEL -o value "${ISO_NODE}" 2>/dev/null)
if [ "${ISO_TYPE}" = "ext4" ] && [ "${ISO_CUR_LABEL}" = "${ISO_LABEL}" ]; then
	logmsg "ISO パーティションはフォーマット済みです"
else
	# サイズが job 通りであることを確認してからフォーマットする。
	# 生のパーティション領域には旧 ext4 の残骸があり blkid が誤検出することがあるため、
	# TYPE の内容だけではフォーマットを拒否しない。
	ISO_CUR_SECTORS=$(part_sectors_info "${ISO_NODE}" size)
	if [ -n "${ISO_CUR_SECTORS}" ] && [ "${ISO_CUR_SECTORS}" != "${ISO_SECTORS}" ]; then
		fail_resume "ISO パーティションのサイズが想定外です current=${ISO_CUR_SECTORS} expected=${ISO_SECTORS}"
	fi
	logmsg "ISO パーティションを ext4 (ラベル ${ISO_LABEL}) でフォーマット中 (検出TYPE=${ISO_TYPE:-none})..."
	if [ -x /usr/sbin/debian-mke2fs ]; then
		/usr/sbin/debian-mke2fs -q -t ext4 -F -L "${ISO_LABEL}" "${ISO_NODE}" >>"${LOG}" 2>&1 || \
			fail_resume "debian-mke2fs が失敗しました"
	elif [ -x /usr/sbin/mke2fs ] && ! /usr/sbin/mke2fs 2>&1 | grep -q BusyBox; then
		/usr/sbin/mke2fs -q -t ext4 -F -L "${ISO_LABEL}" "${ISO_NODE}" >>"${LOG}" 2>&1 || \
			fail_resume "mke2fs が失敗しました"
	elif command -v mkfs.ext4 >/dev/null 2>&1; then
		mkfs.ext4 -F -L "${ISO_LABEL}" "${ISO_NODE}" >>"${LOG}" 2>&1 || \
			fail_resume "mkfs.ext4 が失敗しました"
	else
		fail_resume "フォーマット用コマンド (debian-mke2fs/mkfs.ext4) がありません"
	fi
fi

ISO_UUID=$(blkid -s UUID -o value "${ISO_NODE}" 2>/dev/null)
[ -n "${ISO_UUID}" ] || fail_resume "ISO パーティションの UUID を取得できませんでした"

# ---- 4b. swap パーティションを作り直す (指定時のみ) ----
if [ "${SWAP_SECTORS}" -gt 0 ]; then
	if ! "${SFDISK}" -d "${DISK}" 2>/dev/null | grep -Eq "start=[[:space:]]*${SWAP_START},"; then
		CHANGED=1
		logmsg "swap パーティションを作成中 (start=${SWAP_START} size=${SWAP_SECTORS})..."
		printf 'start=%s,size=%s,type=swap,name="swap"\n' "${SWAP_START}" "${SWAP_SECTORS}" | \
			"${SFDISK}" --force --append "${DISK}" >>"${LOG}" 2>&1 || \
			fail_resume "sfdisk による swap パーティション作成に失敗しました"
		sync 2>/dev/null
	fi
	{ partprobe "${DISK}" >/dev/null 2>&1 || blockdev --rereadpt "${DISK}" >/dev/null 2>&1 || true; }
	udevadm trigger >/dev/null 2>&1 || true
	udevadm settle --timeout=10 >/dev/null 2>&1 || true
	_i=0
	while [ ! -b "${SWAP_NODE}" ] && [ "${_i}" -lt 20 ]; do
		sleep 0.5 2>/dev/null || sleep 1
		_i=$((_i + 1))
	done
	case "${DISK}" in
		*[0-9]) _swap_part_name="${DISK_NAME}p${SWAP_PART}" ;;
		*) _swap_part_name="${DISK_NAME}${SWAP_PART}" ;;
	esac
	if [ ! -b "${SWAP_NODE}" ] && [ -e "/sys/block/${DISK_NAME}/${_swap_part_name}/dev" ]; then
		_dev=$(cat "/sys/block/${DISK_NAME}/${_swap_part_name}/dev" 2>/dev/null)
		[ -n "${_dev}" ] && mknod "${SWAP_NODE}" b "${_dev%%:*}" "${_dev##*:}" 2>/dev/null
	fi
	[ -b "${SWAP_NODE}" ] || fail_resume "swap パーティション ${SWAP_NODE} が見えません (次回起動で再開します)"
	SWAP_CUR_TYPE=$(blkid -s TYPE -o value "${SWAP_NODE}" 2>/dev/null)
	SWAP_CUR_UUID=$(blkid -s UUID -o value "${SWAP_NODE}" 2>/dev/null)
	if [ "${SWAP_CUR_TYPE}" = "swap" ] && { [ -z "${SWAP_UUID:-}" ] || [ "${SWAP_CUR_UUID}" = "${SWAP_UUID}" ]; }; then
		logmsg "swap パーティションは作成済みです"
	else
		SWAP_CUR_SECTORS=$(part_sectors_info "${SWAP_NODE}" size)
		if [ -n "${SWAP_CUR_SECTORS}" ] && [ "${SWAP_CUR_SECTORS}" != "${SWAP_SECTORS}" ]; then
			fail_resume "swap パーティションのサイズが想定外です current=${SWAP_CUR_SECTORS} expected=${SWAP_SECTORS}"
		fi
		command -v mkswap >/dev/null 2>&1 || fail_resume "initramfs に mkswap がありません"
		logmsg "swap パーティションを mkswap 中 (UUID=${SWAP_UUID:-新規})..."
		if [ -n "${SWAP_UUID:-}" ] && [ -n "${SWAP_LABEL:-}" ]; then
			"${MKSWAP}" -U "${SWAP_UUID}" -L "${SWAP_LABEL}" "${SWAP_NODE}" >>"${LOG}" 2>&1 || \
				fail_resume "mkswap が失敗しました"
		elif [ -n "${SWAP_UUID:-}" ]; then
			"${MKSWAP}" -U "${SWAP_UUID}" "${SWAP_NODE}" >>"${LOG}" 2>&1 || \
				fail_resume "mkswap が失敗しました"
		else
			"${MKSWAP}" "${SWAP_NODE}" >>"${LOG}" 2>&1 || fail_resume "mkswap が失敗しました"
		fi
		SWAP_UUID=$(blkid -s UUID -o value "${SWAP_NODE}" 2>/dev/null)
	fi
fi

# ---- 5. fstab 登録と後片付け ----
mount_job rw || fail_resume "fstab 登録のためにルートを書き込み可能で開けません"
mkdir -p "${JOB_MNT}${ISO_MOUNT}" "${JOB_MNT}/var/log" "${JOB_MNT}/etc/debian-isopart" 2>/dev/null
cp "${LOG}" "${JOB_MNT}/var/log/debian-isopart.log" 2>/dev/null
if ! grep -Eq "^[^#]*[[:space:]]${ISO_MOUNT}[[:space:]]" "${JOB_MNT}/etc/fstab"; then
	printf 'UUID=%s  %s  ext4  defaults,noatime  0  2\n' "${ISO_UUID}" "${ISO_MOUNT}" >> "${JOB_MNT}/etc/fstab"
fi
if [ "${SWAP_SECTORS}" -gt 0 ] && [ -n "${SWAP_UUID:-}" ]; then
	if ! grep -qs "^UUID=${SWAP_UUID}[[:space:]]" "${JOB_MNT}/etc/fstab"; then
		printf 'UUID=%s none swap sw 0 0\n' "${SWAP_UUID}" >> "${JOB_MNT}/etc/fstab"
	fi
fi
rm -f "${JOB}"
sync 2>/dev/null
unmount_job
logmsg "完了しました: ${ISO_NODE} (UUID=${ISO_UUID}) を ${ISO_MOUNT} に登録しました"
exit 0
