#!/usr/bin/env python3
"""
portalvnc.py - XDG ポータル (ScreenCast + RemoteDesktop) から VNC (RFB) へ中継するブリッジ。

debian-UI の「noVNC同時表示」「VNCで接続」用に、このPCの実画面 (Wayland) を
VNC サーバーとして配信する。TigerVNC の w0vncserver は Debian/Ubuntu の
パッケージに同梱されていないため、その代替としてポータル経由で画面を取得し、
RFB プロトコル (VncAuth のみ) で配信する。

- 画面取得: xdg-desktop-portal の ScreenCast (+ RemoteDesktop) セッションを
  PipeWire 経由で取得し、GStreamer (pipewiresrc) でフレーム (RGBA) にする。
- 入力: RemoteDesktop ポータルの Notify* でマウス/キーボードを実セッションへ送る。
- 認証: ポータルの画面共有許可は persist_mode=2 + restore token で記憶されるため、
  初回に許可すれば次回以降 (PC 再起動後含む) はダイアログなしで接続できる。
  token は --restore-token-file に (0600 で) 保存する。
- VNC パスワード: --password-file の平文 (先頭 8 文字を DES 鍵にする VNC 仕様) で検証する。

ログにはパスワードも restore token も出さない。
"""

import argparse
import asyncio
import os
import secrets
import signal
import struct
import sys
import threading
import time

import gi

gi.require_version("Gst", "1.0")
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib, Gst  # noqa: E402

Gst.init(None)

PORTAL_BUS_NAME = "org.freedesktop.portal.Desktop"
PORTAL_OBJECT_PATH = "/org/freedesktop/portal/desktop"
RD_INTERFACE = "org.freedesktop.portal.RemoteDesktop"
SC_INTERFACE = "org.freedesktop.portal.ScreenCast"
REQUEST_INTERFACE = "org.freedesktop.portal.Request"


def log(message: str) -> None:
    print(f"portalvnc: {message}", flush=True)


# ---------------------------------------------------------------------------
# VNC 認証用 DES (純 Python、1 ブロック暗号化のみ)
# ---------------------------------------------------------------------------
_IP = [
    58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4,
    62, 54, 46, 38, 30, 22, 14, 6, 64, 56, 48, 40, 32, 24, 16, 8,
    57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3,
    61, 53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
]
_FP = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31,
    38, 6, 46, 14, 54, 22, 62, 30, 37, 5, 45, 13, 53, 21, 61, 29,
    36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
    34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
]
_E = [
    32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13,
    12, 13, 14, 15, 16, 17, 16, 17, 18, 19, 20, 21, 20, 21, 22, 23,
    24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
]
_P = [
    16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10,
    2, 8, 24, 14, 32, 27, 3, 9, 19, 13, 30, 6, 22, 11, 4, 25,
]
_PC1 = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18,
    10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60, 52, 44, 36,
    63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22,
    14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 28, 20, 12, 4,
]
_PC2 = [
    14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4,
    26, 8, 16, 7, 27, 20, 13, 2, 41, 52, 31, 37, 47, 55, 30, 40,
    51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
]
_SHIFTS = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1]
_SBOX = [
    [14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7,
     0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12, 11, 9, 5, 3, 8,
     4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0,
     15, 12, 8, 2, 4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13],
    [15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10,
     3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1, 10, 6, 9, 11, 5,
     0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15,
     13, 8, 10, 1, 3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9],
    [10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8,
     13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5, 14, 12, 11, 15, 1,
     13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7,
     1, 10, 13, 0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12],
    [7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15,
     13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2, 12, 1, 10, 14, 9,
     10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4,
     3, 15, 0, 6, 10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14],
    [2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9,
     14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15, 10, 3, 9, 8, 6,
     4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14,
     11, 8, 12, 7, 1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3],
    [12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11,
     10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13, 14, 0, 11, 3, 8,
     9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6,
     4, 3, 2, 12, 9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13],
    [4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1,
     13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5, 12, 2, 15, 8, 6,
     1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2,
     6, 11, 13, 8, 1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12],
    [13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7,
     1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6, 11, 0, 14, 9, 2,
     7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8,
     2, 1, 14, 7, 4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11],
]


def _permute(value: int, table: list[int], in_bits: int) -> int:
    out = 0
    for pos in table:
        out = (out << 1) | ((value >> (in_bits - pos)) & 1)
    return out


