#!/usr/bin/env bash
# debianui-ai-browser.sh — AIブラウザ操作用の最小仮想デスクトップ環境ランチャー
#
# 構成 (この順で起動する):
#   Xvfb (:99, 1280x800) → openbox → fcitx5 → chromium → x11vnc
#   - chromium はプロファイル (~/.config/chromium-ai) を永続化し、
#     CDP (Chrome DevTools Protocol) を 127.0.0.1:9222 で公開する
#     (Playwright 等の AI エージェントが headed 状態で接続できるようになる)。
#   - x11vnc は 127.0.0.1:5999 のみで待受し、パスワード認証する。
#   - noVNC / websockify はここでは起動しない。ブラウザへの配信と
#     WebSocket 中継は debian-UI (3355) が同一オリジンで行う (/ai-novnc/)。
#     そのため新規の公開ポートは増えない (Tailscale 経由でそのまま開ける)。
#
# 使い方: debianui-ai-browser.sh {start|stop|status|restart}
# 通常は systemd ユーザーサービス debianui-ai-browser.service
# (~/.config/systemd/user/) から呼ばれる。手動実行も可能。
set -u

DISPLAY_NUM=99
DISPLAY_NAME=":${DISPLAY_NUM}"
RESOLUTION="1280x800x24"
VNC_PORT=5999
CDP_PORT=9222
PROFILE_DIR="$HOME/.config/chromium-ai"
CONFIG_DIR="$HOME/.config/debianui-ai-browser"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/debianui-ai-browser"
LOG_DIR="$STATE_DIR/logs"
if [ -n "${XDG_RUNTIME_DIR:-}" ]; then
    PID_DIR="$XDG_RUNTIME_DIR/debianui-ai-browser"
    ALT_PID_DIR="$STATE_DIR"
else
    PID_DIR="$STATE_DIR"
    ALT_PID_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/debianui-ai-browser"
fi

mkdir -p "$PID_DIR" "$LOG_DIR" "$PROFILE_DIR" "$CONFIG_DIR"
chmod 700 "$CONFIG_DIR" 2>/dev/null || true

pidfile() { printf '%s/%s.pid' "$PID_DIR" "$1"; }

# 起動元 (systemd ユーザーセッション / 手動実行) で XDG_RUNTIME_DIR の有無が
# 異なっても PID ファイルを見つけられるよう、両方の場所を探す。
find_pidfile() {
    local f
    for d in "$PID_DIR" "$ALT_PID_DIR"; do
        f="$d/$1.pid"
        [ -f "$f" ] && { printf '%s' "$f"; return 0; }
    done
    pidfile "$1"
}

expected_pattern() {
    case "$1" in
        xvfb)     printf 'Xvfb' ;;
        openbox)  printf 'openbox' ;;
        fcitx5)   printf 'fcitx5' ;;
        chromium) printf 'chromium|chrome' ;;
        x11vnc)   printf 'x11vnc' ;;
    esac
}

pid_alive() {
    local f pid pattern
    f="$(find_pidfile "$1")"
    [ -f "$f" ] || return 1
    pid="$(cat "$f" 2>/dev/null)" || return 1
    [ -n "$pid" ] || return 1
    kill -0 "$pid" 2>/dev/null || return 1
    # PID 再利用時に無関係なプロセスを誤認しないよう、コマンドラインも確認する
    pattern="$(expected_pattern "$1")"
    [ -n "$pattern" ] || return 0
    tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -Eq "$pattern"
}

record_pid() {
    printf '%s\n' "$2" > "$(pidfile "$1")"
}

wait_tcp() {
    local port="$1" tries="${2:-20}" i
    for i in $(seq 1 "$tries"); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
            exec 3>&- 3<&-
            return 0
        fi
        sleep 0.5
    done
    return 1
}

wait_cdp() {
    local tries="${1:-60}" i
    for i in $(seq 1 "$tries"); do
        if command -v curl >/dev/null 2>&1; then
            if curl -fs --max-time 2 "http://127.0.0.1:$CDP_PORT/json/version" >/dev/null 2>&1; then
                return 0
            fi
        elif wait_tcp "$CDP_PORT" 1; then
            return 0
        fi
        sleep 0.5
    done
    return 1
}

