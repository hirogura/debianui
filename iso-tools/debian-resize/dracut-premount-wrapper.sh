#!/bin/bash
#
# debian-isopart dracut pre-mount hook ラッパー
#
# dracut-pre-mount はフックを source 実行するため、本体 (exit を使う) は
# 子プロセスとして実行し、dracut 本体へ影響を与えないようにする。

if [ -x /lib/dracut/debian-isopart-premount.sh ]; then
	/lib/dracut/debian-isopart-premount.sh || true
fi