def des_encrypt_block(key: bytes, block: bytes) -> bytes:
    """DES 暗号化 (1 ブロック)。key/block は各 8 バイト。"""
    k = int.from_bytes(key, "big")
    cd = _permute(k, _PC1, 64)
    c, d = cd >> 28, cd & 0x0FFFFFFF
    subkeys = []
    for shift in _SHIFTS:
        c = ((c << shift) | (c >> (28 - shift))) & 0x0FFFFFFF
        d = ((d << shift) | (d >> (28 - shift))) & 0x0FFFFFFF
        subkeys.append(_permute((c << 28) | d, _PC2, 56))
    v = _permute(int.from_bytes(block, "big"), _IP, 64)
    left, right = v >> 32, v & 0xFFFFFFFF
    for sk in subkeys:
        e = _permute(right, _E, 32) ^ sk
        s_out = 0
        for i in range(8):
            chunk = (e >> (42 - 6 * i)) & 0x3F
            row = ((chunk & 0x20) >> 4) | (chunk & 1)
            col = (chunk >> 1) & 0xF
            s_out = (s_out << 4) | _SBOX[i][row * 16 + col]
        f = _permute(s_out, _P, 32)
        left, right = right, left ^ f
    out = _permute((right << 32) | left, _FP, 64)
    return out.to_bytes(8, "big")


def _reverse_bits(byte: int) -> int:
    byte = ((byte & 0x55) << 1) | ((byte & 0xAA) >> 1)
    byte = ((byte & 0x33) << 2) | ((byte & 0xCC) >> 2)
    byte = ((byte & 0x0F) << 4) | ((byte & 0xF0) >> 4)
    return byte


def vnc_auth_response(password: str, challenge: bytes) -> bytes:
    """VNC 認証の応答 (DES 暗号化したチャレンジ) を作る。検証用にも使う。"""
    key_bytes = password.encode("utf-8", errors="ignore")[:8].ljust(8, b"\0")
    key = bytes(_reverse_bits(b) for b in key_bytes)
    return des_encrypt_block(key, challenge[:8]) + des_encrypt_block(key, challenge[8:16])


# ---------------------------------------------------------------------------
# XDG ポータル クライアント (ScreenCast + RemoteDesktop)
# ---------------------------------------------------------------------------
class PortalError(RuntimeError):
    def __init__(self, message: str, cancelled: bool = False):
        super().__init__(message)
        # ユーザーがダイアログでキャンセルした場合は再起動ループにしない
        self.cancelled = cancelled


