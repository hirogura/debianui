#!/usr/bin/env bash
# debian-UI に同梱された VM Manager ソースをインストール先へ反映する。
# サーバーは Rust 版のため、GitHub Releases の musl 静的バイナリを優先取得し
# (sha256 検証付き)、取得できない場合のみ反映先で cargo build --release
# --target x86_64-unknown-linux-musl してバイナリを配置する。
# venv / 生成された設定・ログは保持する。noVNC もシステム配置先へ反映する。
set -euo pipefail

# sudo 経由でも対象ユーザーのホームを使う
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

SRC="$TARGET_HOME/workspace/debianui/debianui-main/vmmanager"
NEW_DEST="$TARGET_HOME/workspace/vmmanager/vmmanager-main"
LEGACY_DEST="/opt/vm-manage"
NOVNC_DIR="/usr/share/novnc"

[[ -d "$SRC" ]] || { echo "同梱ソースが見つかりません: $SRC" >&2; exit 1; }
if [[ -d "$NEW_DEST" ]]; then
  DEST="$NEW_DEST"
elif [[ -d "$LEGACY_DEST" ]]; then
  DEST="$LEGACY_DEST"
else
  echo "VM Manager のインストール先が見つかりません。先にインストールしてください。" >&2
  exit 1
fi

# sudo 経由では対象ユーザーの ~/.cargo/bin が PATH に無いことがある
export PATH="$TARGET_HOME/.cargo/bin:$PATH"

# ---- Rust バイナリ取得 ----
# GitHub Releases の musl 静的バイナリを優先取得し (sha256 検証付き)、
# 取得できない場合のみ同梱ソースから cargo build (musl 静的リンク) に
# フォールバックする。取得タグは現在の debian-UI バージョンに対応するタグを
# 先に試し、無ければ latest を試す。DEBIANUI_RELEASE_REPO /
# DEBIANUI_RELEASE_TAG で取得先を上書きでき、上書き時はそのタグのみ試す
# (install スクリプト側と揃えた環境変数)。
DEBIANUI_VERSION="v7.4.0"
RELEASE_REPO="${DEBIANUI_RELEASE_REPO:-hirogura/debianui}"
RELEASE_TAG="${DEBIANUI_RELEASE_TAG:-}"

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
  if [[ "$tag" == "latest" ]]; then
    base="https://github.com/${RELEASE_REPO}/releases/latest/download"
  else
    base="https://github.com/${RELEASE_REPO}/releases/download/${tag}"
  fi
  tmpdir=$(mktemp -d) || return 1
  echo "Releaseバイナリを取得します: ${base}/${asset}"
  if ! download_file "${base}/${asset}" "$tmpdir/$asset" || [[ ! -s "$tmpdir/$asset" ]]; then
    echo "Releaseバイナリを取得できませんでした (${tag})。" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! download_file "${base}/${asset}.sha256" "$tmpdir/${asset}.sha256" || [[ ! -s "$tmpdir/${asset}.sha256" ]]; then
    echo "sha256 ファイルを取得できませんでした (${tag})。このバイナリは使いません。" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  expected=$(awk 'NR == 1 { print tolower($1) }' "$tmpdir/${asset}.sha256") || expected=""
  if [[ ! "$expected" =~ ^[0-9a-f]{64}$ ]]; then
    echo "sha256 ファイルの形式が不正です (${tag})。このバイナリは使いません。" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! command -v sha256sum >/dev/null 2>&1; then
    echo "sha256sum が見つからないため検証できません。このバイナリは使いません。" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  actual=$(sha256sum "$tmpdir/$asset" | awk '{ print tolower($1) }') || actual=""
  if [[ "$actual" != "$expected" ]]; then
    echo "sha256 が一致しません (${tag})。このバイナリは使いません。" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  if ! install -m 0755 "$tmpdir/$asset" "$dest"; then
    echo "Releaseバイナリの配置に失敗しました: $dest" >&2
    rm -rf "$tmpdir"
    return 1
  fi
  rm -rf "$tmpdir"
  echo "Releaseバイナリを配置しました (sha256 検証済み, ${tag}): $dest"
  return 0
}

fetch_rust_binary() {
  local asset="$1" dest="$2" rust_dir="$3" bin_name="$4"
  local tags=()
  if [[ -n "$RELEASE_TAG" ]]; then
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
  echo "Releaseバイナリを取得できなかったため、cargo build にフォールバックします..."
  # フォールバック時のみ cargo / musl-gcc が必要
  command -v cargo >/dev/null 2>&1 || {
    echo "cargo が見つかりません。Rustツールチェーンをインストールしてください (例: curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal)。" >&2
    return 1
  }
  # musl 静的リンクには musl-gcc が必要 (ring 等の C コードを含むクレートのため)
  command -v musl-gcc >/dev/null 2>&1 || {
    echo "musl-gcc が見つかりません。インストールしてください (例: sudo apt-get install -y musl-tools / sudo pacman -S musl)。" >&2
    return 1
  }
  # rustup のツールチェーンは対象ユーザー側にあるため、root 実行時はそのユーザーでビルドする
  if [[ "$(id -u)" -eq 0 && -n "$PRIMARY_USER" && "$PRIMARY_USER" != "root" ]]; then
    runuser -u "$PRIMARY_USER" -- env HOME="$TARGET_HOME" PATH="$TARGET_HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" bash -c "cd '$rust_dir' && (rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true) && cargo build --release --target x86_64-unknown-linux-musl" || return 1
  else
    (cd "$rust_dir" && (rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true) && cargo build --release --target x86_64-unknown-linux-musl) || return 1
  fi
  install -m 0755 "$rust_dir/target/x86_64-unknown-linux-musl/release/$bin_name" "$dest"
}


