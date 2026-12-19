#!/bin/bash
set -euo pipefail

# ============================================================
# LXD セットアップスクリプト (Ubuntu / CachyOS・Arch Linux 対応)
# 何度実行しても安全。既に設定済みの項目はスキップします。
#
# OS 判別:
#   - Arch 系 (CachyOS 等): LXD は pacman で導入し、lxd.socket /
#     lxd.service を有効化。/etc/subuid・/etc/subgid の root
#     マッピングを保証。firewalld にも配慮 (ベストエフォート)。
#   - Debian 系: LXD は apt 版 (lxd パッケージ) で導入 (snap 不使用)。
#   - Ubuntu 系: LXD は snap で導入 (従来どおり)。
# 共通:
#   - Btrfs 環境では workspace 配下の lxd-pool・lxd-data を独立サブボリューム化
#     (snapper のシステムスナップショットから除外するため。非Btrfs 環境や
#     空でない既存ディレクトリでは何もしない)。
#   - Btrfs 上ではストレージドライバーに btrfs、それ以外は dir を使う。
# ============================================================

# インストール先はプライマリユーザーの workspace 配下に統一する。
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
LXD_POOL_DIR="${LXD_POOL_DIR:-$TARGET_HOME/workspace/easylxd/lxd-pool}"
LXD_DATA_DIR="${LXD_DATA_DIR:-$TARGET_HOME/workspace/lxd-data}"

# ------------------------------------------------------------
# OS 判別 (/etc/os-release の ID / ID_LIKE で判定)
#   IS_ARCH=true   → CachyOS / Arch Linux 系 (pacman 前提)
#   IS_DEBIAN=true → Debian 系 (apt 前提、LXD は apt 版)
#   それ以外       → Ubuntu 系 (snap 前提)
# ------------------------------------------------------------
IS_ARCH=false
IS_DEBIAN=false
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID:-}" in
    debian) IS_DEBIAN=true ;;
  esac
  case "${ID_LIKE:-} ${ID:-}" in
    *arch*) IS_ARCH=true ;;
  esac
fi
if [ "$IS_ARCH" = true ]; then
  echo "[INFO] Arch 系として検出しました (${PRETTY_NAME:-$ID})"
fi

# root 実行時は sudo 不要、一般ユーザー実行時は sudo を付ける。
SUDO=""
if [ "$(id -u)" -ne 0 ]; then
  SUDO="sudo"
fi

# ------------------------------------------------------------
# Btrfsサブボリュームの保証
#   親ディレクトリが Btrfs の場合、指定ディレクトリを独立サブボリューム化する。
#   目的: snapper のシステムスナップショット (@) からコンテナ実体・
#   共有データを除外し、肥大化と rollback 時の巻き込みを防ぐ。
#   fstab 追記は不要 (親ボリューム内に自動で現れる)。
#   - 既にサブボリューム → スキップ
#   - 存在しない / 空ディレクトリ → サブボリュームとして作成
#   - 空でない通常ディレクトリ → データ保護のためスキップ (警告のみ)
#   - 非Btrfs / btrfs コマンド無し → 何もしない
#   Ubuntu (ext4/zfs 等) では常に何もしないため安全。
# ------------------------------------------------------------
ensure_btrfs_subvolume() {
  local dir="$1"
  # btrfs コマンドが無い環境では通常ディレクトリとして作成するだけ。
  command -v btrfs &>/dev/null || { mkdir -p "$dir"; return 0; }
  local parent
  parent="$(dirname "$dir")"
  [ -d "$parent" ] || mkdir -p "$parent"
  if [ "$(stat -f -c %T "$parent" 2>/dev/null)" != "btrfs" ]; then
    mkdir -p "$dir"
    return 0
  fi
  if [ -d "$dir" ] || [ -e "$dir" ]; then
    if btrfs subvolume show "$dir" &>/dev/null; then
      echo "[SKIP] $dir は既に Btrfs サブボリュームです"
      return 0
    fi
    if [ -d "$dir" ] && [ -z "$(ls -A "$dir" 2>/dev/null)" ]; then
      echo "[RUN]  空ディレクトリ $dir をサブボリュームに置き換えます..."
      rmdir "$dir"
    else
      echo "[WARN] $dir は空でない通常ディレクトリのためサブボリューム化をスキップします"
      echo "       移行する場合はコンテナ停止→退避→削除→subvolume create→復元してください"
      return 0
    fi
  fi
  echo "[RUN]  Btrfs サブボリューム $dir を作成します..."
  btrfs subvolume create "$dir"
}