class PortalSession:
    def __init__(self, restore_token_path: str | None):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.rd = Gio.DBusProxy.new_sync(
            self.bus, Gio.DBusProxyFlags.NONE, None,
            PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, RD_INTERFACE, None)
        self.sc = Gio.DBusProxy.new_sync(
            self.bus, Gio.DBusProxyFlags.NONE, None,
            PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SC_INTERFACE, None)
        sender_id = self.bus.get_unique_name().lstrip(":").replace(".", "_")
        self._sender_id = sender_id
        self.restore_token_path = restore_token_path
        self.session_path: str | None = None
        self.stream_node_id: int | None = None

    def _request_path(self, token: str) -> str:
        return f"/org/freedesktop/portal/desktop/request/{self._sender_id}/{token}"

    @staticmethod
    def _variant_options(options: dict) -> dict:
        """a{sv} 用の {key: Variant} dict を作る (外側の Variant 構築はプレーン値で行う)。"""
        plain = {}
        for key, value in options.items():
            if isinstance(value, bool):
                plain[key] = GLib.Variant("b", value)
            elif isinstance(value, int):
                plain[key] = GLib.Variant("u", value)
            else:
                plain[key] = GLib.Variant("s", str(value))
        return plain

    @staticmethod
    def _make_params(pairs: list[tuple[str, object]]) -> GLib.Variant:
        """[(型, 値), ...] から呼び出し用 Variant を作る。"""
        signature = "(" + "".join(t for t, _v in pairs) + ")"
        return GLib.Variant(signature, tuple(v for _t, v in pairs))

    def _portal_call(self, proxy, method: str, leading_args: list,
                     options: dict, timeout_s: int = 3600) -> dict:
        """ポータルメソッドを呼び、Request::Response の結果 dict を待つ。

        leading_args はメソッド先頭の引数 (GLib.Variant) のリスト。
        handle_token はここで生成し options へ混ぜる。
        """
        token = "pv" + secrets.token_hex(8)
        request_path = self._request_path(token)
        result: dict = {}
        loop = GLib.MainLoop()

        def on_response(_conn, _sender, _path, _iface, _signal, parameters, _ud):
            code = parameters.get_child_value(0).get_uint32()
            results = parameters.get_child_value(1).unpack()
            result["code"] = code
            result["results"] = results if isinstance(results, dict) else {}
            loop.quit()

        def on_timeout():
            result.setdefault("code", -1)
            loop.quit()
            return False

        sub_id = self.bus.signal_subscribe(
            PORTAL_BUS_NAME, REQUEST_INTERFACE, "Response", request_path,
            None, Gio.DBusSignalFlags.NONE, on_response, None)
        timer = GLib.timeout_add_seconds(timeout_s, on_timeout)
        try:
            merged = dict(options)
            merged["handle_token"] = token
            pairs = list(leading_args) + [("a{sv}", self._variant_options(merged))]
            proxy.call_sync(method, self._make_params(pairs),
                            Gio.DBusCallFlags.NONE, 30_000, None)
        except GLib.Error as e:
            self.bus.signal_unsubscribe(sub_id)
            GLib.source_remove(timer)
            raise PortalError(f"{method} 呼び出しに失敗しました: {e.message}") from e
        loop.run()
        self.bus.signal_unsubscribe(sub_id)
        GLib.source_remove(timer)
        if result.get("code") != 0:
            raise PortalError(
                f"{method} が拒否されました (response={result.get('code')})。"
                "画面がロックされている場合はロックを解除してください。",
                cancelled=(result.get("code") == 1))
        return result.get("results", {})

    def _read_restore_token(self) -> str:
        if self.restore_token_path:
            try:
                with open(self.restore_token_path, encoding="utf-8") as f:
                    return f.read().strip()
            except OSError:
                pass
        return ""

    def _save_restore_token(self, token: str) -> None:
        if self.restore_token_path and token:
            path = self.restore_token_path
            os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            try:
                os.write(fd, (token + "\n").encode("utf-8"))
            finally:
                os.close(fd)
            os.chmod(path, 0o600)

    def start(self) -> tuple[int, int]:
        """ポータルセッションを開始し (fd, node_id) を返す。ダイアログ承認まで待つ。"""
        session_token = "pv" + secrets.token_hex(8)
        results = self._portal_call(
            self.rd, "CreateSession", [],
            {"session_handle_token": session_token})
        # CreateSession の応答 results には session_handle が含まれる。
        # 無い実装では session_handle_token からフロントエンドが作るパスを組む
        # (/org/freedesktop/portal/desktop/session/<sender_id>/<token>)。
        session = str(results.get("session_handle") or "")
        if not session:
            session = f"/org/freedesktop/portal/desktop/session/{self._sender_id}/{session_token}"
        self.session_path = session
        log(f"portal session created: {session}")
        session_arg = ("o", session)

        select_options: dict = {
            "types": 3,          # keyboard(1) | pointer(2)
            "persist_mode": 2,   # 明示的に取り消すまで許可を記憶する
        }
        token = self._read_restore_token()
        if token:
            select_options["restore_token"] = token
        results = self._portal_call(
            self.rd, "SelectDevices", [session_arg], select_options)
        # GNOME バックエンドは SelectDevices では 0 を返し、許可されたデバイスは
        # Start 応答で通知されるため、ここでは件数のみ記録する。
        log(f"portal devices selected: {int(results.get('devices', 0) or 0)}")

        self._portal_call(
            self.sc, "SelectSources", [session_arg],
            {"types": 1, "multiple": False, "cursor_mode": 2})

        results = self._portal_call(
            self.rd, "Start",
            [session_arg, ("s", "")], {})
        start_devices = int(results.get("devices", 0) or 0)
        log(f"portal start granted devices: {start_devices} "
            f"(keyboard={bool(start_devices & 1)}, pointer={bool(start_devices & 2)})")
        restore = results.get("restore_token") or ""
        if restore:
            self._save_restore_token(str(restore))
            log("restore token を保存しました (次回以降はダイアログなしで接続できます)")
        node_id = _parse_stream_node_id(results.get("streams"))
        if not node_id:
            raise PortalError("Start 応答から PipeWire ノードを取得できませんでした")
        self.stream_node_id = node_id

        fd = self._open_pipewire_remote(session)
        log(f"portal streaming node={node_id}")
        return fd, node_id

    def _open_pipewire_remote(self, session: str) -> int:
        params = self._make_params([("o", session), ("a{sv}", {})])
        try:
            _result, fd_list = self.sc.call_with_unix_fd_list_sync(
                "OpenPipeWireRemote", params, Gio.DBusCallFlags.NONE, 30_000, None, None)
        except GLib.Error as e:
            raise PortalError(f"OpenPipeWireRemote に失敗しました: {e.message}") from e
        if not fd_list or fd_list.get_length() < 1:
            raise PortalError("OpenPipeWireRemote から FD を取得できませんでした")
        return os.dup(fd_list.get(0))

    # --- 入力中継 ---
    def _notify(self, method: str, pairs: list[tuple[str, object]]) -> None:
        if not self.session_path:
            return
        try:
            self.rd.call_sync(
                method, self._make_params(pairs),
                Gio.DBusCallFlags.NO_AUTO_START, 2000, None)
        except GLib.Error:
            pass

    def notify_pointer_motion_absolute(self, x: float, y: float) -> None:
        self._notify("NotifyPointerMotionAbsolute", [
            ("o", self.session_path), ("a{sv}", {}),
            ("u", self.stream_node_id or 0),
            ("d", float(x)), ("d", float(y))])

    def notify_pointer_button(self, button: int, pressed: bool) -> None:
        self._notify("NotifyPointerButton", [
            ("o", self.session_path), ("a{sv}", {}),
            ("i", int(button)), ("u", 1 if pressed else 0)])

    def notify_pointer_axis_discrete(self, axis: int, steps: int) -> None:
        self._notify("NotifyPointerAxisDiscrete", [
            ("o", self.session_path), ("a{sv}", {}),
            ("u", int(axis)), ("i", int(steps))])

    def notify_keyboard_keysym(self, keysym: int, pressed: bool) -> None:
        self._notify("NotifyKeyboardKeysym", [
            ("o", self.session_path), ("a{sv}", {}),
            ("i", int(keysym)), ("u", 1 if pressed else 0)])


