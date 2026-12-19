#!/bin/bash
# ============================================================
# bing-wallpaper: Bing の今日の画像を取得し、
#                 デスクトップ壁紙に設定する (Snap 不要)
# ------------------------------------------------------------
# /etc/cron.d/bing-wallpaper から root として
#   毎日 07:30 と PC 起動時 (@reboot) に実行されるほか、ログイン時の
#   autostart (~/.config/autostart/bing-wallpaper.desktop) から
#   対象ユーザー本人としても実行される。
# その日の画像を取得済みの場合はダウンロードをスキップし、
# 壁紙の再適用だけを行う (1日1回取得を保証)。
# 画像は ~/Pictures/bing-wallpaper.jpg に保存する。
#
# 壁紙の適用は Xfce (xfconf-query + xfdesktop --reload) を優先し、
# xfconf-query が無い環境では GNOME (gsettings) にフォールバックする。
#
# 引数:
#   --force, -f  本日分を取得済みでも強制的に再取得する
#   <username>   対象ユーザー (省略時は UID>=1000 の /home 配下ユーザー)
# ============================================================
set -u

RUN_USER=""
FORCE=0
for arg in "$@"; do
    case "$arg" in
        --force|-f) FORCE=1 ;;
        *) RUN_USER="$arg" ;;
    esac
done

if [ -z "$RUN_USER" ]; then
    RUN_USER="$(getent passwd | awk -F: '$3 >= 1000 && $3 < 65540 && $6 ~ /^\/home\// {print $1; exit}')"
fi
[ -n "$RUN_USER" ] || { echo "error: 対象ユーザーを特定できません"; exit 1; }

RUN_UID="$(id -u "$RUN_USER")" || exit 1
RUN_HOME="$(getent passwd "$RUN_USER" | cut -d: -f6)"
[ -n "$RUN_HOME" ] || RUN_HOME="/home/$RUN_USER"

IMG_DIR="$RUN_HOME/Pictures"
IMG_FILE="$IMG_DIR/bing-wallpaper.jpg"
TMP_FILE="$IMG_DIR/.bing-wallpaper.jpg.tmp"
META_DIR="$RUN_HOME/.cache/bing-wallpaper"
METADATA_FILE="$META_DIR/info.txt"

# 起動直後はユーザーセッション (D-Bus) がまだ無いことがあるため、
# 壁紙設定時はこの秒数までセッションの立ち上がりを待つ。
SESSION_WAIT="${BING_WP_SESSION_WAIT:-180}"

today_jst() { TZ=Asia/Tokyo date '+%Y-%m-%d'; }

# --- デスクトップの壁紙に設定 ---
# root (cron) からでも本人 (autostart / SSH 手動実行) からでも動くよう、
# 実行ユーザーに合わせて接続方法を切り替える。DISPLAY や
# DBUS_SESSION_BUS_ADDRESS が未設定でも動くように補う。
apply_wallpaper() {
    if [ ! -d "/run/user/$RUN_UID" ] && [ "$SESSION_WAIT" -gt 0 ] 2>/dev/null; then
        waited=0
        while [ "$waited" -lt "$SESSION_WAIT" ]; do
            sleep 2
            waited=$((waited + 2))
            [ -d "/run/user/$RUN_UID" ] && break
        done
    fi
    if [ ! -d "/run/user/$RUN_UID" ]; then
        echo "warn: 画像は保存されましたが、ユーザーセッションがないため壁紙は更新されませんでした (/run/user/$RUN_UID 無し)"
        return 0
    fi

    local env_args=(
        env
        "DISPLAY=${DISPLAY:-:0}"
        "XDG_RUNTIME_DIR=/run/user/$RUN_UID"
        "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$RUN_UID/bus"
    )
    run_as_user() {
        if [ "$(id -u)" = "$RUN_UID" ]; then
            "${env_args[@]}" "$@"
        else
            sudo -u "$RUN_USER" "${env_args[@]}" "$@"
        fi
    }

    # --- Xfce: xfconf-query で設定 (5 = Zoomed: 画面全体に拡大) ---
    # モニターの指定形式は環境により monitor0 / monitor<出力名>/workspace0 等が
    # 混在するため、xrandr の接続中モニターと xfconf に既存のモニター定義の
    # 両方について、workspace0 付きと無しの両形式を設定する。
    if command -v xfconf-query >/dev/null 2>&1; then
        if run_as_user bash -c '
            W="$1"
            set_prop() {
                xfconf-query -c xfce4-desktop -p "$1" -t "$2" -s "$3" 2>/dev/null \
                    || xfconf-query -c xfce4-desktop -p "$1" -n -t "$2" -s "$3" 2>/dev/null || true
            }
            monitors=""
            if command -v xrandr >/dev/null 2>&1; then
                monitors="$(xrandr --query 2>/dev/null | awk "/ connected/{print \$1}")"
            fi
            monitors="$monitors $(xfconf-query -c xfce4-desktop -lv 2>/dev/null \
                | sed -n "s|/backdrop/screen[0-9]*/monitor\([^/]*\)/.*|\1|p" | sort -u)"
            applied=""
            for n in $monitors; do
                [ -n "$n" ] || continue
                for p in "/backdrop/screen0/monitor$n/workspace0" "/backdrop/screen0/monitor$n"; do
                    set_prop "$p/last-image" string "$W"
                    set_prop "$p/image-style" int 5
                    applied=1
                done
            done
            [ -n "$applied" ] || exit 1
            xfdesktop --reload >/dev/null 2>&1 || true
        ' _ "$IMG_FILE"; then
            echo "ok: 壁紙を更新しました (ユーザー: $RUN_USER / 画像: $IMG_FILE)"
            return 0
        fi
    fi

    # --- GNOME フォールバック (ユーザーのセッションバス経由) ---
    run_as_user gsettings set org.gnome.desktop.background picture-uri "file://$IMG_FILE" 2>/dev/null
    run_as_user gsettings set org.gnome.desktop.background picture-uri-dark "file://$IMG_FILE" 2>/dev/null
    echo "ok: 壁紙を更新しました (ユーザー: $RUN_USER / 画像: $IMG_FILE)"
}