launch() {
    # launch <名前> <ログファイル> <コマンド...>
    local name="$1" log="$2"
    shift 2
    if pid_alive "$name"; then
        echo "$name: すでに起動しています (pid $(cat "$(find_pidfile "$name")"))"
        return 0
    fi
    rm -f "$(pidfile "$name")" "$ALT_PID_DIR/$name.pid"
    nohup "$@" >>"$log" 2>&1 </dev/null &
    record_pid "$name" "$!"
    echo "$name: 起動しました (pid $!)"
}

start_all() {
    local rc=0

    if ! command -v Xvfb >/dev/null 2>&1; then
        echo "エラー: Xvfb が見つかりません。先に debian-UI の「デスクトップ環境」カードからインストールしてください。" >&2
        return 1
    fi

    # 前回異常終了時の残骸ロックを片付ける (この環境の Xvfb が動いていない場合のみ)
    if ! pid_alive xvfb; then
        rm -f "/tmp/.X${DISPLAY_NUM}-lock" "/tmp/.X11-unix/X${DISPLAY_NUM}" 2>/dev/null || true
    fi

    # 1. Xvfb (仮想ディスプレイ :99)
    launch xvfb "$LOG_DIR/xvfb.log" \
        Xvfb "$DISPLAY_NAME" -screen 0 "$RESOLUTION" -nolisten tcp
    local i
    for i in $(seq 1 20); do
        [ -S "/tmp/.X11-unix/X${DISPLAY_NUM}" ] && pid_alive xvfb && break
        sleep 0.5
    done
    if ! pid_alive xvfb; then
        echo "エラー: Xvfb の起動に失敗しました。ログ: $LOG_DIR/xvfb.log" >&2
        tail -n 5 "$LOG_DIR/xvfb.log" >&2 2>/dev/null || true
        return 1
    fi

    # 2. openbox (軽量ウィンドウマネージャ。ポップアップ/最大化用)
    if command -v openbox >/dev/null 2>&1; then
        launch openbox "$LOG_DIR/openbox.log" \
            env "DISPLAY=$DISPLAY_NAME" openbox
        sleep 1
        pid_alive openbox || echo "警告: openbox の起動を確認できませんでした (ログ: $LOG_DIR/openbox.log)" >&2
    else
        echo "警告: openbox が見つかりません (ウィンドウ管理なしで続行します)" >&2
    fi

    # 3. fcitx5 (日本語入力。人間が noVNC から操作するとき用)
    if command -v fcitx5 >/dev/null 2>&1; then
        if pgrep -x fcitx5 >/dev/null 2>&1; then
            echo "fcitx5: すでに起動しています"
        else
            launch fcitx5 "$LOG_DIR/fcitx5.log" \
                env "DISPLAY=$DISPLAY_NAME" \
                    "GTK_IM_MODULE=fcitx" "QT_IM_MODULE=fcitx" "XMODIFIERS=@im=fcitx" \
                fcitx5
        fi
    else
        echo "警告: fcitx5 が見つかりません (日本語入力なしで続行します)" >&2
    fi

    # 4. Chromium (プロファイル永続化 + CDP 127.0.0.1:9222)
    local chrome_bin=""
    chrome_bin="$(command -v chromium || command -v google-chrome || true)"
    if [ -z "$chrome_bin" ]; then
        echo "エラー: chromium が見つかりません。先にインストールしてください。" >&2
        return 1
    fi
    launch chromium "$LOG_DIR/chromium.log" \
        env "DISPLAY=$DISPLAY_NAME" \
            "LANG=ja_JP.UTF-8" "LANGUAGE=ja" \
            "GTK_IM_MODULE=fcitx" "QT_IM_MODULE=fcitx" "XMODIFIERS=@im=fcitx" \
        "$chrome_bin" \
            --lang=ja \
            --no-first-run --no-default-browser-check --disable-dev-shm-usage \
            --user-data-dir="$PROFILE_DIR" \
            --remote-debugging-port="$CDP_PORT" --remote-debugging-address=127.0.0.1 \
            --window-position=0,0 --window-size=1280,800 \
            about:blank
    if wait_cdp 60; then
        echo "chromium CDP: 127.0.0.1:$CDP_PORT に応答があります"
    else
        echo "警告: chromium の CDP ($CDP_PORT) が応答しません (ログ: $LOG_DIR/chromium.log)" >&2
        rc=1
    fi

    # 5. x11vnc (127.0.0.1:5999 のみ / パスワード認証必須)
    if ! command -v x11vnc >/dev/null 2>&1; then
        echo "エラー: x11vnc が見つかりません。先にインストールしてください。" >&2
        return 1
    fi
    if [ ! -f "$CONFIG_DIR/vncpasswd" ]; then
        echo "エラー: VNC パスワードファイル ($CONFIG_DIR/vncpasswd) がありません。" >&2
        echo "  debian-UI の「デスクトップ環境」カードからインストールすると自動生成されます。" >&2
        return 1
    fi
    launch x11vnc "$LOG_DIR/x11vnc.log" \
        env "DISPLAY=$DISPLAY_NAME" \
        x11vnc -display "$DISPLAY_NAME" -forever -shared \
               -rfbport "$VNC_PORT" -localhost \
               -rfbauth "$CONFIG_DIR/vncpasswd"
    if wait_tcp "$VNC_PORT" 20; then
        echo "x11vnc: 127.0.0.1:$VNC_PORT で待受中"
    else
        echo "警告: x11vnc の待受 ($VNC_PORT) を確認できませんでした (ログ: $LOG_DIR/x11vnc.log)" >&2
        rc=1
    fi

    return $rc
}