def _parse_stream_node_id(streams) -> int | None:
    """Start 応答の streams (生の Variant unpack 値) からノード ID を取り出す。"""
    if not streams:
        return None
    try:
        items = list(streams)
    except TypeError:
        return None
    if not items:
        return None
    first = items[0]
    # (node_id, props) 形式
    if isinstance(first, (tuple, list)):
        for element in first:
            if isinstance(element, int) and element > 0:
                return element
        return None
    if isinstance(first, int) and first > 0:
        return first
    return None


# ---------------------------------------------------------------------------
# フレーム取得 (GStreamer pipewiresrc → RGBA)
# ---------------------------------------------------------------------------
class FrameSource:
    def __init__(self, fd: int, node_id: int):
        self.pipeline = Gst.Pipeline.new("portalvnc")
        src = Gst.ElementFactory.make("pipewiresrc", "src")
        if src is None:
            raise PortalError("pipewiresrc 要素が見つかりません (gstreamer1.0-pipewire を導入してください)")
        src.set_property("fd", fd)
        src.set_property("path", str(node_id))
        convert = Gst.ElementFactory.make("videoconvert", "convert")
        scale = Gst.ElementFactory.make("videoscale", "scale")
        caps_filter = Gst.ElementFactory.make("capsfilter", "caps")
        caps_filter.set_property("caps", Gst.Caps.from_string("video/x-raw,format=RGBA"))
        sink = Gst.ElementFactory.make("appsink", "sink")
        if None in (convert, scale, sink):
            raise PortalError("videoconvert/videoscale/appsink 要素が見つかりません (gstreamer1.0-plugins-base を導入してください)")
        sink.set_property("emit-signals", False)
        sink.set_property("sync", False)
        sink.set_property("max-buffers", 3)
        sink.set_property("drop", True)
        for element in (src, convert, scale, caps_filter, sink):
            self.pipeline.add(element)
        if not src.link(convert) or not convert.link(scale) \
                or not scale.link(caps_filter) or not caps_filter.link(sink):
            raise PortalError("GStreamer パイプラインの接続に失敗しました")
        self._sink = sink
        self.width = 0
        self.height = 0
        self.frame: bytes | None = None
        self._seq = 0
        self._cond = threading.Condition()
        self._running = True
        self._thread = threading.Thread(target=self._pull_loop, daemon=True)

    def start(self) -> None:
        self.pipeline.set_state(Gst.State.PLAYING)
        self._thread.start()

    def stop(self) -> None:
        self._running = False
        try:
            self.pipeline.set_state(Gst.State.NULL)
        except Exception:
            pass

    def _pull_loop(self) -> None:
        while self._running:
            sample = self._sink.emit("pull-sample")
            if sample is None:
                if not self._running:
                    break
                time.sleep(0.05)
                continue
            buffer = sample.get_buffer()
            caps = sample.get_caps()
            frame_bytes, width, height = _buffer_to_rgba(buffer, caps)
            if frame_bytes is None:
                continue
            with self._cond:
                self.frame = frame_bytes
                self.width = width
                self.height = height
                self._seq += 1
                self._cond.notify_all()

    def wait_first_frame(self, timeout_s: float = 30.0) -> bool:
        deadline = time.monotonic() + timeout_s
        with self._cond:
            while self.frame is None and self._running:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._cond.wait(timeout=min(remaining, 0.5))
            return self.frame is not None

    def snapshot(self) -> tuple[bytes, int, int, int] | None:
        with self._cond:
            if self.frame is None:
                return None
            return self.frame, self.width, self.height, self._seq

    def wait_next(self, last_seq: int, timeout_s: float = 0.5) -> bool:
        """seq が更新されるまで待つ (更新されたら True)。"""
        deadline = time.monotonic() + timeout_s
        with self._cond:
            while self._seq == last_seq and self._running:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._cond.wait(timeout=min(remaining, 0.5))
            return self._seq != last_seq


