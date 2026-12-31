#!/usr/bin/env bash
# selfcode (Rust版) を systemd なしで起動するシンプルなスクリプト
cd "$(dirname "$0")"
if [[ ! -x ./selfcode ]]; then
  echo "Rustバイナリ ./selfcode が見つかりません。先にビルドしてください:" >&2
  echo "  (cd rust && cargo build --release) && cp rust/target/release/selfcode ./selfcode" >&2
  exit 1
fi
PORT="${PORT:-3339}" exec ./selfcode
