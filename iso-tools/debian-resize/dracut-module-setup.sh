#!/bin/bash
#
# debian-isopart dracut モジュール
#
# Ubuntu 26.04 のように initramfs 生成が dracut の環境でも
# /iso パーティション作成予約 (pre-mount での縮小・作成) が動くようにする。
# initramfs-tools 環境とは別方式で、reserve.sh が生成方式を自動判定して設置する。

check() {
	return 0
}

depends() {
	# lvm モジュールへは lvm バイナリがある場合のみ依存する。
	# 無条件に依存すると、lvm2 未導入の通常パーティション環境では
	# 70lvm の check() が失敗してモジュール全体が導入できず、
	# dracut 再構築自体が失敗してしまう (LVM ルート時は reserve.sh 側で
	# lvm2 の存在を必須チェックするため、ここで依存して問題ない)。
	if command -v lvm >/dev/null 2>&1; then
		echo lvm
	fi
	return 0
}

install() {
	inst_hook pre-mount 00 "$moddir/debian-isopart-wrapper.sh"
	inst_simple "$moddir/debian-isopart-premount.sh" /lib/dracut/debian-isopart-premount.sh
	for b in resize2fs sfdisk mke2fs mkfs.ext4 dumpe2fs e2fsck blkid partprobe mkswap findfs blockdev basename dirname head tail cut sort tee sync awk mknod; do
		inst_multiple "$b" 2>/dev/null || true
	done
	if command -v lvm >/dev/null 2>&1; then
		inst_multiple lvm 2>/dev/null || true
	fi
	if [ -f /etc/lvm/lvm.conf ]; then
		inst_simple /etc/lvm/lvm.conf
	fi
	if [ -f /etc/mke2fs.conf ]; then
		inst_simple /etc/mke2fs.conf
	fi
}