def _buffer_to_rgba(buffer, caps) -> tuple[bytes | None, int, int]:
    try:
        structure = caps.get_structure(0)
        width = int(structure.get_value("width"))
        height = int(structure.get_value("height"))
    except Exception:
        return None, 0, 0
    size = buffer.get_size()
    # GstVideoInfo で stride を取る (padding がある場合に備える)
    stride = width * 4
    try:
        info = GstVideoInfo(caps)
        if info.stride and info.stride[0]:
            stride = int(info.stride[0])
    except Exception:
        pass
    ok, mem_map = buffer.map(Gst.MapFlags.READ)
    if not ok:
        return None, 0, 0
    try:
        raw = mem_map.data  # memoryview
        if stride == width * 4 and len(raw) >= stride * height:
            return bytes(raw[:width * 4 * height]), width, height
        # stride > width*4 の場合は行ごとに詰め直す
        row_bytes = width * 4
        out = bytearray(row_bytes * height)
        for y in range(height):
            start = y * stride
            out[y * row_bytes:(y + 1) * row_bytes] = raw[start:start + row_bytes]
        return bytes(out), width, height
    finally:
        buffer.unmap(mem_map)


def GstVideoInfo(caps):  # noqa: N802 (Gst.Video.Info の薄いラッパー)
    from gi.repository import GstVideo
    info = GstVideo.Info.new()
    if not info.from_caps(caps):
        raise ValueError("caps から VideoInfo を作れません")
    return info


# ---------------------------------------------------------------------------
# RFB (VNC) サーバー
# ---------------------------------------------------------------------------
_BTN_LEFT = 0x110
_BTN_MIDDLE = 0x112
_BTN_RIGHT = 0x111
_BTN_SIDE = 0x116
_BTN_EXTRA = 0x117