echo "同梱ソースを反映します: $SRC -> $DEST"
tar -C "$SRC" \
  --exclude='venv' --exclude='websockify-targets.cfg' --exclude='logs' \
  --exclude='rust/target' --exclude='vmmanager' \
  -cf - . | tar -C "$DEST" -xf -

if [[ -d "$SRC/novnc/core" && -d "$NOVNC_DIR" ]]; then
  echo "noVNC を反映します: $NOVNC_DIR"
  cp -a "$SRC/novnc/." "$NOVNC_DIR/"
fi

fetch_rust_binary "vmmanager-x86_64-unknown-linux-musl" "$DEST/vmmanager" "$DEST/rust" "vmmanager"

# 既存インストールの systemd unit が Python 版 (ExecStart が
# venv/bin/python .../app.py) のままなら、Rust バイナリ起動へ書き換える。
# 既に Rust 版なら何もしない (冪等)。unit が無い / 想定外の ExecStart /
# 書き換え失敗の場合は警告を表示するだけで全体は止めず、従来通り
# 再起動を試みる (下のテンプレート再生成でも救済する)。
ensure_rust_unit() {
  local service="$1" binary="$2"
  local unit_dir="${SYSTEMD_UNIT_DIR:-/etc/systemd/system}"
  local unit="$unit_dir/${service}.service"
  if [[ ! -f "$unit" ]]; then
    echo "警告: $unit が見つからないため、unit の書き換えをスキップします。" >&2
    return 0
  fi
  local exec_cmd
  exec_cmd=$(sed -n 's/^ExecStart=//p' "$unit" | head -n 1)
  if [[ -z "$exec_cmd" ]]; then
    echo "警告: $unit に ExecStart が無いため、unit の書き換えをスキップします。" >&2
    return 0
  fi
  if [[ "$exec_cmd" == "$binary" || "$exec_cmd" == "$binary "* ]]; then
    return 0
  fi
  if [[ ! "$exec_cmd" =~ (venv/bin/python|app\.py) ]]; then
    echo "警告: $unit の ExecStart が想定外 ($exec_cmd) のため、書き換えをスキップします。" >&2
    return 0
  fi
  if [[ ! -e "$unit.bak-python" ]]; then
    if ! cp -a "$unit" "$unit.bak-python"; then
      echo "警告: $unit のバックアップに失敗したため、書き換えをスキップします (sudo で実行してください)。" >&2
      return 0
    fi
  fi
  local tmp
  tmp=$(mktemp) || { echo "警告: 一時ファイルを作成できないため、unit の書き換えをスキップします。" >&2; return 0; }
  if NEW_EXEC="$binary" awk '
      /^ExecStart=/ && $0 ~ /(venv\/bin\/python|app\.py)/ {
        print "ExecStart=" ENVIRON["NEW_EXEC"]; next
      }
      { print }
    ' "$unit" > "$tmp" && cat "$tmp" > "$unit"; then
    rm -f "$tmp"
    echo "$unit の ExecStart を Rust 版 ($binary) へ書き換えました (旧 unit: $unit.bak-python)。"
    if [[ "$unit_dir" == "/etc/systemd/system" ]]; then
      systemctl daemon-reload || echo "警告: systemctl daemon-reload に失敗しました。" >&2
    fi
  else
    rm -f "$tmp"
    echo "警告: $unit の書き換えに失敗しました (sudo で実行してください)。" >&2
  fi
  return 0
}

ensure_rust_unit vm-manage "$DEST/vmmanager"
# unit テンプレートが新しい場合に備え、ExecStart が Rust 版でなければ
# テンプレートから再生成する (ensure_rust_unit で書き換え済みの場合はそのまま)。
if [[ -f "$SRC/vm-manage.service" && -d /etc/systemd/system ]] && \
   ! grep -q "^ExecStart=$DEST/vmmanager" /etc/systemd/system/vm-manage.service 2>/dev/null; then
  sed "s|__VMMANAGER_DIR__|$DEST|g" "$SRC/vm-manage.service" \
    > /etc/systemd/system/vm-manage.service
  systemctl daemon-reload
fi

systemctl restart vm-manage.service
echo "VM Manager (Rust版) を反映し、サービスを再起動しました。"