# 取得に失敗した場合は既存の画像を再適用して正常終了する (手動実行でも)
apply_existing_or_fail() {
    if [ -s "$IMG_FILE" ]; then
        echo "warn: 新しい画像の取得に失敗したため、既存の画像を再適用します"
        apply_wallpaper
        exit 0
    fi
    echo "error: $1"
    exit 1
}

mkdir -p "$IMG_DIR" "$META_DIR"

# --- 本日分を取得済みならダウンロードをスキップ ---
LAST_DATE=""
if [ -f "$METADATA_FILE" ]; then
    LAST_DATE="$(sed -n 's/^date: *\([0-9][0-9-]*\).*/\1/p' "$METADATA_FILE" | head -1)"
fi
if [ "$FORCE" -ne 1 ] && [ -s "$IMG_FILE" ] && [ "$LAST_DATE" = "$(today_jst)" ]; then
    echo "skip: 本日分 ($LAST_DATE) は取得済みのためダウンロードを省略します"
    apply_wallpaper
    exit 0
fi

# --- Bing API で今日の画像情報を取得 (起動直後のネットワーク待ちも考慮して再試行) ---
API='https://www.bing.com/HPImageArchive.aspx?format=js&idx=0&n=1&mkt=ja-JP'
JSON=""
for attempt in $(seq 1 12); do
    JSON="$(curl -fsSL --max-time 30 "$API" 2>/dev/null)" && [ -n "$JSON" ] && break
    JSON=""
    [ "$attempt" -lt 12 ] && sleep 5
done
[ -n "$JSON" ] || apply_existing_or_fail "Bing API へのアクセスに失敗しました"

URL="$(printf '%s' "$JSON" | sed -n 's/.*"url" *: *"\([^"]*\)".*/\1/p' | head -1)"
URLBASE="$(printf '%s' "$JSON" | sed -n 's/.*"urlbase" *: *"\([^"]*\)".*/\1/p' | head -1)"
TITLE="$(printf '%s' "$JSON" | sed -n 's/.*"title" *: *"\([^"]*\)".*/\1/p' | head -1)"
COPYRIGHT="$(printf '%s' "$JSON" | sed -n 's/.*"copyright" *: *"\([^"]*\)".*/\1/p' | head -1)"
[ -n "$URL" ] || apply_existing_or_fail "画像 URL を取得できませんでした"

# --- 4K(UHD) 版を優先、失敗時は通常版にフォールバック ---
UHD_URL=""
[ -n "$URLBASE" ] && UHD_URL="https://www.bing.com${URLBASE}_UHD.jpg"

download_ok=0
if [ -n "$URLBASE" ] && curl -fsSL --max-time 120 -o "$TMP_FILE" "$UHD_URL" 2>/dev/null; then
    download_ok=1
fi
if [ "$download_ok" = 0 ]; then
    curl -fsSL --max-time 120 -o "$TMP_FILE" "https://www.bing.com${URL}" \
        || { rm -f "$TMP_FILE"; apply_existing_or_fail "画像のダウンロードに失敗しました"; }
fi

# `file` コマンドが無い環境でも判定できるよう、JPEG のマジックバイトで検証する
if [ "$(head -c 3 "$TMP_FILE" 2>/dev/null | od -An -tx1 | tr -d ' \n')" != "ffd8ff" ]; then
    rm -f "$TMP_FILE"
    apply_existing_or_fail "取得ファイルが画像ではありません"
fi

mv -f "$TMP_FILE" "$IMG_FILE"
{
    printf 'date: %s\n' "$(TZ=Asia/Tokyo date '+%Y-%m-%d %H:%M')"
    printf 'title: %s\n' "$TITLE"
    printf 'copyright: %s\n' "$COPYRIGHT"
} > "$METADATA_FILE"
chown -R "$RUN_USER:$(id -g "$RUN_USER")" "$IMG_DIR" "$META_DIR" || true

apply_wallpaper
echo "title: $TITLE"
echo "copyright: $COPYRIGHT"