class VncServer:
    def __init__(self, frames: FrameSource, portal: PortalSession,
                 password: str, port: int, desktop_name: str):
        self.frames = frames
        self.portal = portal
        self.password = password
        self.port = port
        self.desktop_name = desktop_name
        self._client_writer: asyncio.StreamWriter | None = None

    async def serve(self) -> None:
        server = await asyncio.start_server(
            self._handle_client, "127.0.0.1", self.port, reuse_address=True)
        log(f"VNC 待受中: 127.0.0.1:{self.port}")
        try:
            await server.serve_forever()
        finally:
            server.close()

    async def _handle_client(self, reader: asyncio.StreamReader,
                             writer: asyncio.StreamWriter) -> None:
        if self._client_writer is not None:
            log("既存クライアントを切断して新しい接続を受けます")
            try:
                self._client_writer.close()
            except Exception:
                pass
        self._client_writer = writer
        peer = writer.get_extra_info("peername")
        log(f"VNC クライアント接続: {peer}")
        try:
            await self._session(reader, writer)
        except (asyncio.IncompleteReadError, ConnectionError, BrokenPipeError):
            log("VNC クライアント切断")
        except Exception as e:
            log(f"VNC セッションエラー: {e}")
        finally:
            if self._client_writer is writer:
                self._client_writer = None
            try:
                writer.close()
            except Exception:
                pass

    async def _read_exactly(self, reader: asyncio.StreamReader, n: int) -> bytes:
        return await reader.readexactly(n)

    async def _session(self, reader: asyncio.StreamReader,
                       writer: asyncio.StreamWriter) -> None:
        # プロトコルバージョン交換
        writer.write(b"RFB 003.008\n")
        await writer.drain()
        client_version = await self._read_exactly(reader, 12)
        if not client_version.startswith(b"RFB "):
            return
        # セキュリティタイプ: VncAuth (2) のみ提示
        writer.write(bytes([1, 2]))
        await writer.drain()
        chosen = (await self._read_exactly(reader, 1))[0]
        if chosen != 2:
            writer.write(struct.pack(">I", 1))
            await writer.drain()
            return
        challenge = secrets.token_bytes(16)
        writer.write(challenge)
        await writer.drain()
        response = await self._read_exactly(reader, 16)
        expected = await asyncio.to_thread(vnc_auth_response, self.password, challenge)
        if not secrets.compare_digest(response, expected):
            writer.write(struct.pack(">I", 1))
            await writer.drain()
            log("VNC 認証失敗")
            return
        writer.write(struct.pack(">I", 0))  # success
        await writer.drain()
        await self._read_exactly(reader, 1)  # ClientInit (shared flag)

        snap = self.frames.snapshot()
        if snap is None:
            return
        _frame, width, height, _seq = snap
        name = self.desktop_name.encode("utf-8", errors="replace")
        server_init = struct.pack(
            ">HH16sI",
            width, height,
            bytes([32, 24, 0, 1]) + struct.pack(">HHHBBB", 255, 255, 255, 16, 8, 0) + b"\0\0\0",
            len(name)) + name
        writer.write(server_init)
        await writer.drain()
        log(f"VNC セッション開始 ({width}x{height})")

        state = {
            "writer": writer,
            "requested": asyncio.Event(),
            "incremental": False,
            "last_seq": -1,
            "last_frame": None,
            "last_size": (0, 0),
            "button_mask": 0,
            "dead": False,
        }
        reader_task = asyncio.create_task(self._client_reader(reader, state))
        try:
            await self._update_loop(state)
        finally:
            state["dead"] = True
            state["requested"].set()
            reader_task.cancel()
            try:
                await reader_task
            except (asyncio.CancelledError, Exception):
                pass

    async def _client_reader(self, reader: asyncio.StreamReader, state: dict) -> None:
        writer: asyncio.StreamWriter = state["writer"]
        try:
            while not state["dead"]:
                msg_type = (await self._read_exactly(reader, 1))[0]
                if msg_type == 0:      # SetPixelFormat
                    await self._read_exactly(reader, 19)
                elif msg_type == 2:    # SetEncodings (pad 1 + count)
                    data = await self._read_exactly(reader, 3)
                    (count,) = struct.unpack(">H", data[1:3])
                    await self._read_exactly(reader, 4 * count)
                elif msg_type == 3:    # FramebufferUpdateRequest
                    data = await self._read_exactly(reader, 9)
                    state["incremental"] = bool(data[0])
                    state["requested"].set()
                elif msg_type == 4:    # KeyEvent (down, pad2, keysym)
                    data = await self._read_exactly(reader, 7)
                    down = bool(data[0])
                    (keysym,) = struct.unpack(">I", data[3:7])
                    if keysym:
                        await asyncio.to_thread(
                            self.portal.notify_keyboard_keysym, keysym, down)
                elif msg_type == 5:    # PointerEvent
                    data = await self._read_exactly(reader, 5)
                    mask = data[0]
                    x, y = struct.unpack(">HH", data[1:5])
                    await self._handle_pointer(mask, x, y, state)
                elif msg_type == 6:    # ClientCutText (pad 3 + length)
                    data = await self._read_exactly(reader, 7)
                    (length,) = struct.unpack(">I", data[3:7])
                    if length:
                        await self._read_exactly(reader, length)
                else:
                    log(f"未知のクライアントメッセージ種別: {msg_type}")
                    break
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            state["dead"] = True
            try:
                state["requested"].set()
            except Exception:
                pass
            try:
                writer.close()
            except Exception:
                pass

    async def _handle_pointer(self, mask: int, x: int, y: int, state: dict) -> None:
        prev = state["button_mask"]
        # ホイール (ビット 3-6) はモーメンタリ: 押された側だけ軸イベントにする
        wheel = mask & 0x78
        if wheel & 0x08:
            await asyncio.to_thread(self.portal.notify_pointer_axis_discrete, 0, -1)
        if wheel & 0x10:
            await asyncio.to_thread(self.portal.notify_pointer_axis_discrete, 0, 1)
        if wheel & 0x20:
            await asyncio.to_thread(self.portal.notify_pointer_axis_discrete, 1, -1)
        if wheel & 0x40:
            await asyncio.to_thread(self.portal.notify_pointer_axis_discrete, 1, 1)
        buttons = {0x01: _BTN_LEFT, 0x02: _BTN_MIDDLE, 0x04: _BTN_RIGHT,
                   0x80: _BTN_SIDE, 0x100: _BTN_EXTRA}
        for bit, btn in buttons.items():
            was = bool(prev & bit)
            now = bool(mask & bit)
            if was != now:
                await asyncio.to_thread(self.portal.notify_pointer_button, btn, now)
        state["button_mask"] = mask & ~0x78  # ホイールビットは保持しない
        await asyncio.to_thread(
            self.portal.notify_pointer_motion_absolute, float(x), float(y))

    async def _update_loop(self, state: dict) -> None:
        writer: asyncio.StreamWriter = state["writer"]
        while not state["dead"]:
            try:
                await asyncio.wait_for(state["requested"].wait(), timeout=1.0)
            except asyncio.TimeoutError:
                continue
            state["requested"].clear()
            snap = self.frames.snapshot()
            if snap is None:
                continue
            frame, width, height, seq = snap
            changed = (seq != state["last_seq"]
                       or (width, height) != state["last_size"])
            if state["incremental"] and not changed and state["last_frame"] is not None:
                writer.write(struct.pack(">BxH", 0, 0))
                await writer.drain()
                continue
            if state["incremental"] and changed and state["last_frame"] == frame \
                    and (width, height) == state["last_size"]:
                writer.write(struct.pack(">BxH", 0, 0))
                await writer.drain()
                state["last_seq"] = seq
                continue
            payload = struct.pack(
                ">BxH", 0, 1) + struct.pack(">HHHH i", 0, 0, width, height, 0) + frame
            writer.write(payload)
            await writer.drain()
            state["last_frame"] = frame
            state["last_size"] = (width, height)
            state["last_seq"] = seq


# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description="portal -> VNC bridge")
    parser.add_argument("--port", type=int, default=5910)
    parser.add_argument("--password-file", required=True)
    parser.add_argument("--restore-token-file", default=None)
    parser.add_argument("--desktop-name", default="debian-ui-desktop")
    args = parser.parse_args()

    try:
        with open(args.password_file, encoding="utf-8") as f:
            password = f.read().strip()
    except OSError as e:
        print(f"portalvnc: パスワードファイルを読めません: {e}", file=sys.stderr)
        return 2
    if not password:
        print("portalvnc: パスワードが空です", file=sys.stderr)
        return 2

    portal = PortalSession(args.restore_token_file)
    try:
        fd, node_id = portal.start()
    except PortalError as e:
        print(f"portalvnc: {e}", file=sys.stderr)
        return 0 if e.cancelled else 1

    frames = FrameSource(fd, node_id)
    frames.start()
    log("portal 接続を確立しました。フレーム受信を待っています...")
    if not frames.wait_first_frame(timeout_s=60):
        print("portalvnc: フレームを受信できませんでした", file=sys.stderr)
        frames.stop()
        return 1
    snap = frames.snapshot()
    log(f"フレーム受信開始 (seq={snap[3] if snap else '?'})")

    server = VncServer(frames, portal, password, args.port, args.desktop_name)

    def _shutdown(signum, _frame):
        log(f"signal {signum} を受けました。終了します")
        frames.stop()
        os._exit(0)

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    try:
        asyncio.run(server.serve())
    except KeyboardInterrupt:
        pass
    finally:
        frames.stop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