# Btrfs上なら btrfs ドライバー、そうでなければ dir ドライバーを使う。
wanted_storage_driver() {
  if command -v btrfs &>/dev/null && [ "$(stat -f -c %T "$(dirname "$LXD_POOL_DIR")" 2>/dev/null)" = "btrfs" ]; then
    echo "btrfs"
  else
    echo "dir"
  fi
}

# ------------------------------------------------------------
# プール残骸サブボリュームの除去
#   LXD の DB に default プールが登録されていないのに $LXD_POOL_DIR に
#   LXD 作成の子サブボリューム (containers/ images/ 等) が残っていると、
#   `lxc storage create` が "not empty" で失敗し、再インストールしても
#   同じ箇所で失敗し続ける (CachyOS の sidebar 再インストールで実例あり)。
#   呼び出し前にインスタンス・カスタムボリュームが無いことは確認済みの
#   ため、LXD 標準の子名だけに限定して除去し、プール再作成を回復させる。
#   LXD 標準以外のファイルが1つでもあれば保護のため何もせず 1 を返す。
# ------------------------------------------------------------
cleanup_orphan_pool_subvolumes() {
  local dir="$1"
  local allowed_re='^(containers|containers-snapshots|custom|custom-snapshots|images|virtual-machines|virtual-machines-snapshots|deleted|buckets)$'
  local entry base
  local has_foreign=false
  local has_target=false
  shopt -s nullglob dotglob
  for entry in "$dir"/*; do
    base="$(basename "$entry")"
    if [[ "$base" =~ $allowed_re ]]; then
      has_target=true
    else
      echo "[WARN] $entry は LXD 標準のプール内容ではないため残骸除去を中止します"
      has_foreign=true
    fi
  done
  shopt -u nullglob dotglob
  if [ "$has_foreign" = true ]; then
    echo "       手動で確認してください: ls -la $dir / btrfs subvolume list $dir"
    echo "       中身を退避・削除してから再実行してください。"
    return 1
  fi
  if [ "$has_target" = false ]; then
    return 0
  fi
  # 子 subvolume を先に消すため、パス長の降順 (深い階層優先) で削除する。
  # (ファイル名の改行は LXD 標準名に現れない前提。スペースは f2- で保持。)
  find "$dir" -mindepth 1 2>/dev/null \
    | awk '{ print length, $0 }' | sort -rn | cut -d' ' -f2- \
    | while IFS= read -r entry; do
        if btrfs subvolume show "$entry" &>/dev/null; then
          echo "[RUN]  残骸サブボリュームを削除します: $entry"
          btrfs subvolume delete "$entry" || echo "[WARN] $entry の削除に失敗しました"
        fi
      done
  # subvolume でない残り (通常ファイル・空ディレクトリ) を除去する。
  find "$dir" -mindepth 1 -exec rm -rf -- {} + 2>/dev/null || true
  return 0
}

# ------------------------------------------------------------
# オプション解析
#   --skip-pool : ストレージプール関連の処理をスキップする。
#                 サーバアップデート時に UI から実行される場合に指定され、
#                 default プールが workspace 配下以外の既存環境で
#                 プールの削除・再作成が走ってエラー/データ破壊になるのを防ぐ。
#                 初回インストール時は指定しないため従来通りプールを変更する。
# ------------------------------------------------------------
SKIP_POOL=false
for arg in "$@"; do
  case "$arg" in
    --skip-pool) SKIP_POOL=true ;;
    *)
      echo "ERROR: 不明なオプション: $arg"
      echo "使い方: $0 [--skip-pool]"
      exit 1
      ;;
  esac
done

# ------------------------------------------------------------
# 1. LXD インストール
# ------------------------------------------------------------
if [ "$IS_ARCH" = true ]; then
  # --- Arch 系: pacman で導入 (ArchWiki: 導入後は lxd.socket を enable。
  #     自動起動させたい場合は lxd.service も enable する) ---
  if command -v lxc &>/dev/null && command -v lxd &>/dev/null; then
    echo "[SKIP] LXD は既にインストール済みです"
  else
    echo "[RUN]  LXD をインストールします (pacman)..."
    pacman -Sy --needed --noconfirm lxd
  fi
  command -v lxc &>/dev/null || { echo "ERROR: lxc コマンドが見つかりません"; exit 1; }

  # socket activation (オンデマンド起動) + service (自動起動) を両方有効化。
  # どちらか一方が無効でも起動できるよう冪等に設定する。
  echo "[RUN]  lxd.socket / lxd.service を有効化します..."
  systemctl enable --now lxd.socket 2>/dev/null || systemctl enable lxd.socket || true
  systemctl enable lxd.service 2>/dev/null || true
  systemctl start lxd.service 2>/dev/null || systemctl start lxd.socket 2>/dev/null || true
  # lxcfs がある場合は有効化 (コンテナ内のリソース表示用)
  if systemctl cat lxcfs.service &>/dev/null; then
    systemctl enable --now lxcfs.service 2>/dev/null || true
  fi
elif [ "$IS_DEBIAN" = true ]; then
  # --- Debian 系: apt 版 LXD で導入 (snap 不使用) ---
  # Debian の lxd パッケージは lxd.socket / lxd.service / lxcfs を提供する。
  LXD_FOUND=false
  if [ -x /usr/bin/lxd ] || [ -x /usr/sbin/lxd ]; then
    LXD_FOUND=true
  fi

  if [ "$LXD_FOUND" = true ]; then
    echo "[SKIP] LXD は既にインストール済みです"
  else
    echo "[RUN]  LXD をインストールします (apt)..."
    $SUDO apt-get update -qq || true
    $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y lxd
    $SUDO systemctl enable lxd.socket 2>/dev/null || true
    $SUDO systemctl enable lxd.service 2>/dev/null || true
  fi
  # socket activation (オンデマンド起動) + service (自動起動) を両方有効化。
  echo "[RUN]  lxd.socket / lxd.service を有効化します..."
  $SUDO systemctl enable --now lxd.socket 2>/dev/null || $SUDO systemctl enable lxd.socket 2>/dev/null || true
  $SUDO systemctl enable lxd.service 2>/dev/null || true
  $SUDO systemctl start lxd.service 2>/dev/null || $SUDO systemctl start lxd.socket 2>/dev/null || true
  if systemctl cat lxcfs.service &>/dev/null; then
    $SUDO systemctl enable --now lxcfs.service 2>/dev/null || true
  fi
else
  # --- Ubuntu 系: snap で導入 ---
  #    判定は「snap list lxd で snap が登録されているか」+「実バイナリ
  #    /snap/bin/lxc が存在するか」のみを信頼する。
  #    Ubuntu の lxd-installer パッケージは /usr/sbin/lxc 等にダミーの
  #    ラッパースクリプトを置くため、command -v lxc や /usr/bin/lxc の
  #    存在チェックでは本物と誤認され、未インストールなのに [SKIP] に
  #    なってしまう（ラッパーは "Would you like to install LXD snap now"
  #    と問い合わせてくるので、これが出たら検出ミスのサイン）。
  #    snap 登録のみで実バイナリが無い場合は無効化されているので復旧する。
  LXD_FOUND=false
  if snap list lxd &>/dev/null; then
    $SUDO snap enable lxd 2>/dev/null || true
    if [ -x /snap/bin/lxc ]; then
      LXD_FOUND=true
    else
      echo "ERROR: LXD snap が無効化されており有効化できません。以下を確認してください:"
      echo "  sudo snap enable lxd"
      exit 1
    fi
  fi

  if [ "$LXD_FOUND" = true ]; then
    echo "[SKIP] LXD は既にインストール済みです"
  elif command -v snap &>/dev/null; then
    echo "[RUN]  LXD をインストールします..."
    $SUDO snap install lxd
  else
    echo "ERROR: snap が見つかりません。LXD を手動でインストールしてから再実行してください:"
    echo "  sudo snap install lxd"
    exit 1
  fi
fi

# ------------------------------------------------------------
# 2. LXD 初期化（本当に未初期化の時だけ実行）
#    ※ lxc info はデーモンが応答すれば成功するため、未初期化でも
#      ここを通ってしまう。ブリッジ/eth0 の保証は後続ステップで行う。
# ------------------------------------------------------------
if $SUDO lxc info &>/dev/null; then
  echo "[SKIP] LXD は既に初期化済みです"
else
  echo "[RUN]  LXD を初期化します..."
  $SUDO lxd init --minimal
fi

# ------------------------------------------------------------
# 3. 非特権コンテナ用の subuid/subgid を保証 (Arch 系のみ)
#    Ubuntu (snap) では自動設定されるが、Arch では手動が必要な場合がある。
#    LXD は既定でホスト側に約10億個の ID 範囲を要求するため
#    root:1000000:1000000000 が必要 (ArchWiki 推奨)。
#    加えて EasyLXD の workspace/lxd-data 共有で使う raw.idmap "both 1000 1000"
#    のため root:1000:1 の委譲も必要。
# ------------------------------------------------------------
if [ "$IS_ARCH" = true ]; then
  for f in /etc/subuid /etc/subgid; do
    if [ ! -f "$f" ]; then
      echo "[RUN]  $f を作成します..."
      $SUDO touch "$f"
    fi
    if grep -q '^root:1000000:1000000000' "$f" && grep -q '^root:1000:1' "$f"; then
      echo "[SKIP] $f の root マッピングは設定済みです"
    else
      echo "[RUN]  $f の root マッピングを設定します..."
      grep -v '^root:' "$f" > "$f.tmp" || true
      $SUDO cp "$f.tmp" "$f"
      rm -f "$f.tmp"
      echo 'root:1000000:1000000000' | $SUDO tee -a "$f" >/dev/null
      echo 'root:1000:1' | $SUDO tee -a "$f" >/dev/null
    fi
  done
fi

# Debian apt版LXDは _lxd ユーザーのsubuid/subgid範囲 (例: _lxd:165536:10000001)
# をコンテナのidmapに使うが、LXDデーモンはrootで動くため、newuidmapが
# 「uid range ... not allowed」で拒否してコンテナが起動しない。
# rootにも同じ範囲と、raw.idmap "both 1000 1000" 用の root:1000:1 を委譲する。
if [ "$IS_DEBIAN" = true ]; then
  for f in /etc/subuid /etc/subgid; do
    if [ ! -f "$f" ]; then
      echo "[RUN]  $f を作成します..."
      $SUDO touch "$f"
    fi
    LXD_RANGE=$(grep '^_lxd:' "$f" | head -n1 | cut -d: -f2-3)
    if [ -n "$LXD_RANGE" ] && ! grep -qx "root:$LXD_RANGE" "$f"; then
      echo "[RUN]  $f に root:$LXD_RANGE を追加します (_lxd範囲のroot委譲)..."
      echo "root:$LXD_RANGE" | $SUDO tee -a "$f" >/dev/null
    else
      echo "[SKIP] $f の root への _lxd範囲委譲は設定済みです"
    fi
    if ! grep -qx 'root:1000:1' "$f"; then
      echo "[RUN]  $f に root:1000:1 を追加します..."
      echo 'root:1000:1' | $SUDO tee -a "$f" >/dev/null
    fi
  done
fi

# ------------------------------------------------------------
# 4. ネットワークブリッジ lxdbr0 を保証（NAT有効）
#    手動でプールだけ設定された環境では lxdbr0 が無く、コンテナに
#    NIC が付かず疎通できないため、初期化の成否に関係なく保証する。
# ------------------------------------------------------------
if $SUDO lxc network show lxdbr0 &>/dev/null; then
  echo "[SKIP] lxdbr0 は既に存在します"
else
  echo "[RUN]  lxdbr0 を作成します（IPv4 NAT有効）..."
  $SUDO lxc network create lxdbr0 ipv4.nat=true
fi

# ------------------------------------------------------------
# 5. default プロファイルへの eth0 (lxdbr0) 割り当てを保証
# ------------------------------------------------------------
if $SUDO lxc profile device list default 2>/dev/null | grep -qw eth0; then
  echo "[SKIP] default プロファイルには eth0 が設定済みです"
else
  echo "[RUN]  default プロファイルに eth0 を追加します..."
  $SUDO lxc profile device add default eth0 nic network=lxdbr0 name=eth0
fi

# ------------------------------------------------------------
# 6. コンテナの外部疎通を保証（IP転送・ファイアウォール）
# ------------------------------------------------------------
if [ "$(sysctl -n net.ipv4.ip_forward)" = "1" ]; then
  echo "[SKIP] IP転送は既に有効です"
else
  echo "[RUN]  IP転送を有効化します（永続設定含む）..."
  $SUDO sysctl -w net.ipv4.ip_forward=1 >/dev/null
  echo 'net.ipv4.ip_forward=1' | $SUDO tee /etc/sysctl.d/99-easy-lxd-forward.conf >/dev/null
fi

if command -v ufw &>/dev/null && $SUDO ufw status 2>/dev/null | grep -q "Status: active"; then
  if $SUDO ufw status | grep -q "allow in on lxdbr0"; then
    echo "[SKIP] ufw は既に lxdbr0 を許可しています"
  else
    echo "[RUN]  ufw に lxdbr0 の転送許可を追加します..."
    $SUDO ufw allow in on lxdbr0 || true
    $SUDO ufw route allow in on lxdbr0 || true
  fi
fi

# firewalld が有効な場合、lxdbr0 を trusted ゾーンに入れる (ベストエフォート)。
# CachyOS 等で firewalld が既定のため追加。ufw 環境では何もしない。
if command -v firewall-cmd &>/dev/null && firewall-cmd --state 2>/dev/null | grep -q running; then
  if firewall-cmd --zone=trusted --query-interface=lxdbr0 &>/dev/null; then
    echo "[SKIP] firewalld は既に lxdbr0 を trusted にしています"
  else
    echo "[RUN]  firewalld の trusted ゾーンに lxdbr0 を追加します..."
    firewall-cmd --permanent --zone=trusted --add-interface=lxdbr0 || true
    firewall-cmd --reload || true
  fi
fi

# ------------------------------------------------------------
# 6b. 実行中カーネルとモジュールの不整合を検出 (CachyOS/Arch で多発)
#    pacman でカーネル更新後に再起動していないと /lib/modules/$(uname -r)
#    が存在せず、`ip link add ... type veth` が "Unknown device type" で
#    失敗し、コンテナ作成が eth0 開始エラーになる。
#    検出のみ (非破壊)。再起動は促すだけで自動では行わない。
# ------------------------------------------------------------
KVER="$(uname -r)"
if [ ! -d "/lib/modules/$KVER" ]; then
  echo "[WARN] 実行中カーネル ($KVER) 用のモジュールが見つかりません。"
  echo "       カーネル更新後に再起動していない可能性があります。"
  echo "       再起動するまでコンテナ作成 (veth) が失敗します: sudo reboot"
else
  echo "[SKIP] カーネルモジュールは実行中カーネルと一致しています ($KVER)"
fi
# veth モジュールのロード確認 (ベストエフォート。組み込みの場合は何もしない)。
if command -v modprobe &>/dev/null; then
  modprobe veth 2>/dev/null || true
fi
if ip link add evprobe0 type veth peer name evprobe1 &>/dev/null; then
  ip link del evprobe0 &>/dev/null || true
  echo "[SKIP] veth インターフェースを作成できます"
else
  echo "[WARN] veth インターフェースを作成できません (ip link add type veth が失敗)。"
  echo "       カーネル更新後の再起動が必要な可能性があります: sudo reboot"
fi

# ------------------------------------------------------------
# 7. ストレージプールを workspace/easylxd/lxd-pool に変更
#    Btrfs上ならサブボリューム化 + btrfs ドライバー、非Btrfsなら
#    通常ディレクトリ + dir ドライバー (Ubuntu の ext4/zfs 等では
#    従来どおり dir になる)。
#    （default プールが無い状態でも必ず作成する）
#    中断された初回インストールの残骸で再作成が "not empty" になる
#    場合は LXD 標準の子名に限定して除去し再試行する (sidebar 再
#    インストールの無限失敗を防ぐ)。
#    --skip-pool 指定時（サーバアップデート時）はスキップ。
# ------------------------------------------------------------
# 共有データ (LXD_DATA_DIR) もプール処理の成否に関わらずサブボリューム化だけは保証する
# (snapper 除外のため。--skip-pool 時も実行される)。
# 非Btrfs 環境では何もしないため Ubuntu でも安全。
ensure_btrfs_subvolume "$LXD_DATA_DIR" || true
# 旧 /opt/lxd-data にデータが残っていて新置き場が空なら移行する (後方互換)
if [ -d /opt/lxd-data ] && [ -d "$LXD_DATA_DIR" ] && [ -z "$(ls -A "$LXD_DATA_DIR" 2>/dev/null)" ]; then
  echo "[RUN] 旧 /opt/lxd-data のデータを $LXD_DATA_DIR へ移行します..."
  cp -a /opt/lxd-data/. "$LXD_DATA_DIR"/ || true
fi
if [ -d "$LXD_DATA_DIR" ]; then
  chown -R 1000:1000 "$LXD_DATA_DIR" 2>/dev/null || true
  chmod -R 775 "$LXD_DATA_DIR" 2>/dev/null || true
fi

if [ "$SKIP_POOL" = true ]; then
  echo "[SKIP] サーバアップデートのためストレージプールの変更をスキップします"
else
  ensure_btrfs_subvolume "$LXD_POOL_DIR" || true
  $SUDO mkdir -p "$LXD_POOL_DIR"

  WANT_DRIVER="$(wanted_storage_driver)"
  echo "[INFO] ストレージドライバー: $WANT_DRIVER (source=$LXD_POOL_DIR)"

  CURRENT_SOURCE=$($SUDO lxc storage get default source 2>/dev/null || echo "")
  CURRENT_DRIVER=$($SUDO lxc storage show default 2>/dev/null | awk -F': *' '$1=="driver" {print $2}' || echo "")
  if [ "$CURRENT_SOURCE" = "$LXD_POOL_DIR" ] && { [ -z "$CURRENT_DRIVER" ] || [ "$CURRENT_DRIVER" = "$WANT_DRIVER" ]; }; then
    echo "[SKIP] Storage pool は既に $LXD_POOL_DIR を向いています"
  else
    echo "[RUN]  Storage pool を $LXD_POOL_DIR ($WANT_DRIVER) に変更します..."
    if $SUDO lxc storage show default &>/dev/null; then
      # インスタンスやカスタムボリュームが残っているとプール削除できない。
      # 中途半端な削除を避けるため事前に検出して中断する。
      if $SUDO lxc list --format csv -c n 2>/dev/null | grep -q .; then
        echo "ERROR: インスタンスが残っているためストレージプールを変更できません。"
        echo "       先に全インスタンスを削除 (lxc delete --force <name>) してから再実行してください。"
        exit 1
      fi
      if $SUDO lxc storage volume list default --format csv 2>/dev/null | grep -q .; then
        echo "ERROR: カスタムボリュームが残っているためストレージプールを変更できません。"
        echo "       先にボリュームを削除してから再実行してください。"
        exit 1
      fi
      # default プールを参照しているプロファイルデバイスを先に外す
      $SUDO lxc profile device remove default root 2>/dev/null || true
      $SUDO lxc storage delete default
    fi
    # DB 未登録の残骸サブボリュームが残っていると btrfs プールの再作成が
    # "not empty" で失敗する (中断された初回インストールの残骸など)。
    # その場合は LXD 標準の子名に限定して除去し、1回だけ再試行する。
    # それ以外のエラーはそのまま表示して中断する。
    POOL_ERR_FILE="$(mktemp /tmp/easylxd-pool-err.XXXXXXXX)"
    if $SUDO lxc storage create default "$WANT_DRIVER" source="$LXD_POOL_DIR" 2>"$POOL_ERR_FILE"; then
      rm -f "$POOL_ERR_FILE"
    elif grep -qi "not empty" "$POOL_ERR_FILE"; then
      cat "$POOL_ERR_FILE" >&2
      rm -f "$POOL_ERR_FILE"
      echo "[RUN]  孤立したプール残骸を除去して再試行します..."
      cleanup_orphan_pool_subvolumes "$LXD_POOL_DIR"
      $SUDO lxc storage create default "$WANT_DRIVER" source="$LXD_POOL_DIR"
    else
      cat "$POOL_ERR_FILE" >&2
      rm -f "$POOL_ERR_FILE"
      exit 1
    fi
  fi

  # ------------------------------------------------------------
  # 8. default プロファイルへの root ディスク割り当てを保証
  #    （プール名に依存するため --skip-pool 時は上と合わせてスキップ）
  # ------------------------------------------------------------
  if $SUDO lxc profile device list default 2>/dev/null | grep -qw "root"; then
    echo "[SKIP] default プロファイルには root ディスクが設定済みです"
  else
    echo "[RUN]  default プロファイルに root ディスクを追加します..."
    $SUDO lxc profile device add default root disk path=/ pool=default
  fi
fi

# ------------------------------------------------------------
# 9. HTTPS API (lxd-ui 用 :8443) は明示的に有効化しない
#    LXD 側で自動的に有効になる場合はそのままとするが、
#    本スクリプトからは `lxc config set core.https_address` を実行しない。
# ------------------------------------------------------------

# ------------------------------------------------------------
# 10. ユーザーを lxd グループに追加
# ------------------------------------------------------------
TARGET_USER="${SUDO_USER:-${USER:-root}}"
if id -nG "$TARGET_USER" | grep -qw lxd; then
  echo "[SKIP] $TARGET_USER は既に lxd グループのメンバーです"
else
  echo "[RUN]  $TARGET_USER を lxd グループに追加します..."
  $SUDO usermod -aG lxd "$TARGET_USER"
  NEED_RELOGIN=true
fi

# ------------------------------------------------------------
# 完了メッセージ
# ------------------------------------------------------------
echo ""
echo "=========================================="
echo " LXD セットアップ完了"
echo "=========================================="
if [ "${NEED_RELOGIN:-false}" = "true" ]; then
  echo ""
  echo "※ グループ変更を反映するため、一度ログアウト＆再ログインしてください"
fi
echo ""