stop_one() {
    local name="$1" f pid i
    f="$(find_pidfile "$name")"
    [ -f "$f" ] || return 0
    pid="$(cat "$f" 2>/dev/null)" || pid=""
    rm -f "$f" "$(pidfile "$name")" "$ALT_PID_DIR/$name.pid"
    [ -n "$pid" ] || return 0
    kill -0 "$pid" 2>/dev/null || return 0
    kill "$pid" 2>/dev/null || true
    for i in $(seq 1 10); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.5
    done
    if kill -0 "$pid" 2>/dev/null; then
        kill -9 "$pid" 2>/dev/null || true
    fi
    echo "$name: 停止しました (pid $pid)"
}

stop_all() {
    # 起動と逆順に止める。chromium は TERM で正常終了させて
    # ログインセッション (Cookie) をプロファイルへ書き戻させる。
    stop_one chromium
    stop_one x11vnc
    stop_one fcitx5
    stop_one openbox
    stop_one xvfb
    rm -f "/tmp/.X${DISPLAY_NUM}-lock" 2>/dev/null || true
}

status_all() {
    local rc=0 line
    show() {
        if pid_alive "$1"; then
            echo "$1: 稼働中 (pid $(cat "$(find_pidfile "$1")"))"
        else
            echo "$1: 停止中"
            rc=1
        fi
    }
    show xvfb
    show openbox
    if pgrep -x fcitx5 >/dev/null 2>&1; then
        echo "fcitx5: 稼働中"
    else
        echo "fcitx5: 停止中"
    fi
    show chromium
    show x11vnc
    if wait_tcp "$CDP_PORT" 1; then
        echo "CDP: http://127.0.0.1:$CDP_PORT/json/version に応答あり"
    else
        echo "CDP: 応答なし"
        rc=1
    fi
    if wait_tcp "$VNC_PORT" 1; then
        echo "VNC: 127.0.0.1:$VNC_PORT で待受中"
    else
        echo "VNC: 待受なし"
        rc=1
    fi
    echo "DISPLAY=$DISPLAY_NAME / プロファイル: $PROFILE_DIR"
    return $rc
}

case "${1:-status}" in
    start)   start_all ;;
    stop)    stop_all ;;
    status)  status_all ;;
    restart) stop_all; sleep 1; start_all ;;
    *)
        echo "使い方: $0 {start|stop|status|restart}" >&2
        exit 2
        ;;
esac
