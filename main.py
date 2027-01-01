#!/usr/bin/env python3
"""
debian-UI - Web-based Server Management Interface
A lightweight alternative to Webmin, designed to work with Tailscale serve.
"""

import asyncio
import fcntl
import glob
import ipaddress
import json
import logging
import mimetypes
import os
import platform
import pty
import pwd
import re
import secrets
import select
import shlex
import shutil
import signal
import ssl
import struct
import subprocess
import sys
import termios
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime
from pathlib import Path

import psutil
import websockets
from fastapi import FastAPI, WebSocket, WebSocketDisconnect, Request, HTTPException
from fastapi.responses import (
    FileResponse, HTMLResponse, RedirectResponse, Response, StreamingResponse,
)
from fastapi.staticfiles import StaticFiles
from fastapi.templating import Jinja2Templates

IS_ROOT = os.getuid() == 0

app = FastAPI(title="debian-UI", version="v.7.4.0")


class CrossSiteGuardMiddleware:
    """CSRF対策: ブラウザ経由のクロスサイト操作・接続を拒否する。

    Origin/Sec-Fetch-Site はブラウザが付けるため外部サイトからは偽装できない。
    ヘッダが無い非ブラウザ（curl等）は従来通り許可する。
    変更系HTTPリクエストとWebSocket接続（ターミナル等）が対象。
    """

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope["type"] in ("http", "websocket"):
            method = scope.get("method", "GET")
            if scope["type"] == "websocket" or method not in ("GET", "HEAD", "OPTIONS"):
                headers = {k.decode("latin-1").lower(): v.decode("latin-1")
                           for k, v in scope.get("headers", [])}
                origin = headers.get("origin", "")
                cross = headers.get("sec-fetch-site") == "cross-site"
                if origin:
                    from urllib.parse import urlparse as _urlparse
                    if _urlparse(origin).netloc != headers.get("host", ""):
                        cross = True
                if cross:
                    if scope["type"] == "websocket":
                        await send({"type": "websocket.close", "code": 4403})
                    else:
                        body = '{"error":"クロスサイトからの操作は許可されていません"}'.encode()
                        await send({"type": "http.response.start", "status": 403,
                                    "headers": [[b"content-type", b"application/json; charset=utf-8"],
                                                [b"content-length", str(len(body)).encode()]]})
                        await send({"type": "http.response.body", "body": body})
                    return
        await self.app(scope, receive, send)


app.add_middleware(CrossSiteGuardMiddleware)


def _proxy_headers(request) -> dict:
    """同梱アプリ中継用のヘッダを作る。

    Origin/Sec-Fetch-Site は中継先へ渡さない。debian-UI の
    CrossSiteGuardMiddleware が同一オリジンであることを確認済みであり、
    そのまま渡すと中継先 (127.0.0.1 の別ポート) が Host との不一致で
    クロスサイトと誤判定してしまうため。
    """
    headers = {
        k: v
        for k, v in request.headers.items()
        if k.lower() not in ("host", "content-length", "connection",
                             "accept-encoding", "origin", "sec-fetch-site")
    }
    headers["Accept-Encoding"] = "identity"
    return headers


@app.middleware("http")
async def no_cache_html(request: Request, call_next):
    """Prevent browsers from serving cached HTML (which pins stale app.js)."""
    response = await call_next(request)
    path = request.url.path
    if path == "/" or path.endswith(".html"):
        response.headers["Cache-Control"] = "no-cache"
    return response

# Static files and templates
BASE_DIR = Path(__file__).parent
app.mount("/static", StaticFiles(directory=BASE_DIR / "static"), name="static")
templates = Jinja2Templates(directory=BASE_DIR / "templates")


def _sudo(cmd: str) -> str:
    """Prefix command with sudo when not running as root."""
    if IS_ROOT:
        return cmd
    return f"sudo {cmd}"


async def _get_json(req: Request) -> dict:
    """Parse JSON body, returning 400 instead of 500 on malformed input."""
    try:
        data = await req.json()
    except (json.JSONDecodeError, UnicodeDecodeError, ValueError):
        raise HTTPException(status_code=400, detail="invalid JSON body")
    if not isinstance(data, dict):
        raise HTTPException(status_code=400, detail="JSON body must be an object")
    return data


# --- selfEx: 別ポートを公開せず debian-UI と同一オリジンで右ペインに埋め込む ---
# ルート定義より前に必要なので、ここで定数を宣言する (get_primary_user はまだ定義前)
try:
    _SELFEX_HOME = pwd.getpwuid(1000).pw_dir
except KeyError:
    _SELFEX_HOME = str(Path.home())
SELFEX_PORT = int(os.environ.get("SELFEX_PORT", "3362"))
SELFEX_DIR = Path(_SELFEX_HOME) / "workspace" / "selfex" / "selfex-main"
SELFEX_LEGACY_DIR = Path("/opt/selfex")
SELFEX_UPSTREAM = f"http://127.0.0.1:{SELFEX_PORT}"
SELFEX_PREFIX = "/selfex"


@app.get("/api/selfex/status")
async def selfex_status():
    """インストール状態と、同一オリジンでの表示 URL を返す。"""
    svc = await run_cmd("systemctl is-enabled selfex 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (SELFEX_DIR, SELFEX_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)
    active = False
    if installed:
        state = await run_cmd("systemctl is-active selfex 2>/dev/null", timeout=5)
        active = state["returncode"] == 0
    return {
        "installed": installed,
        "active": active,
        "url": f"{SELFEX_PREFIX}/" if installed else None,
    }


@app.get(SELFEX_PREFIX)
async def selfex_root_redirect():
    return RedirectResponse(url=f"{SELFEX_PREFIX}/")


@app.api_route(
    SELFEX_PREFIX + "/{asset_path:path}",
    methods=["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"],
)
async def selfex_proxy(request: Request, asset_path: str):
    """selfEx を debian-UI と同一オリジン・同一ポートで中継する。"""
    target = f"{SELFEX_UPSTREAM}/{asset_path}"
    if request.url.query:
        target += "?" + request.url.query
    body = await request.body()
    headers = _proxy_headers(request)
    upstream = urllib.request.Request(
        target, data=body if body else None, headers=headers, method=request.method
    )
    try:
        resp = await asyncio.to_thread(
            lambda: _SELFCODE_OPENER.open(upstream, timeout=30)
        )
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        resp_headers = dict(exc.headers.items())
        content_type = _response_header(resp_headers, "Content-Type")
        raw = _rewrite_selfex_body(content_type, raw)
        excluded = {
            "content-length", "transfer-encoding", "connection",
            "content-encoding", "etag", "content-type", "location",
        }
        out_headers = {
            k: v for k, v in resp_headers.items() if k.lower() not in excluded
        }
        out_headers["Cache-Control"] = "no-store"
        return Response(
            content=raw,
            status_code=exc.code,
            headers=out_headers,
            media_type=content_type or None,
        )
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"selfEx に接続できません: {exc}")

    resp_headers = dict(resp.headers.items())
    content_type = _response_header(resp_headers, "Content-Type")
    raw = resp.read()
    resp.close()
    raw = _rewrite_selfex_body(content_type, raw)
    excluded = {
        "content-length", "transfer-encoding", "connection",
        "content-encoding", "etag", "content-type", "location",
    }
    out_headers = {
        k: v for k, v in resp_headers.items() if k.lower() not in excluded
    }
    out_headers["Cache-Control"] = "no-store"
    return Response(
        content=raw,
        status_code=resp.status,
        headers=out_headers,
        media_type=content_type or None,
    )


@app.websocket(SELFEX_PREFIX + "/ws/{ws_path:path}")
async def selfex_websocket(websocket: WebSocket, ws_path: str):
    """selfEx のターミナル WebSocket を同一オリジンで双方向中継する。"""
    await websocket.accept()
    uri = f"ws://127.0.0.1:{SELFEX_PORT}/ws/{ws_path}"
    if websocket.url.query:
        uri += "?" + websocket.url.query
    cookie = websocket.headers.get("cookie")
    extra_headers = {"Cookie": cookie} if cookie else None
    try:
        async with websockets.connect(
            uri, max_size=None, open_timeout=10, additional_headers=extra_headers
        ) as upstream:
            async def browser_to_upstream():
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is not None:
                        await upstream.send(data)
                    elif message.get("text") is not None:
                        await upstream.send(message["text"])

            async def upstream_to_browser():
                async for message in upstream:
                    if isinstance(message, bytes):
                        await websocket.send_bytes(message)
                    else:
                        await websocket.send_text(message)

            tasks = [
                asyncio.create_task(browser_to_upstream()),
                asyncio.create_task(upstream_to_browser()),
            ]
            done, pending = await asyncio.wait(
                tasks, return_when=asyncio.FIRST_COMPLETED
            )
            for task in pending:
                task.cancel()
            for task in done:
                if not task.cancelled() and task.exception():
                    raise task.exception()
    except Exception as exc:
        logging.warning("selfEx WebSocket relay: %s", exc)
    finally:
        try:
            await websocket.close()
        except Exception:
            pass



# --- Helper: run shell command ---
async def run_cmd(cmd: str, timeout: int = 30, extra_env: dict | None = None,
                  stdin_data: str | None = None) -> dict:
    """Run a shell command and return stdout, stderr, returncode.

    stdin_data を指定すると標準入力に書き込む (対話コマンドの自動応答用)。
    """
    try:
        env = os.environ.copy()
        env["DEBIAN_FRONTEND"] = "noninteractive"
        if extra_env:
            env.update(extra_env)

        stdin_arg = asyncio.subprocess.PIPE if stdin_data is not None else None
        proc = await asyncio.create_subprocess_shell(
            cmd,
            stdin=stdin_arg,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env=env,
        )
        feed = stdin_data.encode("utf-8") if stdin_data is not None else None
        stdout, stderr = await asyncio.wait_for(proc.communicate(feed), timeout=timeout)
        return {
            "stdout": stdout.decode("utf-8", errors="replace"),
            "stderr": stderr.decode("utf-8", errors="replace"),
            "returncode": proc.returncode,
        }
    except asyncio.TimeoutError:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        return {"stdout": "", "stderr": "Command timed out", "returncode": -1}
    except Exception as e:
        return {"stdout": "", "stderr": str(e), "returncode": -1}


def get_primary_user() -> tuple[str, str, str]:
    """
    Find the primary human user on the system, their home directory and login shell.
    Returns (username, home_dir, shell).
    """
    # 1. Try UID 1000 (standard primary user on Debian/Ubuntu)
    try:
        pw = pwd.getpwuid(1000)
        if pw and pw.pw_name != "nobody" and pw.pw_shell not in ("/bin/false", "/usr/sbin/nologin"):
            return pw.pw_name, pw.pw_dir, pw.pw_shell or "/bin/bash"
    except KeyError:
        pass

    # 2. Search for any UID >= 1000 user in /home
    for pw in pwd.getpwall():
        if 1000 <= pw.pw_uid < 65534:
            if pw.pw_shell not in ("/bin/false", "/usr/sbin/nologin", "/bin/sync") and pw.pw_dir.startswith("/home/"):
                return pw.pw_name, pw.pw_dir, pw.pw_shell or "/bin/bash"

    # 3. Fallback to process owner
    try:
        pw = pwd.getpwuid(os.getuid())
        return pw.pw_name, pw.pw_dir, pw.pw_shell or "/bin/bash"
    except Exception:
        return "root", "/root", "/bin/bash"



def get_cpu_model() -> str | None:
    """/proc/cpuinfo から CPU の種類 (model name) を取得する。取得できない場合は None。"""
    try:
        with open("/proc/cpuinfo", encoding="utf-8", errors="replace") as f:
            for line in f:
                key, sep, value = line.partition(":")
                if sep and key.strip().lower() in ("model name", "hardware"):
                    model = value.strip()
                    if model:
                        return model
    except OSError:
        pass
    return None


async def get_memory_type() -> str | None:
    """dmidecode からメモリの種類と速度を取得する (例: DDR4 3200 MT/s)。"""
    r = await run_cmd(_sudo("dmidecode -t memory 2>/dev/null"), timeout=5)
    if r["returncode"] != 0:
        return None
    for block in re.split(r"Handle 0x[0-9A-Fa-f]+", r["stdout"] or ""):
        if "Memory Device" not in block:
            continue
        fields = {}
        for line in block.splitlines():
            key, sep, value = line.strip().partition(":")
            if sep:
                fields[key.strip()] = value.strip()
        size = fields.get("Size", "")
        if not size or size in ("No Module Installed", "Unknown"):
            continue
        mem_type = fields.get("Type", "")
        if not mem_type or mem_type == "Unknown":
            continue
        speed = fields.get("Configured Memory Speed") or fields.get("Speed") or ""
        if speed == "Unknown":
            speed = ""
        return f"{mem_type} {speed}".strip() if speed else mem_type
    return None


async def get_disk_type() -> str | None:
    """ルートディスクの種別 (NVMe SSD / SSD / HDD) とモデル名を取得する。"""
    src = await _disk_findmnt_source("/")
    if not src.startswith("/dev/"):
        return None
    r = await run_cmd(f"lsblk -n -o PKNAME {shlex.quote(src)} 2>/dev/null", timeout=5)
    parent = (r["stdout"] or "").strip().split("\n")[0].strip()
    disk_name = parent or os.path.basename(src)
    kind = "NVMe SSD" if disk_name.startswith("nvme") else "SSD"
    if disk_name:
        try:
            with open(f"/sys/block/{disk_name}/queue/rotational") as f:
                if f.read().strip() == "1":
                    kind = "HDD"
        except OSError:
            pass
        try:
            with open(f"/sys/block/{disk_name}/device/model") as f:
                model = f.read().strip()
        except OSError:
            model = ""
        if model:
            return f"{kind}: {model}"
    return kind


def get_cpu_temperature() -> float | None:
    """Get current CPU temperature in Celsius across different hardware platforms."""
    try:
        temp_data = psutil.sensors_temperatures()
        if temp_data:
            priority_keys = ["coretemp", "cpu_thermal", "k10temp", "zenpower", "soc_thermal", "cpu-thermal"]
            for key in priority_keys:
                if key in temp_data and temp_data[key]:
                    entries = temp_data[key]
                    for entry in entries:
                        if entry.label in ("Package id 0", "Tctl", "Tdie", "CPU", "SoC"):
                            return round(entry.current, 1)
                    return round(entries[0].current, 1)

            for name, entries in temp_data.items():
                if ("cpu" in name.lower() or "core" in name.lower() or "temp" in name.lower()) and entries:
                    return round(entries[0].current, 1)

            for name, entries in temp_data.items():
                if entries:
                    return round(entries[0].current, 1)
    except Exception:
        pass

    try:
        thermal_dir = Path("/sys/class/thermal")
        if thermal_dir.exists():
            for p in thermal_dir.glob("thermal_zone*"):
                type_file = p / "type"
                temp_file = p / "temp"
                if temp_file.exists():
                    ztype = type_file.read_text().strip().lower() if type_file.exists() else ""
                    if "cpu" in ztype or "x86_pkg_temp" in ztype or "pkg" in ztype:
                        val = float(temp_file.read_text().strip()) / 1000.0
                        return round(val, 1)

            tz0 = thermal_dir / "thermal_zone0" / "temp"
            if tz0.exists():
                return round(float(tz0.read_text().strip()) / 1000.0, 1)
    except Exception:
        pass

    return None


# ============================================================
# 1. Dashboard - System Information
# ============================================================
@app.get("/api/system/info")
async def system_info():
    """Get comprehensive system information."""
    cpu_percent = psutil.cpu_percent(interval=1)
    cpu_freq = psutil.cpu_freq()
    cpu_count = psutil.cpu_count()
    cpu_model = get_cpu_model()
    load_avg = os.getloadavg()
    cpu_temp = get_cpu_temperature()

    mem = psutil.virtual_memory()
    swap = psutil.swap_memory()
    disk = psutil.disk_usage("/")
    memory_type = await get_memory_type()
    disk_type = await get_disk_type()

    boot_time = datetime.fromtimestamp(psutil.boot_time())
    uptime = datetime.now() - boot_time

    # Network I/O
    net = psutil.net_io_counters()

    # Temperature (if available)
    temps = {}
    try:
        temp_data = psutil.sensors_temperatures()
        if temp_data:
            for name, entries in temp_data.items():
                if entries:
                    temps[name] = entries[0].current
    except (AttributeError, Exception):
        pass

    # Get hostname
    hostname_result = await run_cmd("hostname")
    hostname = hostname_result["stdout"].strip()

    # Get OS info
    os_info = await run_cmd("cat /etc/os-release 2>/dev/null | grep PRETTY_NAME | cut -d'\"' -f2")
    os_name = os_info["stdout"].strip() or "Unknown"

    # Get kernel
    kernel_result = await run_cmd("uname -r")
    kernel = kernel_result["stdout"].strip()

    return {
        "hostname": hostname,
        "os": os_name,
        "kernel": kernel,
        "uptime_seconds": int(uptime.total_seconds()),
        "boot_time": boot_time.isoformat(),
        "cpu": {
            "percent": cpu_percent,
            "model": cpu_model,
            "count_physical": cpu_count,
            "freq_current": round(cpu_freq.current, 0) if cpu_freq else None,
            "temp": cpu_temp,
            "load_avg": {
                "1min": round(load_avg[0], 2),
                "5min": round(load_avg[1], 2),
                "15min": round(load_avg[2], 2),
            },
        },
        "memory": {
            "total": mem.total,
            "type": memory_type,
            "available": mem.available,
            "used": mem.used,
            "percent": mem.percent,
            "swap_total": swap.total,
            "swap_used": swap.used,
            "swap_percent": swap.percent,
        },
        "disk": {
            "total": disk.total,
            "type": disk_type,
            "used": disk.used,
            "free": disk.free,
            "percent": disk.percent,
        },
        "network": {
            "bytes_sent": net.bytes_sent,
            "bytes_recv": net.bytes_recv,
            "packets_sent": net.packets_sent,
            "packets_recv": net.packets_recv,
        },
        "temperatures": temps,
    }


@app.get("/api/system/processes")
async def system_processes():
    """Get top processes by CPU usage."""
    procs = []
    for proc in psutil.process_iter(["pid", "name", "cpu_percent", "memory_percent", "username"]):
        try:
            info = proc.info
            procs.append({
                "pid": info["pid"],
                "name": info["name"],
                "cpu": info["cpu_percent"] or 0,
                "memory": round(info["memory_percent"] or 0, 1),
                "user": info["username"] or "-",
            })
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            continue
    # Sort by CPU desc
    procs.sort(key=lambda x: x["cpu"], reverse=True)
    return procs[:30]


def _parse_ufw_allow_rules(text: str) -> list[dict]:
    """ufw status verbose の ALLOW IN 行を LAN 判定用にパースする。"""
    rules = []
    for line in text.splitlines():
        if "ALLOW IN" not in line or line.lstrip().startswith("#"):
            continue
        to_field = line.split("ALLOW IN", 1)[0].strip()
        from_field = line.split("ALLOW IN", 1)[1].split("#", 1)[0].strip()
        # "Anywhere on lxdbr0" のようなインターフェース限定は LAN (enp*) 対象外
        if " on " in to_field:
            continue
        if to_field in ("Anywhere", "Anywhere (v6)"):
            ports, proto = [(0, 65535)], "any"
        else:
            m = re.match(r"^([\d:,-]+)(?:/([a-z]+))?(?:\s+\([^)]*\))?$", to_field)
            if not m:
                continue
            ports, proto = [], m.group(2) or "any"
            for chunk in m.group(1).split(","):
                if ":" in chunk:
                    lo, hi = chunk.split(":", 1)
                    if lo.isdigit() and hi.isdigit():
                        ports.append((int(lo), int(hi)))
                        continue
                elif chunk.isdigit():
                    ports.append((int(chunk), int(chunk)))
                    continue
                ports = []
                break
            if not ports:
                continue
        rules.append({"ports": ports, "proto": proto, "from": from_field})
    return rules


def _source_scope(from_field: str, lan_networks: list) -> str:
    """UFW の許可元が any / LAN / Tailnet / その他 のどれかを返す。"""
    if from_field in ("Anywhere", "Anywhere (v6)"):
        return "any"
    try:
        net = ipaddress.ip_network(from_field.split()[0], strict=False)
    except (ValueError, IndexError):
        return "other"
    for lan in lan_networks:
        if net.version == lan.version and net.overlaps(lan):
            return "lan"
    for tailnet in TAILNET_NETWORKS:
        if net.version == tailnet.version and net.overlaps(tailnet):
            return "tailnet"
    return "other"


async def _ts_input_accept_ports() -> set:
    """Tailscale の ts-input チェーンで Any から許可している UDP ポートを返す。"""
    r = await run_cmd(
        "nft list chain ip filter ts-input 2>/dev/null || iptables -S ts-input 2>/dev/null",
        timeout=10,
    )
    ports = set()
    for line in r["stdout"].splitlines():
        if "accept" not in line or "drop" in line or "return" in line:
            continue
        for m in re.finditer(r"dport (\d+)", line):
            ports.add(int(m.group(1)))
    return ports


TAILNET_NETWORKS = [
    ipaddress.ip_network("100.64.0.0/10"),
    ipaddress.ip_network("fd7a:115c:a1e0::/48"),
]


def _lan_access(row: dict, ufw_active: bool, rules: list[dict], lan_networks: list,
                ts_ports: set) -> str:
    """待受アドレスとファイアウォールを合わせて LAN 到達性を判定する。"""
    address, scope, port, proto = row["address"], row.get("scope", ""), row["port"], row["proto"]
    if address in ("127.0.0.1", "::1") or address.startswith("127."):
        return "local"
    if scope.startswith("tailscale") or address.startswith("100.64.") \
            or address.startswith("fd7a:115c:a1e0"):
        return "tailnet"
    if scope and not scope.startswith(("enp", "eth", "ens")):
        return "limited"
    if address not in ("0.0.0.0", "::", "*", ""):
        try:
            ip = ipaddress.ip_address(address)
            if not any(ip in net for net in lan_networks):
                return "limited"
        except ValueError:
            return "limited"
    if not ufw_active:
        return "lan"
    # mDNS / SSDP は UFW でマルチキャスト宛のみ許可されている
    if proto == "udp" and port in (5353, 1900):
        return "multicast"
    if proto == "udp" and port in ts_ports:
        return "wan"
    scopes = []
    for rule in rules:
        if rule["proto"] not in ("any", proto):
            continue
        if not any(lo <= port <= hi for lo, hi in rule["ports"]):
            continue
        scopes.append(_source_scope(rule["from"], lan_networks))
    if any(s in ("any", "lan") for s in scopes):
        return "lan"
    if "tailnet" in scopes:
        return "tailnet"
    return "blocked"


@app.get("/api/ports/listen")
async def ports_listen():
    """List listening services (ss -tulnp) and their LAN accessibility."""
    try:
        return await _collect_listening_ports()
    except Exception as e:
        logging.getLogger("uvicorn.error").exception("ports_listen failed")
        return {"ips": [], "ports": [], "error": str(e)}


async def _collect_listening_ports() -> dict:
    # -H (no header) is not supported by older iproute2; parsing skips headers anyway
    result = await run_cmd("ss -tulnp 2>/dev/null", timeout=15)
    error = None
    local_idx = 4
    using_netstat = False
    if result["returncode"] != 0 or not result["stdout"].strip():
        alt = await run_cmd("netstat -tulnp 2>/dev/null", timeout=15)
        if alt["returncode"] == 0 and alt["stdout"].strip():
            result = alt
            local_idx = 3
            using_netstat = True
        else:
            error = f"ss rc={result['returncode']}: {result['stderr'].strip()[:200]}"

    def classify(host: str) -> str:
        if host in ("0.0.0.0", "::", "*", ""):
            return "all"
        ip = host.strip("[]")
        if ip == "::1" or ip.startswith("127."):
            return "local"
        return "limited"

    rows = {}
    for line in result["stdout"].splitlines():
        parts = line.split()
        if len(parts) < 5:
            continue
        proto = parts[0]
        addr_field = parts[local_idx]
        scope = ""
        if addr_field.startswith("["):
            try:
                close = addr_field.index("]")
                host = addr_field[1:close]
                tail = addr_field[close + 1:]
                port = tail.rpartition(":")[2]
                if "%" in tail:
                    scope = tail.split("%", 1)[1].rpartition(":")[0]
            except ValueError:
                continue
        else:
            host_and_scope, _, port = addr_field.rpartition(":")
            if "%" in host_and_scope:
                host, scope = host_and_scope.split("%", 1)
            else:
                host = host_and_scope
        if not port.isdigit():
            continue

        # NOTE: ss pads lines with trailing spaces, so searching only the
        # last whitespace-separated token (line.rsplit(" ", 1)[-1]) yields ""
        # and drops every process. Always search the whole line.
        proc_names = []
        pids = []
        if using_netstat:
            # netstat -tulnp format: "... LISTEN 1234/sshd" ("-" when unknown)
            m = re.search(r"\s(\d+)/([^\s]+)\s*$", line.rstrip())
            if m:
                pid, name = m.group(1), m.group(2).split(":")[0]
                if name not in ("-", ""):
                    proc_names.append(name)
                    pids.append(pid)
        else:
            procs = re.findall(r'\(\("([^"]+)",pid=(\d+)', line)
            for name, pid in procs:
                if name not in proc_names:
                    proc_names.append(name)
                if pid not in pids:
                    pids.append(pid)

        key = (proto, host, scope, port)
        if key in rows:
            for name in proc_names:
                if name not in rows[key]["processes"]:
                    rows[key]["processes"].append(name)
            for pid in pids:
                if pid not in rows[key]["pids"]:
                    rows[key]["pids"].append(pid)
        else:
            rows[key] = {
                "proto": "tcp" if proto.startswith("tcp") else "udp",
                "address": host,
                "scope": scope,
                "port": int(port),
                "processes": proc_names,
                "pids": pids,
                "access": classify(host),
            }

    # Fallback/supplement via psutil: ss/netstat may hide processes
    # (non-root, truncated output, permission errors). Fill rows that
    # still have no process info from kernel socket table.
    try:
        need_fill = any(not r["processes"] for r in rows.values())
    except Exception:
        need_fill = False
    if need_fill:
        try:
            import socket as _socket

            _pid_name_cache: dict[int, str] = {}

            def _proc_name(pid) -> str:
                try:
                    pid_int = int(pid)
                except (TypeError, ValueError):
                    return ""
                if pid_int in _pid_name_cache:
                    return _pid_name_cache[pid_int]
                try:
                    name = psutil.Process(pid_int).name() or ""
                except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
                    name = ""
                except Exception:
                    name = ""
                _pid_name_cache[pid_int] = name
                return name

            # (proto, port) -> {"names": [...], "pids": [...]}
            listen_map: dict[tuple[str, int], dict] = {}
            try:
                conns = psutil.net_connections(kind="inet")
            except Exception:
                conns = []
            for c in conns:
                try:
                    if c.type == _socket.SOCK_DGRAM:
                        cproto = "udp"
                    elif c.type == _socket.SOCK_STREAM:
                        # TCP: only listening sockets are relevant
                        if c.status != "LISTEN":
                            continue
                        cproto = "tcp"
                    else:
                        continue
                    if not c.laddr:
                        continue
                    cport = int(c.laddr.port)
                    if not c.pid:
                        continue
                    key2 = (cproto, cport)
                    entry = listen_map.setdefault(key2, {"names": [], "pids": []})
                    pid_s = str(c.pid)
                    if pid_s not in entry["pids"]:
                        entry["pids"].append(pid_s)
                    nm = _proc_name(c.pid)
                    if nm and nm not in entry["names"]:
                        entry["names"].append(nm)
                except Exception:
                    continue
            for r in rows.values():
                if r["processes"]:
                    continue
                hit = listen_map.get((r["proto"], r["port"]))
                if hit:
                    r["processes"] = hit["names"]
                    r["pids"] = hit["pids"]
        except Exception:
            pass

    # Host IP addresses per interface (loopback excluded)
    ips = []
    try:
        for iface, addrs in psutil.net_if_addrs().items():
            if iface == "lo":
                continue
            for a in addrs:
                fam = getattr(a.family, "value", a.family)
                if fam in (2, 10) and not str(a.address).startswith("fe80"):
                    addr = str(a.address).split("%")[0]
                    entry = {"iface": iface, "address": addr}
                    if entry not in ips:
                        ips.append(entry)
    except Exception:
        pass

    # LAN (ループバック / Tailscale / コンテナ用ブリッジ以外) のサブネット
    lan_networks = []
    try:
        for iface, addrs in psutil.net_if_addrs().items():
            if iface == "lo" or iface.startswith(("tailscale", "lxdbr", "virbr", "veth", "docker", "br-")):
                continue
            for a in addrs:
                fam = getattr(a.family, "value", a.family)
                if fam in (2, 10) and a.netmask:
                    try:
                        net = ipaddress.ip_network(f"{a.address}/{a.netmask}", strict=False)
                        if net not in lan_networks:
                            lan_networks.append(net)
                    except ValueError:
                        pass
    except Exception:
        pass

    ufw_active, ufw_rules = False, []
    # 日本語ロケールでは "状態: アクティブ" と出るため LC_ALL=C で統一する
    ufw_r = await run_cmd(_sudo("ufw status verbose"), timeout=15,
                          extra_env={"LC_ALL": "C", "LANG": "C"})
    if ufw_r["returncode"] == 0:
        ufw_active = "Status: active" in ufw_r["stdout"] or "状態: アクティブ" in ufw_r["stdout"]
        ufw_rules = _parse_ufw_allow_rules(ufw_r["stdout"])
    ts_ports = await _ts_input_accept_ports()
    for row in rows.values():
        row["lan_access"] = _lan_access(row, ufw_active, ufw_rules, lan_networks, ts_ports)

    return {"ips": ips, "ports": sorted(rows.values(), key=lambda r: r["port"]), "error": error}


# ============================================================
# 2. Service Management
# ============================================================
@app.get("/api/services")
async def list_services():
    """List installed services with their status."""
    result = await run_cmd(
        "systemctl list-units --type=service --all --no-pager --plain --no-legend "
        "| awk '{print $1, $3, $4}'",
        timeout=15,
    )
    services = []
    for line in result["stdout"].strip().split("\n"):
        parts = line.split()
        if len(parts) >= 2:
            name = parts[0]
            active = parts[1] if len(parts) > 1 else "unknown"
            sub = parts[2] if len(parts) > 2 else "-"
            services.append({"name": name, "active": active, "sub": sub})
    return services


@app.get("/api/services/{service_name}/status")
async def service_status(service_name: str):
    """Get detailed status of a specific service."""
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(f"systemctl is-active {service_name}")
    is_active = result["stdout"].strip()
    result2 = await run_cmd(f"systemctl status {service_name}")
    return {
        "name": service_name,
        "is_active": is_active,
        "status_output": result2["stdout"],
    }


@app.post("/api/services/{service_name}/start")
async def service_start(service_name: str):
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(_sudo(f"systemctl start {service_name}"))
    return {"success": result["returncode"] == 0, **result}


@app.post("/api/services/{service_name}/stop")
async def service_stop(service_name: str):
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(_sudo(f"systemctl stop {service_name}"))
    return {"success": result["returncode"] == 0, **result}


@app.post("/api/services/{service_name}/restart")
async def service_restart(service_name: str):
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(_sudo(f"systemctl restart {service_name}"))
    return {"success": result["returncode"] == 0, **result}


@app.post("/api/services/{service_name}/enable")
async def service_enable(service_name: str):
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(_sudo(f"systemctl enable {service_name}"))
    return {"success": result["returncode"] == 0, **result}


@app.post("/api/services/{service_name}/disable")
async def service_disable(service_name: str):
    if not all(c.isalnum() or c in "-_." for c in service_name):
        raise HTTPException(status_code=400, detail="Invalid service name")
    result = await run_cmd(_sudo(f"systemctl disable {service_name}"))
    return {"success": result["returncode"] == 0, **result}


# ============================================================
# 3. Package Management
# ============================================================
@app.get("/api/packages/updates")
async def check_updates():
    """Check for available package updates."""
    # Update package lists
    await run_cmd(_sudo("apt-get update -qq"), timeout=60)
    result = await run_cmd("apt list --upgradable 2>/dev/null | tail -n +2")
    packages = []
    for line in result["stdout"].strip().split("\n"):
        line = line.strip()
        if line and "/" in line:
            name = line.split("/")[0]
            packages.append({"name": name, "info": line})
    return {"packages": packages, "count": len(packages)}


@app.post("/api/packages/upgrade")
async def upgrade_packages():
    """Upgrade all packages safely with dependency auto-repair."""
    # Step 1: Repair unconfigured packages
    r_dpkg = await run_cmd(_sudo("dpkg --configure -a"), timeout=120)
    # Step 2: Auto-fix broken dependencies
    r_fix = await run_cmd(
        _sudo("apt-get --fix-broken install -y "
        "-o Dpkg::Options::='--force-confdef' "
        "-o Dpkg::Options::='--force-confold'"),
        timeout=180,
    )
    # Step 3: Upgrade packages
    result = await run_cmd(
        _sudo("apt-get upgrade -y "
        "-o Dpkg::Options::='--force-confdef' "
        "-o Dpkg::Options::='--force-confold'"),
        timeout=600,
    )
    
    combined_stdout = f"{r_dpkg['stdout']}\n{r_fix['stdout']}\n{result['stdout']}".strip()
    errors = result["stderr"].strip()
    if r_fix["returncode"] != 0 and r_fix["stderr"].strip():
        errors = f"{r_fix['stderr'].strip()}\n{errors}".strip()
    if r_dpkg["returncode"] != 0 and r_dpkg["stderr"].strip():
        errors = f"{r_dpkg['stderr'].strip()}\n{errors}".strip()

    return {
        "success": result["returncode"] == 0,
        "output": combined_stdout,
        "errors": errors,
    }


@app.post("/api/packages/upgrade/{package_name}")
async def upgrade_single_package(package_name: str):
    """Upgrade a single package."""
    if not all(c.isalnum() or c in "-_." for c in package_name):
        raise HTTPException(status_code=400, detail="Invalid package name")
    # Repair dpkg and dependencies first
    await run_cmd(_sudo("dpkg --configure -a"), timeout=60)
    await run_cmd(
        _sudo("apt-get --fix-broken install -y "
        "-o Dpkg::Options::='--force-confdef' "
        "-o Dpkg::Options::='--force-confold'"),
        timeout=120,
    )
    result = await run_cmd(
        _sudo(f"apt-get install --only-upgrade -y {package_name} "
        "-o Dpkg::Options::='--force-confdef' "
        "-o Dpkg::Options::='--force-confold'"),
        timeout=300,
    )
    return {
        "success": result["returncode"] == 0,
        "output": result["stdout"],
        "errors": result["stderr"],
    }


@app.post("/api/packages/fix")
async def fix_packages():
    """Repair broken packages and unmet dependencies."""
    r1 = await run_cmd(_sudo("dpkg --configure -a"), timeout=120)
    r2 = await run_cmd(
        _sudo("apt-get --fix-broken install -y "
        "-o Dpkg::Options::='--force-confdef' "
        "-o Dpkg::Options::='--force-confold'"),
        timeout=300,
    )
    success = (r2["returncode"] == 0) and (r1["returncode"] == 0)
    return {
        "success": success,
        "output": (r1["stdout"] + "\n" + r2["stdout"]).strip(),
        "errors": (r1["stderr"] + "\n" + r2["stderr"]).strip(),
    }


@app.post("/api/packages/unlock")
async def unlock_package_locks():
    """Remove stale apt/dpkg lock files and reconfigure pending packages."""
    r1 = await run_cmd(
        _sudo("rm -f /var/lib/dpkg/lock-frontend /var/lib/dpkg/lock "
        "/var/cache/apt/archives/lock"),
        timeout=30,
    )
    r2 = await run_cmd(_sudo("dpkg --configure -a"), timeout=120)
    success = (r1["returncode"] == 0) and (r2["returncode"] == 0)
    return {
        "success": success,
        "output": (r1["stdout"] + "\n" + r2["stdout"]).strip(),
        "errors": (r1["stderr"] + "\n" + r2["stderr"]).strip(),
    }


@app.post("/api/packages/force-upgrade")
async def force_upgrade_packages():
    """Force-upgrade all packages including phased updates."""
    result = await run_cmd(
        _sudo("apt -o APT::Get::Always-Include-Phased-Updates=true upgrade -y"),
        timeout=600,
    )
    return {
        "success": result["returncode"] == 0,
        "output": result["stdout"],
        "errors": result["stderr"],
    }


@app.post("/api/packages/autoremove")
async def autoremove_packages():
    """Remove packages that are no longer needed."""
    result = await run_cmd(_sudo("apt autoremove -y"), timeout=300)
    return {
        "success": result["returncode"] == 0,
        "output": result["stdout"],
        "errors": result["stderr"],
    }



# ============================================================
# 4. Web Terminal (WebSocket + PTY)
# ============================================================
def _get_user_uid(username: str) -> int:
    """Get UID for a username from /etc/passwd."""
    try:
        pw = pwd.getpwnam(username)
        return pw.pw_uid
    except KeyError:
        return 1000


def _build_term_env(target_user: str, target_home: str, target_shell: str) -> dict:
    """Build environment for terminal process, including keyring/D-Bus vars like selfcode."""
    env = os.environ.copy()
    env["TERM"] = "xterm-256color"
    env["COLORTERM"] = "truecolor"
    env["SHELL"] = target_shell
    env["USER"] = target_user
    env["LOGNAME"] = target_user
    env["HOME"] = target_home
    env["COLUMNS"] = "120"
    env["LINES"] = "30"

    # Add keyring / D-Bus environment (same as selfcode)
    uid = _get_user_uid(target_user)
    run_user_dir = f"/run/user/{uid}"
    if os.path.isdir(run_user_dir):
        env["XDG_RUNTIME_DIR"] = run_user_dir
        bus_path = os.path.join(run_user_dir, "bus")
        if os.path.exists(bus_path):
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus_path}"
        keyring_dir = os.path.join(run_user_dir, "keyring")
        if os.path.isdir(keyring_dir):
            env["GNOME_KEYRING_CONTROL"] = keyring_dir

    # Add ~/.local/bin to PATH (for CLI tools like agy)
    local_bin = os.path.join(target_home, ".local", "bin")
    if os.path.isdir(local_bin):
        env["PATH"] = f"{local_bin}:{env.get('PATH', '/usr/local/bin:/usr/bin:/bin')}"

    return env


def _sanitize_cwd(cwd: str) -> str:
    """Validate a client-supplied terminal working directory (returns '' when invalid)."""
    cwd = (cwd or "").strip()
    if not cwd or not cwd.startswith("/"):
        return ""
    if ".." in cwd.split("/") or any(ch in cwd for ch in ("\n", "\r", "\x00")):
        return ""
    if not os.path.isdir(cwd):
        return ""
    return cwd


_TERM_SESSION_RE = re.compile(r"^[A-Za-z0-9_-]{8,64}$")
_TERM_BUFFER_LIMIT = 512 * 1024  # replay buffer kept per detached session
_TERM_DEFAULT_COLS = 120
_TERM_DEFAULT_ROWS = 30

# session_id -> _TerminalSession. Sessions live independently of WebSockets so
# the shell keeps running after the browser (or tab) disconnects.
_TERM_SESSIONS: dict[str, "_TerminalSession"] = {}


class _TerminalClient:
    """Output queue for one WebSocket viewer attached to a terminal session."""

    def __init__(self) -> None:
        self.queue: asyncio.Queue = asyncio.Queue(maxsize=512)

    def send(self, data: bytes | None) -> None:
        """Queue output (or None = session ended) without blocking the PTY reader."""
        if self.queue.full():
            # Slow client: drop the oldest chunk to keep the session responsive.
            try:
                self.queue.get_nowait()
            except asyncio.QueueEmpty:
                pass
        try:
            self.queue.put_nowait(data)
        except asyncio.QueueFull:
            pass


class _TerminalSession:
    """A PTY-backed shell that survives WebSocket disconnects."""

    def __init__(self, session_id: str, pid: int, master_fd: int,
                 cols: int = _TERM_DEFAULT_COLS, rows: int = _TERM_DEFAULT_ROWS) -> None:
        self.id = session_id
        self.pid = pid
        self.master_fd = master_fd
        self.cols = cols
        self.rows = rows
        self.buffer = bytearray()
        self.clients: set[_TerminalClient] = set()
        self.lock = asyncio.Lock()
        self.alive = True
        self.reader_task: asyncio.Task | None = None

    async def read_loop(self) -> None:
        """Continuously drain the PTY, buffering output for reconnects."""
        loop = asyncio.get_running_loop()
        readable: asyncio.Future | None = None

        def _on_readable() -> None:
            if readable is not None and not readable.done():
                readable.set_result(None)

        try:
            loop.add_reader(self.master_fd, _on_readable)
            while True:
                readable = loop.create_future()
                await readable
                readable = None
                try:
                    data = os.read(self.master_fd, 4096)
                except (OSError, BlockingIOError):
                    break
                if not data:
                    break
                async with self.lock:
                    if not self.alive:
                        break
                    self.buffer.extend(data)
                    if len(self.buffer) > _TERM_BUFFER_LIMIT:
                        del self.buffer[:-_TERM_BUFFER_LIMIT]
                    for client in list(self.clients):
                        client.send(data)
        finally:
            try:
                loop.remove_reader(self.master_fd)
            except (OSError, ValueError):
                pass
            await self.finish()

    async def finish(self) -> None:
        """Mark the session dead and release resources (idempotent)."""
        async with self.lock:
            if not self.alive:
                return
            self.alive = False
            clients = list(self.clients)
            self.clients.clear()

        if _TERM_SESSIONS.get(self.id) is self:
            _TERM_SESSIONS.pop(self.id, None)

        try:
            os.close(self.master_fd)
        except OSError:
            pass

        for client in clients:
            client.send(None)

        try:
            os.waitpid(self.pid, os.WNOHANG)
        except (OSError, ChildProcessError):
            pass

    def resize(self, cols: int, rows: int) -> None:
        self.cols = max(1, min(cols, 1000))
        self.rows = max(1, min(rows, 1000))
        if not self.alive:
            return
        try:
            winsize = struct.pack("HHHH", self.rows, self.cols, 0, 0)
            fcntl.ioctl(self.master_fd, termios.TIOCSWINSZ, winsize)
        except OSError:
            pass

    def _descendant_pids(self) -> list[int]:
        """Shell + all of its descendants (foreground jobs are separate groups)."""
        pids: list[int] = []
        try:
            proc = psutil.Process(self.pid)
            pids.extend(child.pid for child in proc.children(recursive=True))
        except (psutil.Error, OSError):
            pass
        pids.append(self.pid)
        return pids

    def terminate(self) -> None:
        """Kill the shell and all commands started in it, then let read_loop clean up."""
        _TERM_SESSIONS.pop(self.id, None)
        if not self.alive:
            return
        targets = self._descendant_pids()
        signalled = False
        for pid in targets:
            try:
                os.kill(pid, signal.SIGHUP)
                signalled = True
            except OSError:
                pass
        if not signalled:
            return
        asyncio.create_task(self._force_kill(targets))

    async def _force_kill(self, targets: list[int]) -> None:
        # Escalate if the shell or a job ignores SIGHUP.
        for sig, delay in ((signal.SIGTERM, 0.5), (signal.SIGKILL, 1.0)):
            await asyncio.sleep(delay)
            if not self.alive:
                return
            for pid in targets:
                try:
                    os.kill(pid, sig)
                except OSError:
                    pass


def _create_terminal_session(session_id: str, cwd: str) -> _TerminalSession:
    """Fork a new PTY shell and register it in the session table."""
    target_user, target_home, target_shell = get_primary_user()
    env = _build_term_env(target_user, target_home, target_shell)
    start_dir = _sanitize_cwd(cwd)

    pid, master_fd = pty.fork()
    if pid == 0:
        # Child process: stdin, stdout, and stderr are automatically connected to slave PTY
        try:
            cur_uid = os.getuid()
            cur_user = pwd.getpwuid(cur_uid).pw_name if pwd.getpwuid(cur_uid) else ""

            cd_prefix = f"cd {shlex.quote(start_dir)} && " if start_dir else ""
            inner_cmd = f"{cd_prefix}exec {target_shell} -l"

            if cur_uid == 0 and cur_user != target_user:
                # Running as root: use setpriv for clean user switch (like selfcode)
                # setpriv replaces the process image directly, so job control works correctly
                if start_dir:
                    child_argv = [
                        "/usr/bin/setpriv",
                        f"--reuid={target_user}",
                        f"--regid={target_user}",
                        "--init-groups",
                        "--",
                        "/bin/bash",
                        "-c",
                        inner_cmd,
                    ]
                else:
                    child_argv = [
                        "/usr/bin/setpriv",
                        f"--reuid={target_user}",
                        f"--regid={target_user}",
                        "--init-groups",
                        "--",
                        target_shell,
                        "-l",
                    ]
                os.execvpe("/usr/bin/setpriv", child_argv, env)
            elif cur_user != target_user:
                # Non-root: switch via sudo + su (su is allowed in sudoers)
                if start_dir:
                    child_argv = ["/usr/bin/sudo", "/usr/bin/su", "-", target_user, "-c", inner_cmd]
                else:
                    child_argv = ["/usr/bin/sudo", "/usr/bin/su", "-", target_user]
                os.execvpe("/usr/bin/sudo", child_argv, env)
            else:
                # Already target_user: cd to home directory and launch login shell
                try:
                    os.chdir(start_dir or target_home)
                except Exception:
                    pass
                os.execvpe(target_shell, [target_shell, "-l"], env)
        except Exception:
            try:
                os.chdir(start_dir or target_home)
            except Exception:
                pass
            os.execlp(target_shell, target_shell, "-l")
        sys.exit(1)

    session = _TerminalSession(session_id, pid, master_fd)
    session.resize(_TERM_DEFAULT_COLS, _TERM_DEFAULT_ROWS)
    _TERM_SESSIONS[session_id] = session
    session.reader_task = asyncio.create_task(session.read_loop())
    return session


@app.websocket("/ws/terminal")
async def websocket_terminal(websocket: WebSocket, session: str = "", cwd: str = ""):
    """WebSocket viewer for a persistent PTY terminal session.

    The shell itself is owned by the server, keyed by `session` (normally a
    random id stored in the browser's localStorage). Closing the browser only
    detaches the viewer; output is buffered and the shell keeps running.
    Reconnecting with the same id replays the recent buffer and resumes it.
    Optional `cwd` is used only when a new session is created.
    """
    await websocket.accept()

    sid = (session or "").strip()
    if not _TERM_SESSION_RE.match(sid):
        sid = uuid.uuid4().hex

    # Attach to the existing session, or create one if it is gone/dead.
    for _ in range(2):
        sess = _TERM_SESSIONS.get(sid)
        if sess is not None and not sess.alive:
            _TERM_SESSIONS.pop(sid, None)
            sess = None
        if sess is None:
            sess = _create_terminal_session(sid, cwd)
            resumed = False
        else:
            resumed = True
        async with sess.lock:
            if not sess.alive:
                continue
            client = _TerminalClient()
            sess.clients.add(client)
            replay = bytes(sess.buffer)
            if replay:
                client.send(replay)
            break
    else:
        await websocket.close(code=1011)
        return

    try:
        await websocket.send_text(json.dumps(
            {"type": "session", "id": sid, "resumed": resumed},
            ensure_ascii=False,
        ))
    except Exception:
        async with sess.lock:
            sess.clients.discard(client)
        return

    async def writer() -> None:
        while True:
            data = await client.queue.get()
            if data is None:
                await websocket.send_text(json.dumps({"type": "exit"}))
                return
            await websocket.send_text(json.dumps(
                {"type": "output", "data": data.decode("utf-8", errors="replace")},
                ensure_ascii=False,
            ))

    async def reader() -> None:
        while True:
            msg = await websocket.receive_text()
            try:
                data = json.loads(msg)
                msg_type = data.get("type")
                if msg_type == "input":
                    inp_data = data.get("data", "")
                    if sess.alive:
                        os.write(sess.master_fd, inp_data.encode("utf-8"))
                elif msg_type == "resize":
                    cols = int(data.get("cols", _TERM_DEFAULT_COLS))
                    rows = int(data.get("rows", _TERM_DEFAULT_ROWS))
                    sess.resize(cols, rows)
            except (json.JSONDecodeError, OSError, ValueError):
                pass

    task_writer = asyncio.create_task(writer())
    task_reader = asyncio.create_task(reader())

    try:
        done, _ = await asyncio.wait(
            [task_writer, task_reader],
            return_when=asyncio.FIRST_COMPLETED,
        )
        for task in done:
            if not task.cancelled():
                task.exception()  # mark retrieved to avoid noisy asyncio warnings
    finally:
        for task in (task_writer, task_reader):
            task.cancel()
        async with sess.lock:
            sess.clients.discard(client)
        try:
            await websocket.close()
        except Exception:
            pass
        # Detach only: never kill the shell here. It keeps running headless.


@app.post("/api/terminal/kill")
async def terminal_kill(req: Request):
    """Terminate a persistent terminal session by id."""
    data = await _get_json(req)
    sid = str(data.get("session") or "").strip()
    if not _TERM_SESSION_RE.match(sid):
        raise HTTPException(status_code=400, detail="invalid session id")

    sess = _TERM_SESSIONS.pop(sid, None)
    if sess is None:
        return {"success": True, "message": "セッションは既に終了しています"}
    sess.terminate()
    return {"success": True, "message": "セッションを終了しました"}


# ============================================================
# 5. Wi-Fi Management
# ============================================================
def parse_nmcli_wifi_list(output: str):
    """Parse nmcli terse output for Wi-Fi networks."""
    results = []
    for line in output.strip().split("\n"):
        if not line.strip():
            continue
        parts = re.split(r"(?<!\\):", line)
        parts = [p.replace(r"\:", ":").replace(r"\\", "\\") for p in parts]
        if len(parts) >= 6:
            in_use = parts[0].strip() == "*"
            ssid = parts[1].strip()
            bssid = parts[2].strip()
            signal_str = parts[3].strip()
            signal_val = int(signal_str) if signal_str.isdigit() else 0
            bars = parts[4].strip()
            security = parts[5].strip()
            chan = parts[6].strip() if len(parts) > 6 else ""
            freq = parts[7].strip() if len(parts) > 7 else ""

            if not ssid and not bssid:
                continue

            results.append({
                "in_use": in_use,
                "ssid": ssid or "(非公開ネットワーク)",
                "bssid": bssid,
                "signal": signal_val,
                "bars": bars,
                "security": security or "Open",
                "chan": chan,
                "freq": freq,
            })

    results.sort(key=lambda x: (not x["in_use"], -x["signal"]))
    return results


@app.get("/api/wifi/status")
async def wifi_status():
    """Get Wi-Fi status and current connection info."""
    which_nmcli = await run_cmd("which nmcli")
    nmcli_available = which_nmcli["returncode"] == 0

    if nmcli_available:
        radio = await run_cmd("nmcli radio wifi")
        wifi_enabled = radio["stdout"].strip().lower() == "enabled"

        dev_res = await run_cmd("nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device")
        wifi_devices = []
        active_conn = None

        for line in dev_res["stdout"].strip().split("\n"):
            if not line.strip():
                continue
            parts = line.split(":")
            if len(parts) >= 3 and parts[1].strip() == "wifi":
                dev_name = parts[0].strip()
                dev_state = parts[2].strip()
                conn_name = parts[3].strip() if len(parts) > 3 else ""
                is_connected = dev_state in ("connected", "接続済み")
                wifi_devices.append({
                    "device": dev_name,
                    "state": dev_state,
                    "connection": conn_name,
                    "connected": is_connected,
                })
                if is_connected and conn_name:
                    active_conn = {
                        "ssid": conn_name,
                        "device": dev_name,
                        "state": dev_state,
                    }

        if active_conn:
            ip_res = await run_cmd(f"ip -4 addr show {active_conn['device']} 2>/dev/null | grep -oP '(?<=inet\\s)\\d+(\\.\\d+){{3}}' || true")
            active_conn["ip"] = ip_res["stdout"].strip()

            wifi_info = await run_cmd("nmcli -t -f IN-USE,SSID,BSSID,SIGNAL,BARS,SECURITY device wifi list 2>/dev/null")
            parsed = parse_nmcli_wifi_list(wifi_info["stdout"])
            for net in parsed:
                if net["in_use"] or net["ssid"] == active_conn["ssid"]:
                    active_conn["signal"] = net["signal"]
                    active_conn["security"] = net["security"]
                    active_conn["bssid"] = net["bssid"]
                    break

        return {
            "available": len(wifi_devices) > 0,
            "nmcli": True,
            "enabled": wifi_enabled,
            "connected": active_conn is not None,
            "current": active_conn,
            "devices": wifi_devices,
        }

    # Fallback when nmcli is not present
    wlan_ifaces = []
    try:
        for p in Path("/sys/class/net").iterdir():
            if (p / "wireless").exists() or (p / "phy80211").exists() or p.name.startswith("wl"):
                wlan_ifaces.append(p.name)
    except Exception:
        pass

    return {
        "available": len(wlan_ifaces) > 0,
        "nmcli": False,
        "enabled": len(wlan_ifaces) > 0,
        "connected": False,
        "current": None,
        "devices": [{"device": iface, "state": "unknown", "connected": False} for iface in wlan_ifaces],
        "message": "NetworkManager (nmcli) がインストールされていません。" if not nmcli_available else "",
    }


@app.get("/api/wifi/scan")
async def wifi_scan():
    """Scan for available Wi-Fi networks."""
    which_nmcli = await run_cmd("which nmcli")
    if which_nmcli["returncode"] != 0:
        return {
            "success": False,
            "networks": [],
            "error": "nmcli (NetworkManager) が必要です。sudo apt install network-manager を実行してください。",
        }

    scan_res = await run_cmd(_sudo("nmcli -t -f IN-USE,SSID,BSSID,SIGNAL,BARS,SECURITY,CHAN,FREQ device wifi list --rescan yes"), timeout=25)
    if scan_res["returncode"] != 0:
        scan_res = await run_cmd("nmcli -t -f IN-USE,SSID,BSSID,SIGNAL,BARS,SECURITY,CHAN,FREQ device wifi list", timeout=15)

    networks = parse_nmcli_wifi_list(scan_res["stdout"])
    return {
        "success": True,
        "networks": networks,
        "count": len(networks),
    }


@app.post("/api/wifi/connect")
async def wifi_connect(req: Request):
    """Connect to a Wi-Fi network."""
    data = await _get_json(req)
    ssid = data.get("ssid", "").strip()
    password = data.get("password", "").strip()
    bssid = data.get("bssid", "").strip()

    if not ssid:
        raise HTTPException(status_code=400, detail="SSID is required")

    if password:
        if bssid:
            cmd = _sudo(f'nmcli device wifi connect {shlex.quote(ssid)} password {shlex.quote(password)} bssid {shlex.quote(bssid)}')
        else:
            cmd = _sudo(f'nmcli device wifi connect {shlex.quote(ssid)} password {shlex.quote(password)}')
    else:
        if bssid:
            cmd = _sudo(f'nmcli device wifi connect {shlex.quote(ssid)} bssid {shlex.quote(bssid)}')
        else:
            cmd = _sudo(f'nmcli device wifi connect {shlex.quote(ssid)}')

    res = await run_cmd(cmd, timeout=45)
    success = res["returncode"] == 0
    return {
        "success": success,
        "message": res["stdout"].strip() if success else (res["stderr"].strip() or res["stdout"].strip() or "接続に失敗しました"),
    }


@app.post("/api/wifi/disconnect")
async def wifi_disconnect(req: Request):
    """Disconnect currently connected Wi-Fi."""
    data = await _get_json(req)
    ssid = data.get("ssid", "").strip()
    device = data.get("device", "").strip()

    if ssid:
        res = await run_cmd(_sudo(f'nmcli connection down id {shlex.quote(ssid)}'), timeout=15)
        if res["returncode"] == 0:
            return {"success": True, "message": f"{ssid} から切断しました"}

    if device:
        if not re.fullmatch(r"[A-Za-z0-9._-]+", device):
            raise HTTPException(status_code=400, detail="invalid device")
        res = await run_cmd(_sudo(f'nmcli device disconnect {shlex.quote(device)}'), timeout=15)
        return {
            "success": res["returncode"] == 0,
            "message": res["stdout"].strip() or res["stderr"].strip(),
        }

    wifi_disconnect_cmd = (
        "nmcli -t -f DEVICE,TYPE device | grep ':wifi' | cut -d: -f1 | xargs -r -I{} nmcli device disconnect {}"
        if IS_ROOT
        else "sudo nmcli -t -f DEVICE,TYPE device | grep ':wifi' | cut -d: -f1 | xargs -r -I{} sudo nmcli device disconnect {}"
    )
    res = await run_cmd(wifi_disconnect_cmd, timeout=15)
    return {
        "success": res["returncode"] == 0,
        "message": "Wi-Fiを切断しました",
    }


@app.post("/api/wifi/forget")
async def wifi_forget(req: Request):
    """Forget / delete a saved Wi-Fi connection profile."""
    data = await _get_json(req)
    ssid = data.get("ssid", "").strip()
    if not ssid:
        raise HTTPException(status_code=400, detail="SSID is required")

    res = await run_cmd(_sudo(f'nmcli connection delete id {shlex.quote(ssid)}'), timeout=15)
    return {
        "success": res["returncode"] == 0,
        "message": res["stdout"].strip() or res["stderr"].strip(),
    }


@app.post("/api/wifi/toggle")
async def wifi_toggle(req: Request):
    """Turn Wi-Fi radio on/off."""
    data = await _get_json(req)
    enable = data.get("enable", True)
    cmd = _sudo("nmcli radio wifi on") if enable else _sudo("nmcli radio wifi off")
    res = await run_cmd(cmd, timeout=15)
    return {
        "success": res["returncode"] == 0,
        "message": res["stdout"].strip() or res["stderr"].strip(),
    }


# ============================================================
# 6. Disk Management (表示専用: パーティション操作は Disk Manager で行う)
# 表示内容は Disk Manager の「パーティション操作」と同じ構成。
# ============================================================
_DISK_WIPE_PATH_RE = re.compile(r"^/dev/(sd[a-z]+|hd[a-z]+|vd[a-z]+|nvme\d+n\d+|mmcblk\d+)$")
_DISK_PART_DEV_RE = re.compile(r"^/dev/(sd[a-z]+\d*|hd[a-z]+\d*|vd[a-z]+\d*|nvme\d+n\d+p?\d*|mmcblk\d+p?\d*)$")
_DISK_MIB = 1024 * 1024


def _disk_fmt_bytes(n):
    try:
        n = int(n)
    except Exception:
        return "-"
    if n >= 1024**3:
        return f"{n / (1024**3):.2f} GB"
    if n >= 1024**2:
        return f"{n / (1024**2):.2f} MB"
    if n >= 1024:
        return f"{n / 1024:.1f} KB"
    return f"{n} B"


def _disk_preferred_mountpoint(node: dict) -> str:
    """lsblk の MOUNTPOINTS (複数形) から表示用マウント先を選ぶ。ルート (/) を最優先。"""
    points = node.get("mountpoints")
    if isinstance(points, list):
        points = [str(p).strip() for p in points if str(p).strip()]
        if "/" in points:
            return "/"
        if points:
            return points[0]
    return str(node.get("mountpoint") or "").strip()


def _disk_is_system_mountpoint(mp: str) -> bool:
    if not mp or mp.startswith("["):
        return False
    mp = os.path.normpath(mp.strip())
    if mp == "/" or mp == "/boot" or mp == "/boot/efi" or mp.startswith("/boot/"):
        return True
    for deny in ("/boot", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64",
                 "/proc", "/sys", "/dev", "/run", "/var", "/home", "/root",
                 "/opt", "/srv", "/tmp"):
        if mp == deny or mp.startswith(deny + "/"):
            return True
    return False


async def _disk_findmnt_source(mountpoint: str) -> str:
    r = await run_cmd(f"findmnt -n -o SOURCE {shlex.quote(mountpoint)} 2>/dev/null", timeout=5)
    if r["returncode"] != 0:
        return ""
    src = (r["stdout"] or "").strip().split("\n")[0].strip()
    if "[" in src:
        src = src.split("[")[0]
    return src if src.startswith("/dev/") else ""


async def _disk_system_disk() -> str:
    src = await _disk_findmnt_source("/")
    if not src.startswith("/dev/"):
        return ""
    r = await run_cmd(f"lsblk -n -o PKNAME {shlex.quote(src)} 2>/dev/null", timeout=5)
    parent = (r["stdout"] or "").strip().split("\n")[0].strip()
    if parent:
        return f"/dev/{parent}"
    return src


async def _disk_system_partitions() -> set:
    crit = set()
    for mp in ("/", "/boot", "/boot/efi"):
        src = await _disk_findmnt_source(mp)
        if src:
            crit.add(src)
    return crit


async def _disk_parted_parse_free(disk: str):
    table = ""
    bounds: dict[int, tuple[int, int]] = {}
    frees: list[dict] = []
    r = await run_cmd(f"parted -s {shlex.quote(disk)} unit B print free 2>/dev/null", timeout=30)
    out = (r["stdout"] or "") + (r["stderr"] or "")
    if r["returncode"] != 0:
        low = out.lower()
        if ("unknown" in low or "認識できません" in out
                or "unrecognised" in low or "unrecognized" in low):
            return "unknown", bounds, frees
        return table, bounds, frees
    for line in out.split("\n"):
        s = line.strip()
        low = s.lower()
        if "パーティションテーブル" in s or "partition table" in low:
            if "gpt" in low:
                table = "gpt"
            elif "msdos" in low or "mbr" in low:
                table = "msdos"
            else:
                table = s.split(":")[-1].strip()
            continue
        m_free = re.match(r"^(\d+)B\s+(\d+)B\s+(\d+)B\s+.*(?:空き|free)", s, re.I)
        if m_free and not re.match(r"^\d+\s", s):
            try:
                frees.append({"start_bytes": int(m_free.group(1)),
                              "end_bytes": int(m_free.group(2)),
                              "size_bytes": int(m_free.group(3))})
            except Exception:
                pass
            continue
        m_part = re.match(r"^(\d+)\s+(\d+)B\s+(\d+)B\s+(\d+)B", s)
        if m_part:
            try:
                bounds[int(m_part.group(1))] = (int(m_part.group(2)), int(m_part.group(3)))
            except Exception:
                pass
    return table, bounds, frees


async def _disk_part_number(disk: str, part: str):
    disk_base = os.path.basename(disk)
    part_base = os.path.basename(part)
    try:
        with open(f"/sys/block/{disk_base}/{part_base}/partition", "r") as f:
            return int(f.read().strip())
    except Exception:
        pass
    try:
        suffix = part_base[len(disk_base):] if part_base.startswith(disk_base) else part_base
        suffix = suffix.lstrip("p")
        if suffix.isdigit():
            return int(suffix)
    except Exception:
        pass
    return None


@app.get("/api/disks/info")
async def disks_info():
    """ディスク＋パーティション＋空き領域の一覧 (Disk Manager のパーティション操作と同構成・表示専用)。"""
    lsblk_cols = ("NAME,SIZE,TYPE,FSTYPE,MOUNTPOINT,MOUNTPOINTS,LABEL,UUID,PARTLABEL,PARTTYPE,"
                  "PARTUUID,FSUSED,FSAVAIL,FSUSE%,MODEL,SERIAL,TRAN")
    lsblk_res = await run_cmd(f"lsblk -J -b -o {lsblk_cols} 2>/dev/null", timeout=10)
    try:
        blk_data = json.loads(lsblk_res["stdout"] or "{}")
    except (json.JSONDecodeError, KeyError):
        blk_data = {}
    if lsblk_res["returncode"] != 0 and not blk_data.get("blockdevices"):
        # 古い util-linux は MOUNTPOINTS 列に非対応のため、単数形で再試行する
        lsblk_res = await run_cmd(
            f"lsblk -J -b -o {lsblk_cols.replace('MOUNTPOINTS,', '')} 2>/dev/null", timeout=10)
        try:
            blk_data = json.loads(lsblk_res["stdout"] or "{}")
        except (json.JSONDecodeError, KeyError):
            return {"devices": []}

    sys_disk = await _disk_system_disk()
    sys_parts = await _disk_system_partitions()

    devices = []
    for dev in blk_data.get("blockdevices", []) or []:
        if dev.get("type") != "disk":
            continue
        name = dev.get("name", "")
        disk = f"/dev/{name}"
        if not _DISK_WIPE_PATH_RE.match(disk):
            continue
        try:
            size_bytes = int(dev.get("size", 0) or 0)
        except Exception:
            size_bytes = 0
        model = (dev.get("model") or "").strip()
        serial = (dev.get("serial") or "").strip()
        tran = (dev.get("tran") or "").strip()
        table, bounds, frees = await _disk_parted_parse_free(disk)
        partitions = []
        has_mount = bool(dev.get("mountpoint"))
        for child in dev.get("children") or []:
            if (child.get("type") or "") not in ("part", "raid", "lvm"):
                continue
            cname = child.get("name", "")
            cpath = f"/dev/{cname}"
            if not _DISK_PART_DEV_RE.match(cpath):
                continue
            try:
                csize = int(child.get("size", 0) or 0)
            except Exception:
                csize = 0
            cmount = _disk_preferred_mountpoint(child)
            if cmount:
                has_mount = True
            try:
                used = int(child.get("fsused", 0) or 0)
            except Exception:
                used = 0
            try:
                avail = int(child.get("fsavail", 0) or 0)
            except Exception:
                avail = 0
            use_pct = (child.get("fsuse%") or "").strip()
            num = await _disk_part_number(disk, cpath)
            start_b, end_b = bounds.get(num, (0, 0)) if num else (0, 0)
            partitions.append({
                "name": cname, "path": cpath, "number": num,
                "start_bytes": start_b, "end_bytes": end_b,
                "size_bytes": csize, "size": _disk_fmt_bytes(csize),
                "fstype": (child.get("fstype") or "").strip(),
                "label": (child.get("label") or "").strip(),
                "uuid": (child.get("uuid") or "").strip(),
                "partlabel": (child.get("partlabel") or "").strip(),
                "parttype": (child.get("parttype") or "").strip(),
                "mountpoint": cmount,
                "system_part": (cpath in sys_parts) or _disk_is_system_mountpoint(cmount),
                "used_bytes": used, "used": _disk_fmt_bytes(used) if used else "",
                "avail_bytes": avail, "avail": _disk_fmt_bytes(avail) if avail else "",
                "use_percent": use_pct,
            })
        free_list = []
        for f in frees:
            try:
                fsize = int(f.get("size_bytes", 0) or 0)
            except Exception:
                continue
            if fsize < _DISK_MIB:
                continue
            free_list.append({**f, "size": _disk_fmt_bytes(fsize)})
        needs_init = (table in ("", "unknown")) and not partitions and not free_list
        label = f"/dev/{name} - {_disk_fmt_bytes(size_bytes)}"
        if model:
            label += f" ({model})"
        if serial:
            label += f" [{serial}]"
        if tran:
            label += f" ({tran})"
        devices.append({"path": disk, "name": name,
                        "size": _disk_fmt_bytes(size_bytes), "size_bytes": size_bytes,
                        "model": model, "serial": serial, "tran": tran, "label": label,
                        "table": table or "不明",
                        "needs_init": needs_init,
                        "partitions": partitions, "free_spaces": free_list,
                        "has_mount": has_mount, "is_system": (disk == sys_disk)})
    return {"devices": devices}


# ============================================================
# 7. debian-UI Management & System Control
# ============================================================
# --- selfcode: 別ポートを公開せず debian-UI と同一オリジンで右ペインに埋め込む ---
SELFCODE_PORT = int(os.environ.get("SELFCODE_PORT", "3339"))
# インストール先は selfcode 専用の workspace (debian-UI の git ワークスペース外)
SELFCODE_DIR = Path(get_primary_user()[1]) / "workspace" / "selfcode" / "selfcode-main"
# 旧インストール先もインストール済みとして扱う (既存環境を壊さないため)
SELFCODE_LEGACY_DIR = Path("/opt/lxd-data/selfcode")
SELFCODE_UPSTREAM = f"http://127.0.0.1:{SELFCODE_PORT}"
SELFCODE_PREFIX = "/selfcode"
# インストールはターミナルから同梱スクリプトを実行する (進捗・エラーを確認できるようにするため)

# --- Disk Manager: 別ポートを公開せず debian-UI と同一オリジンで右ペインに埋め込む ---
DISKMANAGER_PORT = int(os.environ.get("DISKMANAGER_PORT", "3361"))
DISKMANAGER_DIR = (
    Path(get_primary_user()[1]) / "workspace" / "diskmanager" / "diskmanager-main"
)
DISKMANAGER_LEGACY_DIR = Path("/opt/diskmanager")
DISKMANAGER_UPSTREAM = f"http://127.0.0.1:{DISKMANAGER_PORT}"
DISKMANAGER_PREFIX = "/diskmanager"

# --- VM Manager: 別ポートを公開せず debian-UI と同一オリジンで右ペインに埋め込む ---
VMMANAGER_PORT = int(os.environ.get("VMMANAGER_PORT", "8090"))
VMMANAGER_WEBSOCKIFY_PORT = int(os.environ.get("VMMANAGER_WEBSOCKIFY_PORT", "6080"))
VMMANAGER_DIR = (
    Path(get_primary_user()[1]) / "workspace" / "vmmanager" / "vmmanager-main"
)
VMMANAGER_LEGACY_DIR = Path("/opt/vm-manage")
VMMANAGER_UPSTREAM = f"http://127.0.0.1:{VMMANAGER_PORT}"
VMMANAGER_PREFIX = "/vmmanager"

# --- Easy Incus: 別ポートを公開せず debian-UI と同一オリジンで右ペインに埋め込む ---
EASYINCUS_PORT = int(os.environ.get("EASYINCUS_PORT", "3329"))
EASYINCUS_DIR = Path(get_primary_user()[1]) / "workspace" / "easyincus" / "easyincus-main"
EASYINCUS_LEGACY_DIR = Path("/opt/easy-incus")
EASYINCUS_UPSTREAM = f"http://127.0.0.1:{EASYINCUS_PORT}"
EASYINCUS_PREFIX = "/easyincus"


class _SelfcodeNoRedirect(urllib.request.HTTPRedirectHandler):
    """アップストリームのリダイレクトはそのままクライアントへ渡す。"""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


_SELFCODE_OPENER = urllib.request.build_opener(_SelfcodeNoRedirect)


# selfcode の URL リテラルとして現れるトップレベル.path のみを書き換える。
# `"/"` や `dirPath + "/"`, `"/action"` (URL の末尾に連結する断片) は
# ファイルパス区切り・URL 断片なので書き換えてはいけない。
_SELFCODE_URL_RE = re.compile(
    r'(["\'`])/((?:api/|css/|js/|xterm|monaco|sw\.js|terminal\?)[^"\'`]*)'
)


def _response_header(headers: dict, name: str, default: str = "") -> str:
    """HTTP ヘッダ名の大文字小文字を区別せず取得する。"""
    for key, value in headers.items():
        if key.lower() == name.lower():
            return value
    return default


def _hide_app_update_button(text: str, css: str) -> str:
    """アプリ自身の更新ボタンを隠す (debian-UI 側のアップデートに統一するため)。

    要素そのものを削除すると JS の getElementById が壊れることがあるため CSS で隠す。
    """
    if "</head>" not in text or "data-debianui-hide-update" in text:
        return text
    style = f'<style data-debianui-hide-update>{css}</style>'
    return text.replace("</head>", style + "</head>", 1)


def _rewrite_selfcode_body(content_type: str, raw: bytes) -> bytes:
    """selfcode の URL を /selfcode/ 配下に書き換えて同一オリジンで動かす。

    JSON 応答のファイルパスなどを壊さないよう、HTML/JS/CSS のみを対象にする。
    """
    if not any(t in content_type for t in ("text/html", "javascript", "text/css")):
        return raw
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw
    original = text
    if "text/html" in content_type:
        text = _hide_app_update_button(text, "#btn-update { display:none !important; }")
    # Service Worker はスクリプトのある /selfcode/ 配下で登録する必要がある
    text = text.replace(
        '.register("/sw.js", { scope: "/" })',
        f'.register("{SELFCODE_PREFIX}/sw.js", '
        f'{{ scope: "{SELFCODE_PREFIX}/" }})',
    )
    text = _SELFCODE_URL_RE.sub(
        lambda m: f'{m.group(1)}{SELFCODE_PREFIX}/{m.group(2)}', text
    )
    return text.encode("utf-8") if text != original else raw


# Disk Manager は '/api/...' の他に '/app.js' などの絶対パスを使う。
# ファイルパスを表す文字列 ('/dev/', '/mnt/' など) は書き換えない。
_DISKMANAGER_URL_RE = re.compile(
    r'(["\'`])/((?:api/|app\.css|app\.js|pane\.css|pane\.js|favicon\.svg)[^"\'`]*)'
)


def _rewrite_diskmanager_body(content_type: str, raw: bytes) -> bytes:
    if not any(t in content_type for t in ("text/html", "javascript", "text/css")):
        return raw
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw
    original = text
    if "text/html" in content_type:
        text = _hide_app_update_button(
            text, '[data-page="update"] { display:none !important; }'
        )
    text = text.replace(
        "frame.src = '/' + page + '.html'",
        f"frame.src = '{DISKMANAGER_PREFIX}/' + page + '.html'",
    )
    text = text.replace(
        "location.replace('/#' + name)",
        f"location.replace('{DISKMANAGER_PREFIX}/#' + name)",
    )
    text = text.replace(
        "location.href='/'", f"location.href='{DISKMANAGER_PREFIX}/'"
    )
    text = _DISKMANAGER_URL_RE.sub(
        lambda m: f"{m.group(1)}{DISKMANAGER_PREFIX}/{m.group(2)}", text
    )
    return text.encode("utf-8") if text != original else raw


# selfEx は '/api/...' を fetch する。ファイルパス ('/mnt/...' など) は書き換えない。
_SELFEX_URL_RE = re.compile(r'(["\'`])/(api(?:/[^"\'`]*)?)')


def _rewrite_selfex_body(content_type: str, raw: bytes) -> bytes:
    if not any(t in content_type for t in ("text/html", "javascript", "text/css")):
        return raw
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw
    original = text
    if "text/html" in content_type:
        text = _hide_app_update_button(text, "#btn-update { display:none !important; }")
    # ターミナルの WebSocket URL は location.host を使って組み立てられる
    text = text.replace(
        "location.host}/ws/terminal?", f"location.host}}{SELFEX_PREFIX}/ws/terminal?"
    )
    text = text.replace('"/favicon.svg"', f'"{SELFEX_PREFIX}/favicon.svg"')
    text = _SELFEX_URL_RE.sub(
        lambda m: f"{m.group(1)}{SELFEX_PREFIX}/{m.group(2)}", text
    )
    return text.encode("utf-8") if text != original else raw


# VM Manager は Flask の url_for で /static/... を生成するほか、
# /api/, /vm/, /tools/, /novnc/ の絶対パスを使う。ファイルパスは書き換えない。
_VMMANAGER_URL_RE = re.compile(
    r'(["\'`])/(api/|static/|vm/|tools/|novnc/)[^"\'`]*'
)
# トップページ ("/") は _VMMANAGER_URL_RE では拾えず素通りするため、
# href 等の属性と location.href / fetch の "/" だけを対象に書き換える。
# 書き換えないと埋め込み iframe 内で debian-UI の "/" へ遷移して入れ子になる。
# split('/') や '/' + prefix (IP 表記) のような通常の文字列は対象外にする。
_VMMANAGER_ROOT_ATTR_RE = re.compile(r'\b(href|src|action)(\s*=\s*)(["\'])/\3')
_VMMANAGER_ROOT_JS_RE = re.compile(
    r'((?:window\.)?location(?:\.href)?\s*=\s*'
    r'|(?:window\.)?location\.(?:replace|assign)\s*\(\s*'
    r'|fetch\s*\(\s*)(["\'])/\2'
)
_VMMANAGER_WS_URL_RE = re.compile(
    r'(wss?://[^"\'`/]+)/(websockify)'
)


def _rewrite_vmmanager_location(location: str) -> str:
    """VM Manager からのリダイレクト先を debian-UI の /vmmanager/ 配下にする。

    絶対パス ("/", "/vm/...") とアップストリーム自身への絶対 URL だけを
    対象にし、外部 URL はそのまま返す。
    """
    if not location:
        return location
    parsed = urllib.parse.urlparse(location)
    upstream_netloc = urllib.parse.urlparse(VMMANAGER_UPSTREAM).netloc
    if parsed.scheme or parsed.netloc:
        if parsed.netloc != upstream_netloc:
            return location
    elif not parsed.path.startswith("/"):
        return location
    path = parsed.path or "/"
    if path == VMMANAGER_PREFIX or path.startswith(VMMANAGER_PREFIX + "/"):
        prefixed = path
    else:
        prefixed = f"{VMMANAGER_PREFIX}{path}"
    suffix = ""
    if parsed.query:
        suffix += "?" + parsed.query
    if parsed.fragment:
        suffix += "#" + parsed.fragment
    return prefixed + suffix


def _rewrite_vmmanager_body(content_type: str, raw: bytes, host: str | None = None) -> bytes:
    if not any(
        t in content_type
        for t in ("text/html", "javascript", "text/css", "application/json")
    ):
        return raw
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw
    original = text
    if "text/html" in content_type:
        text = _hide_app_update_button(
            text, "#btn-server-update { display:none !important; }"
        )
    # WebSocket URL は location.host を使って組み立てられるため個別に対応する
    text = text.replace(
        "location.host}/ws/ssh/", f"location.host}}{VMMANAGER_PREFIX}/ws/ssh/"
    )
    # JSON 応答の ws_url はアップストリームの request.host (127.0.0.1:8090) が入る。
    # ブラウザが接続すべきは debian-UI のオリジンなので、受け取った Host で差し替える。
    # ここでパスも付与しておかないと、下の共通置換で /vmmanager/ が二重に付く。
    if "application/json" in content_type and host:
        text = re.sub(
            r'("ws_url"\s*:\s*")wss?://[^"\/]+/websockify',
            lambda m: f'{m.group(1)}wss://{host}{VMMANAGER_PREFIX}/websockify',
            text,
        )
    text = _VMMANAGER_WS_URL_RE.sub(
        lambda m: f"{m.group(1)}{VMMANAGER_PREFIX}/{m.group(2)}", text
    )
    # JSON 以外は絶対パスを書き換える (ファイルパスは対象にしない)
    if "application/json" not in content_type:
        text = _VMMANAGER_URL_RE.sub(
            lambda m: f"{m.group(1)}{VMMANAGER_PREFIX}/{m.group(2)}{m.group(0).split('/', 2)[2]}",
            text,
        )
        # トップページ "/" へのリンク・遷移・fetch は対象を絞って書き換える
        text = _VMMANAGER_ROOT_ATTR_RE.sub(
            lambda m: f"{m.group(1)}{m.group(2)}{m.group(3)}{VMMANAGER_PREFIX}/{m.group(3)}",
            text,
        )
        text = _VMMANAGER_ROOT_JS_RE.sub(
            lambda m: f"{m.group(1)}{m.group(2)}{VMMANAGER_PREFIX}/{m.group(2)}",
            text,
        )
    return text.encode("utf-8") if text != original else raw


_EASYINCUS_URL_RE = re.compile(r'(["\'`])/(api/[^"\'`]*|favicon\.svg)')


def _rewrite_easyincus_body(content_type: str, raw: bytes) -> bytes:
    if not any(t in content_type for t in ("text/html", "javascript", "text/css")):
        return raw
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw
    original = text
    if "text/html" in content_type:
        text = _hide_app_update_button(
            text, "#serverUpdateBtn { display:none !important; }"
        )
    text = text.replace(
        "location.host}/ws/terminal?", f"location.host}}{EASYINCUS_PREFIX}/ws/terminal?"
    )
    text = _EASYINCUS_URL_RE.sub(
        lambda m: f"{m.group(1)}{EASYINCUS_PREFIX}/{m.group(2)}", text
    )
    return text.encode("utf-8") if text != original else raw


@app.get("/api/selfcode/status")
async def selfcode_status():
    """インストール状態と、同一オリジンでの表示 URL を返す。"""
    svc = await run_cmd("systemctl is-enabled selfcode 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (SELFCODE_DIR, SELFCODE_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)
    active = False
    if installed:
        state = await run_cmd("systemctl is-active selfcode 2>/dev/null", timeout=5)
        active = state["returncode"] == 0
    return {
        "installed": installed,
        "active": active,
        "url": f"{SELFCODE_PREFIX}/" if installed else None,
    }


@app.get(SELFCODE_PREFIX)
async def selfcode_root_redirect():
    return RedirectResponse(url=f"{SELFCODE_PREFIX}/")


@app.api_route(
    SELFCODE_PREFIX + "/{asset_path:path}",
    methods=["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"],
)
async def selfcode_proxy(request: Request, asset_path: str):
    """selfcode の HTTP を debian-UI と同一オリジン・同一ポートで中継する。"""
    target = f"{SELFCODE_UPSTREAM}/{asset_path}"
    if request.url.query:
        target += "?" + request.url.query
    body = await request.body()
    headers = _proxy_headers(request)
    upstream = urllib.request.Request(
        target, data=body if body else None, headers=headers, method=request.method
    )
    try:
        resp = await asyncio.to_thread(
            lambda: _SELFCODE_OPENER.open(upstream, timeout=30)
        )
        status, raw, resp_headers = resp.status, resp.read(), dict(resp.headers.items())
    except urllib.error.HTTPError as exc:
        status, raw, resp_headers = exc.code, exc.read(), dict(exc.headers.items())
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"selfcode に接続できません: {exc}")

    content_type = _response_header(resp_headers, "Content-Type")
    raw = _rewrite_selfcode_body(content_type, raw)
    excluded = {
        "content-length", "transfer-encoding", "connection",
        "content-encoding", "etag", "content-type", "location",
    }
    out_headers = {
        k: v for k, v in resp_headers.items() if k.lower() not in excluded
    }
    location = _response_header(resp_headers, "Location")
    if location:
        out_headers["Location"] = (
            SELFCODE_PREFIX + location if location.startswith("/") else location
        )
    out_headers["Cache-Control"] = "no-store"
    return Response(
        content=raw,
        status_code=status,
        headers=out_headers,
        media_type=content_type or None,
    )


@app.websocket(SELFCODE_PREFIX + "/{ws_path:path}")
async def selfcode_websocket(websocket: WebSocket, ws_path: str):
    """selfcode の WebSocket (terminal など) を同一オリジンで双方向中継する。"""
    await websocket.accept()
    uri = f"ws://127.0.0.1:{SELFCODE_PORT}/{ws_path}"
    if websocket.url.query:
        uri += "?" + websocket.url.query
    cookie = websocket.headers.get("cookie")
    extra_headers = {"Cookie": cookie} if cookie else None
    try:
        async with websockets.connect(
            uri, max_size=None, open_timeout=10, additional_headers=extra_headers
        ) as upstream:
            async def browser_to_upstream():
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is not None:
                        await upstream.send(data)
                    elif message.get("text") is not None:
                        await upstream.send(message["text"])

            async def upstream_to_browser():
                async for message in upstream:
                    if isinstance(message, bytes):
                        await websocket.send_bytes(message)
                    else:
                        await websocket.send_text(message)

            tasks = [
                asyncio.create_task(browser_to_upstream()),
                asyncio.create_task(upstream_to_browser()),
            ]
            done, pending = await asyncio.wait(
                tasks, return_when=asyncio.FIRST_COMPLETED
            )
            for task in pending:
                task.cancel()
            for task in done:
                if not task.cancelled() and task.exception():
                    raise task.exception()
    except Exception as exc:
        logging.warning("selfcode WebSocket relay: %s", exc)
    finally:
        try:
            await websocket.close()
        except Exception:
            pass



@app.get("/api/easyincus/status")
async def easyincus_status():
    """インストール状態と、同一オリジンでの表示 URL を返す。"""
    svc = await run_cmd("systemctl is-enabled easy-incus 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (EASYINCUS_DIR, EASYINCUS_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)
    active = False
    if installed:
        state = await run_cmd("systemctl is-active easy-incus 2>/dev/null", timeout=5)
        active = state["returncode"] == 0
    return {
        "installed": installed,
        "active": active,
        "url": f"{EASYINCUS_PREFIX}/" if installed else None,
    }


@app.get(EASYINCUS_PREFIX)
async def easyincus_root_redirect():
    return RedirectResponse(url=f"{EASYINCUS_PREFIX}/")


@app.api_route(
    EASYINCUS_PREFIX + "/{asset_path:path}",
    methods=["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"],
)
async def easyincus_proxy(request: Request, asset_path: str):
    """Easy Incus を debian-UI と同一オリジン・同一ポートで中継する。

    /api/.../stream は SSE なのでストリーミングのまま転送する。
    """
    target = f"{EASYINCUS_UPSTREAM}/{asset_path}"
    if request.url.query:
        target += "?" + request.url.query
    body = await request.body()
    headers = _proxy_headers(request)
    upstream = urllib.request.Request(
        target, data=body if body else None, headers=headers, method=request.method
    )
    excluded = {
        "content-length", "transfer-encoding", "connection",
        "content-encoding", "etag", "content-type", "location",
    }
    # インスタンス作成の SSE は apt 更新や Tailscale 設定で数分かかるため、
    # 既定の 30 秒で切れないよう長めのタイムアウトを使う。
    # イメージ一覧の更新は lxc image list が初回に30秒を超えることがある
    if asset_path.startswith("api/") and asset_path.endswith("/stream"):
        upstream_timeout = 1800
    elif asset_path == "api/images/refresh":
        upstream_timeout = 180
    else:
        upstream_timeout = 30
    try:
        resp = await asyncio.to_thread(
            lambda: _SELFCODE_OPENER.open(upstream, timeout=upstream_timeout)
        )
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        resp_headers = dict(exc.headers.items())
        content_type = _response_header(resp_headers, "Content-Type")
        raw = _rewrite_easyincus_body(content_type, raw)
        out_headers = {
            k: v for k, v in resp_headers.items() if k.lower() not in excluded
        }
        out_headers["Cache-Control"] = "no-store"
        return Response(
            content=raw, status_code=exc.code, headers=out_headers,
            media_type=content_type or None,
        )
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"Easy Incus に接続できません: {exc}")

    resp_headers = dict(resp.headers.items())
    content_type = _response_header(resp_headers, "Content-Type")
    out_headers = {
        k: v for k, v in resp_headers.items() if k.lower() not in excluded
    }
    out_headers["Cache-Control"] = "no-cache"

    if content_type.startswith("text/event-stream"):

        def _stream():
            try:
                while True:
                    chunk = resp.read(4096)
                    if not chunk:
                        break
                    yield chunk
            finally:
                resp.close()

        return StreamingResponse(
            _stream(), status_code=resp.status, headers=out_headers,
            media_type=content_type or "text/event-stream",
        )

    raw = resp.read()
    resp.close()
    raw = _rewrite_easyincus_body(content_type, raw)
    return Response(
        content=raw, status_code=resp.status, headers=out_headers,
        media_type=content_type or None,
    )


@app.websocket(EASYINCUS_PREFIX + "/ws/{ws_path:path}")
async def easyincus_websocket(websocket: WebSocket, ws_path: str):
    """Easy Incus のターミナル WebSocket を同一オリジンで双方向中継する。"""
    await websocket.accept()
    uri = f"ws://127.0.0.1:{EASYINCUS_PORT}/ws/{ws_path}"
    if websocket.url.query:
        uri += "?" + websocket.url.query
    cookie = websocket.headers.get("cookie")
    extra_headers = {"Cookie": cookie} if cookie else None
    try:
        async with websockets.connect(
            uri, max_size=None, open_timeout=10, additional_headers=extra_headers
        ) as upstream:
            async def browser_to_upstream():
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is not None:
                        await upstream.send(data)
                    elif message.get("text") is not None:
                        await upstream.send(message["text"])

            async def upstream_to_browser():
                async for message in upstream:
                    if isinstance(message, bytes):
                        await websocket.send_bytes(message)
                    else:
                        await websocket.send_text(message)

            tasks = [
                asyncio.create_task(browser_to_upstream()),
                asyncio.create_task(upstream_to_browser()),
            ]
            done, pending = await asyncio.wait(
                tasks, return_when=asyncio.FIRST_COMPLETED
            )
            for task in pending:
                task.cancel()
            for task in done:
                if not task.cancelled() and task.exception():
                    raise task.exception()
    except Exception as exc:
        logging.warning("Easy Incus WebSocket relay: %s", exc)
    finally:
        try:
            await websocket.close()
        except Exception:
            pass


@app.get("/api/vmmanager/status")
async def vmmanager_status():
    """インストール状態と、同一オリジンでの表示 URL を返す。"""
    svc = await run_cmd("systemctl is-enabled vm-manage 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (VMMANAGER_DIR, VMMANAGER_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)
    active = False
    if installed:
        state = await run_cmd("systemctl is-active vm-manage 2>/dev/null", timeout=5)
        active = state["returncode"] == 0
    return {
        "installed": installed,
        "active": active,
        "url": f"{VMMANAGER_PREFIX}/" if installed else None,
    }


@app.get(VMMANAGER_PREFIX)
async def vmmanager_root_redirect():
    return RedirectResponse(url=f"{VMMANAGER_PREFIX}/")


@app.api_route(
    VMMANAGER_PREFIX + "/{asset_path:path}",
    methods=["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"],
)
async def vmmanager_proxy(request: Request, asset_path: str):
    """VM Manager を debian-UI と同一オリジン・同一ポートで中継する。"""
    target = f"{VMMANAGER_UPSTREAM}/{asset_path}"
    if request.url.query:
        target += "?" + request.url.query
    body = await request.body()
    headers = _proxy_headers(request)
    upstream = urllib.request.Request(
        target, data=body if body else None, headers=headers, method=request.method
    )
    excluded = {
        "content-length", "transfer-encoding", "connection",
        "content-encoding", "etag", "content-type", "location",
    }
    try:
        resp = await asyncio.to_thread(
            lambda: _SELFCODE_OPENER.open(upstream, timeout=30)
        )
        status, raw, resp_headers = (
            resp.status, resp.read(), dict(resp.headers.items())
        )
        resp.close()
    except urllib.error.HTTPError as exc:
        status, raw, resp_headers = (
            exc.code, exc.read(), dict(exc.headers.items())
        )
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"VM Manager に接続できません: {exc}")

    content_type = _response_header(resp_headers, "Content-Type")
    raw = _rewrite_vmmanager_body(content_type, raw, request.headers.get("host"))
    out_headers = {
        k: v for k, v in resp_headers.items() if k.lower() not in excluded
    }
    # Flask の redirect (url_for) は "/" や "/vm/..." を返すため、
    # そのままでは debian-UI 直下への遷移 (入れ子) になる。配下に付け替えて渡す。
    location = _response_header(resp_headers, "Location")
    if location:
        out_headers["Location"] = _rewrite_vmmanager_location(location)
    out_headers["Cache-Control"] = "no-store"
    return Response(
        content=raw, status_code=status, headers=out_headers,
        media_type=content_type or None,
    )


async def _vmmanager_ws_relay(websocket: WebSocket, uri: str, subprotocol: str | None = None):
    await websocket.accept(subprotocol=subprotocol)
    cookie = websocket.headers.get("cookie")
    extra_headers = {"Cookie": cookie} if cookie else None
    try:
        async with websockets.connect(
            uri, max_size=None, open_timeout=10, additional_headers=extra_headers
        ) as upstream:
            async def browser_to_upstream():
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is not None:
                        await upstream.send(data)
                    elif message.get("text") is not None:
                        await upstream.send(message["text"])

            async def upstream_to_browser():
                async for message in upstream:
                    if isinstance(message, bytes):
                        await websocket.send_bytes(message)
                    else:
                        await websocket.send_text(message)

            tasks = [
                asyncio.create_task(browser_to_upstream()),
                asyncio.create_task(upstream_to_browser()),
            ]
            done, pending = await asyncio.wait(
                tasks, return_when=asyncio.FIRST_COMPLETED
            )
            for task in pending:
                task.cancel()
            for task in done:
                if not task.cancelled() and task.exception():
                    raise task.exception()
    except Exception as exc:
        logging.warning("VM Manager WebSocket relay: %s", exc)
    finally:
        try:
            await websocket.close()
        except Exception:
            pass


@app.websocket(VMMANAGER_PREFIX + "/ws/{ws_path:path}")
async def vmmanager_ws(websocket: WebSocket, ws_path: str):
    """SSH ターミナルなどの WebSocket を中継する。"""
    uri = f"ws://127.0.0.1:{VMMANAGER_PORT}/ws/{ws_path}"
    if websocket.url.query:
        uri += "?" + websocket.url.query
    await _vmmanager_ws_relay(websocket, uri)


@app.websocket(VMMANAGER_PREFIX + "/websockify")
async def vmmanager_websockify(websocket: WebSocket):
    """noVNC の websockify (127.0.0.1:6080) を同一オリジンで中継する。"""
    uri = f"ws://127.0.0.1:{VMMANAGER_WEBSOCKIFY_PORT}/"
    if websocket.url.query:
        uri += "?" + websocket.url.query
    # noVNC は binary サブプロトコルを要求する。ブラウザは要求した
    # サブプロトコルが応答されないとハンドシェイクを失敗させるため、
    # 中継側でも同じ値を返す (websockify の CompatibleWebSocket と同等)。
    offered = [
        p.strip() for p in websocket.headers.get("sec-websocket-protocol", "").split(",")
    ]
    subprotocol = "binary" if "binary" in offered else None
    await _vmmanager_ws_relay(websocket, uri, subprotocol)


@app.get("/api/diskmanager/status")
async def diskmanager_status():
    """インストール状態と、同一オリジンでの表示 URL を返す。"""
    svc = await run_cmd("systemctl is-enabled diskmanager 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (DISKMANAGER_DIR, DISKMANAGER_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)
    active = False
    if installed:
        state = await run_cmd("systemctl is-active diskmanager 2>/dev/null", timeout=5)
        active = state["returncode"] == 0
    return {
        "installed": installed,
        "active": active,
        "url": f"{DISKMANAGER_PREFIX}/" if installed else None,
    }


@app.get(DISKMANAGER_PREFIX)
async def diskmanager_root_redirect():
    return RedirectResponse(url=f"{DISKMANAGER_PREFIX}/")


@app.api_route(
    DISKMANAGER_PREFIX + "/{asset_path:path}",
    methods=["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"],
)
async def diskmanager_proxy(request: Request, asset_path: str):
    """Disk Manager を debian-UI と同一オリジン・同一ポートで中継する。

    /api/log-stream は SSE なのでストリーミングのまま転送する。
    """
    target = f"{DISKMANAGER_UPSTREAM}/{asset_path}"
    if request.url.query:
        target += "?" + request.url.query
    body = await request.body()
    headers = _proxy_headers(request)
    upstream = urllib.request.Request(
        target, data=body if body else None, headers=headers, method=request.method
    )
    try:
        resp = await asyncio.to_thread(
            lambda: _SELFCODE_OPENER.open(upstream, timeout=30)
        )
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        resp_headers = dict(exc.headers.items())
        content_type = _response_header(resp_headers, "Content-Type")
        raw = _rewrite_diskmanager_body(content_type, raw)
        excluded = {
            "content-length", "transfer-encoding", "connection",
            "content-encoding", "etag", "content-type", "location",
        }
        out_headers = {
            k: v for k, v in resp_headers.items() if k.lower() not in excluded
        }
        out_headers["Cache-Control"] = "no-store"
        return Response(
            content=raw,
            status_code=exc.code,
            headers=out_headers,
            media_type=content_type or None,
        )
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"Disk Manager に接続できません: {exc}")

    resp_headers = dict(resp.headers.items())
    content_type = _response_header(resp_headers, "Content-Type")
    excluded = {
        "content-length", "transfer-encoding", "connection",
        "content-encoding", "etag", "content-type", "location",
    }
    out_headers = {
        k: v for k, v in resp_headers.items() if k.lower() not in excluded
    }
    out_headers["Cache-Control"] = "no-cache"

    if content_type.startswith("text/event-stream"):

        def _stream():
            try:
                while True:
                    chunk = resp.read(4096)
                    if not chunk:
                        break
                    yield chunk
            finally:
                resp.close()

        return StreamingResponse(
            _stream(), status_code=resp.status, headers=out_headers,
            media_type=content_type or "text/event-stream",
        )

    raw = resp.read()
    resp.close()
    raw = _rewrite_diskmanager_body(content_type, raw)
    return Response(
        content=raw,
        status_code=resp.status,
        headers=out_headers,
        media_type=content_type or None,
    )


# ============================================================
# 7.x リモートデスクトップ: SelfRDP を debian-UI に内蔵
# ============================================================
# 同梱の SelfRDP の IronRDP WASM クライアントと
# Devolutions Gateway をこの PC 専用 (接続先 127.0.0.1:3389) で動かす。
# ブラウザからは debian-UI の 3355 番だけを見せ、WASM ファイルの配信と
# Gateway への WebSocket 中継を debian-UI が行うため、公開ポートは増やさない。
# SelfRDP 本体は 7171 (Gateway) / 7172 (制御 API) のループバックのみで動作する。
SELFRDP_DIR = Path(get_primary_user()[1]) / "workspace" / "selfrdp" / "selfrdp-main"
SELFRDP_LEGACY_DIR = Path("/opt/selfrdp")
SELFRDP_ASSETS = SELFRDP_DIR / "iron-assets"
SELFRDP_LEGACY_ASSETS = SELFRDP_LEGACY_DIR / "iron-assets"
SELFRDP_CONTROL_URL = "http://127.0.0.1:7172"
SELFRDP_GATEWAY_WS = "ws://127.0.0.1:7171/jet/rdp"
SELFRDP_TARGET = "127.0.0.1"  # この PC 専用。UI からは変更できない。
SELFRDP_SERVICES = ("devolutions-gateway.service", "selfrdp.service")


def _selfrdp_installed() -> bool:
    """SelfRDP のクライアント資産が配置されているか (旧インストール先も許容)。"""
    return (
        (SELFRDP_ASSETS / "pkg/ironrdp_web.js").is_file()
        or (SELFRDP_LEGACY_ASSETS / "pkg/ironrdp_web.js").is_file()
    )


def _selfrdp_control_get(path: str) -> dict:
    """SelfRDP の制御 API (127.0.0.1:7172) へ GET して JSON を返す。"""
    with urllib.request.urlopen(SELFRDP_CONTROL_URL + path, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))


@app.get("/api/remotedesktop/status")
async def remotedesktop_status():
    """インストール状態と、この PC のデスクトップユーザー名を返す。"""
    installed = _selfrdp_installed()
    active = False
    if installed:
        states = await asyncio.gather(*[
            run_cmd(f"systemctl is-active {name} 2>/dev/null", timeout=5)
            for name in SELFRDP_SERVICES
        ])
        active = all(r["returncode"] == 0 for r in states)
    username, _home, _shell = get_primary_user()
    return {
        "installed": installed,
        "active": active,
        "user": username,
        "target": SELFRDP_TARGET,
    }


@app.get("/api/remotedesktop/assets/{asset_path:path}")
async def remotedesktop_asset(asset_path: str):
    """IronRDP の WASM / JS を debian-UI と同一オリジンで配信する。"""
    if not _selfrdp_installed():
        raise HTTPException(status_code=404, detail="SelfRDP is not installed")
    assets = (
        SELFRDP_ASSETS
        if (SELFRDP_ASSETS / "pkg/ironrdp_web.js").is_file()
        else SELFRDP_LEGACY_ASSETS
    )
    base = assets.resolve()
    target = (base / asset_path).resolve()
    if target != base and base not in target.parents:
        raise HTTPException(status_code=404, detail="invalid asset path")
    if not target.is_file():
        raise HTTPException(status_code=404, detail="asset not found")
    suffix = target.suffix.lower()
    media_type = {
        ".js": "text/javascript",
        ".wasm": "application/wasm",
    }.get(suffix) or mimetypes.guess_type(target.name)[0] or "application/octet-stream"
    return FileResponse(
        target,
        media_type=media_type,
        headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
    )


@app.get("/api/remotedesktop/token")
async def remotedesktop_token():
    """この PC 宛の RDP 用 ASSOCIATION トークンを SelfRDP から取得する。"""
    try:
        data = await asyncio.to_thread(
            _selfrdp_control_get,
            "/api/rdp-token?host=" + urllib.parse.quote(SELFRDP_TARGET),
        )
    except Exception as exc:
        raise HTTPException(status_code=502, detail=f"SelfRDP制御APIに接続できません: {exc}")
    if not data.get("ok"):
        raise HTTPException(status_code=502, detail=data.get("message", "トークン取得に失敗しました"))
    return {"ok": True, "token": data["token"]}


@app.get("/api/remotedesktop/probe")
async def remotedesktop_probe():
    """この PC の RDP 方式を固定判定する (UI では方式を選ばせない)。"""
    try:
        data = await asyncio.to_thread(
            _selfrdp_control_get,
            "/api/probe?host=" + urllib.parse.quote(SELFRDP_TARGET),
        )
        return {"ok": bool(data.get("ok")), "credssp": bool(data.get("credssp", True))}
    except Exception:
        return {"ok": False, "credssp": True}


@app.websocket("/ws/remotedesktop/jet")
async def remotedesktop_jet(websocket: WebSocket):
    """IronRDP の RDCleanPath WebSocket をローカルの Gateway へ双方向中継する。"""
    await websocket.accept()
    try:
        async with websockets.connect(SELFRDP_GATEWAY_WS, max_size=None, open_timeout=10) as gateway:
            async def browser_to_gateway():
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        break
                    data = message.get("bytes")
                    if data is not None:
                        await gateway.send(data)
                    elif message.get("text") is not None:
                        await gateway.send(message["text"])

            async def gateway_to_browser():
                async for message in gateway:
                    if isinstance(message, bytes):
                        await websocket.send_bytes(message)
                    else:
                        await websocket.send_text(message)

            tasks = [
                asyncio.create_task(browser_to_gateway()),
                asyncio.create_task(gateway_to_browser()),
            ]
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in pending:
                task.cancel()
            for task in done:
                if not task.cancelled() and task.exception():
                    raise task.exception()
    except Exception as exc:
        logging.warning("remotedesktop WebSocket relay: %s", exc)
    finally:
        try:
            await websocket.close()
        except Exception:
            pass


# ============================================================
# 7.5 Backup / Restore (Clonezilla Live ISO loopback boot)
# ============================================================
CLONE_ISO_DIR = "/iso"
CLONE_ISO_GLOB = "clonezilla-live-*.iso"
GRUB_DEFAULT_FILE = "/etc/default/grub"
BACKUP_ENTRY_BEGIN = "# BEGIN debianui-backup-auto"
BACKUP_ENTRY_END = "# END debianui-backup-auto"
BACKUP_LABEL = "Clonezilla Auto Backup (debianui)"
RESTORE_LABEL = "Clonezilla Auto Restore (debianui)"
IMAGE_PREFIX_FALLBACK = "debian"
# Legacy cloneauto helper (only read for IMAGE_PREFIX compatibility)
LEGACY_RESTORE_CMD = "/usr/local/sbin/clonezilla-restore"


def _validate_block_device(device: str) -> str:
    """Validate a device path like /dev/sda1. Returns the path or raises."""
    if not re.fullmatch(r"/dev/[A-Za-z0-9._-]+", device or ""):
        raise HTTPException(status_code=400, detail="invalid device")
    return device


def _parse_lsblk_partitions(stdout: str) -> list[dict]:
    """Parse `lsblk -P` output into partition dicts.

    Applies the same filter as the clonezilla helpers (TYPE="part",
    excluding swap) so that menu indexes match between debian-UI and
    clonezilla-backup / clonezilla-restore.
    """
    parts = []
    for line in stdout.splitlines():
        if 'TYPE="part"' not in line or 'FSTYPE="swap"' in line:
            continue
        fields = dict(re.findall(r'([A-Z]+)="((?:[^"\\]|\\.)*)"', line))
        parts.append({
            "device": f"/dev/{fields.get('NAME', '')}",
            "size": fields.get("SIZE", ""),
            "fstype": fields.get("FSTYPE") or None,
            "mountpoint": fields.get("MOUNTPOINT") or None,
        })
    return parts


async def _list_clonezilla_partitions() -> list[dict]:
    r = await run_cmd("lsblk -P -o NAME,SIZE,FSTYPE,MOUNTPOINT,TYPE", timeout=15)
    if r["returncode"] != 0:
        raise HTTPException(status_code=500, detail=r["stderr"] or "lsblk failed")
    return _parse_lsblk_partitions(r["stdout"])


def _clonezilla_image_prefix() -> str:
    """Read IMAGE_PREFIX from a legacy cloneauto helper if present (default: debian)."""
    try:
        with open(LEGACY_RESTORE_CMD, encoding="utf-8", errors="replace") as f:
            txt = f.read()
        m = re.search(r'^for d in "\\?\$SRC_MNT"/([A-Za-z0-9._-]+)-\*; do', txt, re.M)
        if m:
            return m.group(1)
    except OSError:
        pass
    return IMAGE_PREFIX_FALLBACK


async def _find_clonezilla_iso() -> str | None:
    """Return the newest clonezilla-live-*.iso under /iso, or None."""
    matches = sorted(Path(CLONE_ISO_DIR).glob(CLONE_ISO_GLOB))
    return str(matches[-1]) if matches else None


def _plain_block_dev(src: str) -> str:
    """Strip the btrfs subvolume suffix findmnt appends to SOURCE.

    e.g. "/dev/vda3[/@]" -> "/dev/vda3". ocs-sr only accepts plain block
    device names and skips inputs like "vda3[/@]" as non-existent devices.
    """
    return re.sub(r"\[[^]]*\]$", "", (src or "").strip())


async def _system_target_parts() -> list[str]:
    """Partitions to save/restore: EFI, /boot (if separate), root — in that order.

    Mirrors the TARGET_PARTS list of the legacy cloneauto install script.
    """
    parts: list[str] = []
    r = await run_cmd("findmnt -n -o SOURCE,FSTYPE /boot/efi", timeout=5)
    if r["returncode"] == 0:
        fields = r["stdout"].split()
        if len(fields) == 2 and fields[1] == "vfat":
            parts.append(_plain_block_dev(fields[0]))
    b = await run_cmd("findmnt -n -o SOURCE /boot", timeout=5)
    if b["returncode"] == 0 and b["stdout"].strip():
        boot = _plain_block_dev(b["stdout"].strip())
        r = await run_cmd("findmnt -n -o SOURCE /", timeout=5)
        if boot != _plain_block_dev(r["stdout"].strip()):
            parts.append(boot)
    r = await run_cmd("findmnt -n -o SOURCE /", timeout=5)
    if r["returncode"] == 0 and r["stdout"].strip():
        dev = _plain_block_dev(r["stdout"].strip())
        if dev not in parts:
            parts.append(dev)
    return parts


def _build_auto_entry(label: str, iso_path: str, part_uuid: str,
                      prerun_dev: str, ocs_run: str) -> str:
    """Generate an unattended Clonezilla ISO-loopback menuentry block.

    ocs_prerun mounts the image repository partition at /home/partimag and
    ocs_live_run runs ocs-sr in batch mode with all arguments fixed, so no
    interactive prompt appears. ocs_final_action=reboot (-p reboot) returns
    the machine to the normal boot entry after processing.

    toram is REQUIRED when the ISO lives on the image repository partition:
    live-boot keeps that partition mounted read-only at /run/live/findiso,
    so a plain `mount <dev> /home/partimag` would share the read-only
    superblock and every ocs-sr write fails (the run then stops at the
    "Cloning finished. You can now choose to:" menu with no image created).
    toram copies the live system into RAM and unmounts /run/live/findiso,
    freeing the partition for a normal read-write mount.
    """
    params = (
        "boot=live union=overlay username=user config components quiet noswap noeject "
        "nofastboot ip=frommedia locales=en_US.UTF-8 keyboard-layouts=NONE toram "
        'ocs_lang=en_US.UTF-8 ocs_live_batch="yes" ocs_final_action=reboot '
        f'ocs_prerun="mount {prerun_dev} /home/partimag" '
        f'ocs_live_run="{ocs_run}"'
    )
    return (
        f'\nmenuentry "{label}" {{\n'
        "    insmod part_gpt\n"
        "    insmod lvm\n"
        "    insmod ext2\n"
        "    insmod loopback\n"
        "    insmod iso9660\n"
        f"    search --no-floppy --fs-uuid --set=isodev {part_uuid}\n"
        f'    set isofile="{iso_path}"\n'
        "    loopback loop ($isodev)$isofile\n"
        f"    linux  (loop)/live/vmlinuz {params} findiso=$isofile\n"
        "    initrd (loop)/live/initrd.img\n"
        "}\n"
    )


async def _write_auto_entry_block(block: str) -> tuple[bool, str]:
    """Replace the debianui-backup-auto block in 40_custom with `block` (backup first)."""
    bak = await _backup_grub_custom()
    if not bak:
        return False, "バックアップの作成に失敗しました"

    content = await _read_text(GRUB_CUSTOM_FILE)
    if content is None:
        return False, f"{GRUB_CUSTOM_FILE} を読み取れませんでした"

    pattern = re.compile(
        re.escape(BACKUP_ENTRY_BEGIN) + r".*?" + re.escape(BACKUP_ENTRY_END) + r"\n?",
        re.S,
    )
    if pattern.search(content):
        content = pattern.sub("", content)
    content = (
        content.rstrip("\n")
        + f"\n\n{BACKUP_ENTRY_BEGIN}\n"
        + block.strip("\n")
        + f"\n{BACKUP_ENTRY_END}\n"
    )

    ok, err = await _write_root_file(GRUB_CUSTOM_FILE, content)
    if not ok:
        return False, f"{GRUB_CUSTOM_FILE}への書き込みに失敗しました: {err}"
    return True, ""


async def _ensure_grub_saved() -> str:
    """Ensure GRUB_DEFAULT=saved so grub-reboot works. Returns a note or ''."""
    g = await _read_text(GRUB_DEFAULT_FILE)
    if g is None:
        raise HTTPException(status_code=500, detail="/etc/default/grub を読み取れませんでした")
    m = re.search(r"^GRUB_DEFAULT=(.*)$", g, re.M)
    if m and m.group(1).strip().strip("\"'") == "saved":
        return ""
    if m:
        cmd = _sudo(f"sed -i 's/^GRUB_DEFAULT=.*/GRUB_DEFAULT=saved/' {GRUB_DEFAULT_FILE}")
    else:
        cmd = _sudo(f"sh -c 'echo GRUB_DEFAULT=saved >> {shlex.quote(GRUB_DEFAULT_FILE)}'")
    res = await run_cmd(cmd, timeout=15)
    if res["returncode"] != 0:
        raise HTTPException(
            status_code=500,
            detail=f"GRUB_DEFAULT=saved への変更に失敗しました: {res['stderr'].strip()}",
        )
    return ("注: GRUB_DEFAULT=saved に変更しました（次回起動から1回限りのブート選択が有効になります）")


async def _list_clonezilla_images(device: str) -> list[str]:
    """List Clonezilla image directories on the given partition.

    Mirrors the image listing of clonezilla-restore (glob `<prefix>-*`,
    directories only) so indexes match.
    Temporarily mounts the partition read-only when it is not mounted.
    """
    check = await run_cmd(f"test -b {device}", timeout=5)
    if check["returncode"] != 0:
        raise HTTPException(status_code=400, detail=f"{device} is not a block device")

    prefix = _clonezilla_image_prefix()

    mnt_r = await run_cmd(f"findmnt -n -o TARGET --source {device} | head -1", timeout=5)
    src_mnt = mnt_r["stdout"].strip()
    tmp_dir = None
    if not src_mnt:
        mk = await run_cmd("mktemp -d", timeout=5)
        tmp_dir = mk["stdout"].strip()
        m = await run_cmd(f"{_sudo('mount')} -o ro {device} {tmp_dir}", timeout=30)
        if m["returncode"] != 0:
            await run_cmd(f"rmdir {tmp_dir}", timeout=5)
            raise HTTPException(
                status_code=500,
                detail=f"{device} をマウントできませんでした: {m['stderr'].strip()}",
            )
        src_mnt = tmp_dir
    try:
        ls = await run_cmd(
            f"find {src_mnt} -maxdepth 1 -type d -name '{prefix}-*' -printf '%f\\n' | LC_ALL=C sort",
            timeout=15,
        )
        return [line.strip() for line in ls["stdout"].splitlines() if line.strip()]
    finally:
        if tmp_dir:
            await run_cmd(f"{_sudo('umount')} {tmp_dir}; rmdir {tmp_dir}", timeout=15)


_SF_CLONEZILLA_BASE = "https://sourceforge.net/projects/clonezilla/files/clonezilla_live_stable"


async def _fetch_sf_listing(url: str) -> dict:
    """Fetch a SourceForge file listing page and extract the embedded net.sf.files JSON."""
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "debianui"})
        resp = await asyncio.to_thread(
            lambda: urllib.request.urlopen(req, timeout=15, context=_SSL_UNVERIFIED)
        )
        html = resp.read().decode("utf-8", errors="replace")
    except Exception as e:
        raise HTTPException(status_code=502, detail=f"SourceForgeへの接続に失敗しました: {e}")
    m = re.search(r"net\.sf\.files\s*=\s*(\{.*?\});", html, re.S)
    if not m:
        raise HTTPException(status_code=502, detail="SourceForgeのページ解析に失敗しました")
    try:
        return json.loads(m.group(1))
    except json.JSONDecodeError:
        raise HTTPException(status_code=502, detail="SourceForgeのデータ解析に失敗しました")


@app.get("/api/backup/clonezilla-versions")
async def clonezilla_versions():
    """List available Clonezilla stable versions from SourceForge."""
    data = await _fetch_sf_listing(_SF_CLONEZILLA_BASE)
    versions = []
    for name, info in data.items():
        if info.get("type") == "d" and re.match(r"^\d+\.\d+", name):
            versions.append({"name": name})
    def _ver_key(v):
        parts = re.split(r"[.\-]", v["name"])
        return [int(p) for p in parts if p.isdigit()]
    versions.sort(key=_ver_key, reverse=True)
    return {"versions": versions}


@app.get("/api/backup/clonezilla-files")
async def clonezilla_files(version: str):
    """List ISO files for a given Clonezilla version."""
    if not re.match(r"^[\d.]+-\d+$", version):
        raise HTTPException(status_code=400, detail="不正なバージョン指定です")
    url = f"{_SF_CLONEZILLA_BASE}/{version}/"
    data = await _fetch_sf_listing(url)
    files = []
    for name, info in data.items():
        if info.get("type") == "f" and name.lower().endswith(".iso"):
            dl_url = f"{_SF_CLONEZILLA_BASE}/{version}/{name}/download"
            files.append({"name": name, "download_url": dl_url})
    files.sort(key=lambda f: f["name"])
    return {"files": files}


@app.post("/api/backup/clonezilla-download")
async def clonezilla_download(req: Request):
    """Start downloading a Clonezilla ISO from SourceForge into /iso."""
    global _iso_dl_proc
    data = await _get_json(req)
    url = (data.get("url") or "").strip()
    filename = (data.get("filename") or "").strip()
    if not url or not filename:
        return {"success": False, "message": "URLとファイル名を指定してください"}
    if not re.match(r"^https?://sourceforge\.net/", url):
        return {"success": False, "message": "SourceForgeのURLを指定してください"}
    if not filename.lower().endswith(".iso"):
        return {"success": False, "message": "ISOファイルを指定してください"}
    if any(ch in filename for ch in ('"', "'", "`", "\\", "$", ";", "&", "|", "<", ">")):
        return {"success": False, "message": "ファイル名に使用できない文字が含まれています"}

    w = await run_cmd("which wget")
    if w["returncode"] != 0:
        return {"success": False, "message": "wget が見つかりません"}

    mnt = await run_cmd("findmnt -n --target /iso", timeout=5)
    if mnt["returncode"] != 0:
        return {"success": False, "message": "/iso に保存用パーティションがマウントされていません"}

    dest = f"/iso/{filename}"
    if os.path.exists(dest):
        return {"success": False, "message": f"同名のファイルが既に存在します: {filename}"}

    total = await asyncio.to_thread(_probe_content_length, url)

    async with _iso_dl_lock:
        if _iso_dl_state["running"]:
            return {"success": False, "message": "ダウンロードが既に実行中です"}
        # 失敗時に残した .part があれば --continue で途中から再開する
        part = dest + ".part"
        cmd = _sudo(
            f"wget --no-verbose --continue --tries=3 --timeout=60 "
            f"-O {shlex.quote(part)} {shlex.quote(url)}"
        )
        proc = await asyncio.create_subprocess_shell(
            cmd,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
            start_new_session=True,
        )
        _iso_dl_proc = proc
        _reset_iso_dl_state(running=True, filename=filename, path=part, total=total)
        asyncio.create_task(_iso_download_worker(proc, part, dest))
    return {"success": True, "filename": filename}


@app.get("/api/backup/status")
async def backup_status():
    """Check Clonezilla ISO presence, /iso mount status and GRUB one-shot boot readiness."""
    iso_path = await _find_clonezilla_iso()

    mnt = await run_cmd("findmnt -n -o SOURCE,FSTYPE,SIZE --target /iso", timeout=5)
    fields = mnt["stdout"].split()

    g = await _read_text(GRUB_DEFAULT_FILE) or ""
    gm = re.search(r"^GRUB_DEFAULT=(.*)$", g, re.M)
    grub_saved = bool(gm) and gm.group(1).strip().strip("\"'") == "saved"

    sb = await run_cmd("mokutil --sb-state 2>/dev/null", timeout=5)
    secure_boot = "secureboot enabled" in sb["stdout"].strip().lower()

    return {
        "iso_found": bool(iso_path),
        "iso_path": iso_path,
        "iso_mounted": mnt["returncode"] == 0,
        "iso_source": fields[0] if len(fields) > 0 else None,
        "iso_fstype": fields[1] if len(fields) > 1 else None,
        "iso_size": fields[2] if len(fields) > 2 else None,
        "grub_saved": grub_saved,
        "secure_boot": secure_boot,
    }


@app.get("/api/backup/partitions")
async def backup_partitions():
    """List partitions selectable as backup destination / restore source."""
    partitions = await _list_clonezilla_partitions()
    return {"partitions": partitions}


@app.post("/api/backup/images")
async def backup_images(req: Request):
    """List Clonezilla backup images stored on the given partition."""
    data = await _get_json(req)
    device = _validate_block_device(data.get("device", "").strip())
    images = await _list_clonezilla_images(device)
    return {"images": images, "prefix": _clonezilla_image_prefix()}


@app.post("/api/backup/run")
async def backup_run(req: Request):
    """Prepare a one-shot unattended Clonezilla run via ISO loopback boot.

    Writes an auto entry into 40_custom (loopback-booting the Clonezilla Live
    ISO with fixed ocs-sr arguments), ensures GRUB_DEFAULT=saved, runs
    update-grub and arms grub-reboot so the next boot performs the backup or
    restore automatically. The caller reboots afterwards.
    """
    data = await _get_json(req)
    mode = data.get("mode", "").strip()
    device = _validate_block_device(data.get("device", "").strip())
    image = (data.get("image") or "").strip()

    iso_path = await _find_clonezilla_iso()
    if not iso_path:
        raise HTTPException(
            status_code=400,
            detail=f"{CLONE_ISO_DIR} に {CLONE_ISO_GLOB} が見つかりません",
        )

    mnt = await run_cmd("findmnt -n -o SOURCE --target /iso", timeout=5)
    iso_src = mnt["stdout"].strip()
    if not iso_src:
        raise HTTPException(status_code=500, detail="/iso がマウントされていません")
    u = await run_cmd(f"blkid -s UUID -o value {shlex.quote(iso_src)}", timeout=10)
    part_uuid = u["stdout"].strip()
    if not part_uuid:
        raise HTTPException(
            status_code=500,
            detail=f"/iso パーティション ({iso_src}) のUUIDを取得できませんでした",
        )

    prefix = _clonezilla_image_prefix()
    targets = await _system_target_parts()
    if not targets:
        raise HTTPException(
            status_code=500, detail="バックアップ対象パーティション (/ 等) を検出できませんでした"
        )
    target_str = " ".join(targets)

    if mode == "backup":
        label = BACKUP_LABEL
        images = await _list_clonezilla_images(device)
        img_name = f"{prefix}-{datetime.now().strftime('%Y-%m-%d')}"
        if img_name in images:
            img_name = f"{prefix}-{datetime.now().strftime('%Y-%m-%d-%H%M%S')}"
        ocs_run = (
            f"ocs-sr -q2 -j2 -z1p -sc -p reboot -batch saveparts {img_name} {target_str}"
        )
        summary = f"保存先: {device} / イメージ: {img_name}"
    elif mode == "restore":
        label = RESTORE_LABEL
        if not image:
            raise HTTPException(status_code=400, detail="image is required")
        if not re.fullmatch(rf"{re.escape(prefix)}-[A-Za-z0-9._-]+", image):
            raise HTTPException(status_code=400, detail="invalid image name")
        images = await _list_clonezilla_images(device)
        if image not in images:
            raise HTTPException(
                status_code=404,
                detail=f"イメージ {image} が {device} 上に見つかりません",
            )
        ocs_run = (
            f"ocs-sr -g auto -k -scr -p reboot -batch restoreparts {image} {target_str}"
        )
        summary = f"復元元: {device} / イメージ: {image}"
    else:
        raise HTTPException(status_code=400, detail="mode must be 'backup' or 'restore'")

    # GRUB sees the ISO relative to the filesystem found by `search --fs-uuid`,
    # so the mount-point prefix (/iso) must be stripped, e.g. "/foo.iso" not
    # "/iso/foo.iso".
    mnt_t = await run_cmd(
        f"findmnt -n -o TARGET --source {shlex.quote(iso_src)}", timeout=5
    )
    iso_mnt = mnt_t["stdout"].strip() or "/"
    try:
        grub_iso = "/" + str(Path(iso_path).resolve().relative_to(Path(iso_mnt).resolve()))
    except ValueError:
        raise HTTPException(
            status_code=500,
            detail=f"{iso_path} はマウントポイント {iso_mnt} 配下にありません",
        )

    block = _build_auto_entry(label, grub_iso, part_uuid, device, ocs_run)

    ok, err = await _write_auto_entry_block(block)
    if not ok:
        raise HTTPException(status_code=500, detail=err)

    saved_note = await _ensure_grub_saved()

    upd = await run_cmd(_sudo("update-grub"), timeout=180)
    if upd["returncode"] != 0:
        raise HTTPException(
            status_code=500,
            detail=f"update-grub に失敗しました: {upd['stderr'].strip()[:300]}",
        )

    gr = await run_cmd(_sudo(f"grub-reboot {shlex.quote(label)}"), timeout=15)
    if gr["returncode"] != 0:
        raise HTTPException(
            status_code=500,
            detail=f"grub-reboot に失敗しました: {gr['stderr'].strip()}",
        )

    message = (
        f"{summary}\n"
        f"準備完了。再起動すると「{label}」で起動し、Clonezilla Live が自動処理します\n"
        f"対象: {target_str}"
    )
    if saved_note:
        message += f"\n{saved_note}"
    return {"success": True, "message": message, "label": label}


# ---------------------------------------------------------------------------
# Timeshift
# ---------------------------------------------------------------------------

@app.get("/api/timeshift/status")
async def timeshift_status():
    """Check Timeshift install state, its mode (rsync/btrfs) and btrfs usability."""
    r = await run_cmd("which timeshift 2>/dev/null", timeout=5)
    installed = r["returncode"] == 0

    btrfs_available = False
    fs_r = await run_cmd("findmnt -n -o FSTYPE /", timeout=5)
    btrfs_available = fs_r["stdout"].strip().lower() == "btrfs"

    mode = None
    if installed:
        mr = await run_cmd("timeshift --list 2>&1 | head -20", timeout=15)
        txt = mr["stdout"].lower()
        if "btrfs" in txt:
            mode = "btrfs"
        elif "rsync" in txt:
            mode = "rsync"

    configured_mode = None
    try:
        with open("/etc/timeshift/timeshift.json", encoding="utf-8") as f:
            cfg = json.load(f)
        configured_mode = "btrfs" if cfg.get("btrfs_mode") == "true" else "rsync"
    except (OSError, json.JSONDecodeError):
        pass

    return {
        "installed": installed,
        "mode": mode,
        "configured_mode": configured_mode,
        "btrfs_available": btrfs_available,
    }


@app.post("/api/timeshift/mode")
async def timeshift_set_mode(req: Request):
    """Persist the snapshot mode (rsync/btrfs) in /etc/timeshift/timeshift.json."""
    data = await _get_json(req)
    mode = (data.get("mode") or "").strip()
    if mode not in ("rsync", "btrfs"):
        return {"success": False, "message": "不正な形式が指定されました"}

    if mode == "btrfs":
        fs_r = await run_cmd("findmnt -n -o FSTYPE /", timeout=5)
        if fs_r["stdout"].strip().lower() != "btrfs":
            return {"success": False, "message": "ルートファイルシステムが btrfs ではないため btrfs モードは選択できません"}

    cfg_path = "/etc/timeshift/timeshift.json"
    cfg: dict = {}
    try:
        with open(cfg_path, encoding="utf-8") as f:
            cfg = json.load(f)
    except (OSError, json.JSONDecodeError):
        pass

    cfg["btrfs_mode"] = "true" if mode == "btrfs" else "false"
    cfg.setdefault("do_first_run", "false")
    cfg.setdefault("exclude", [])
    cfg.setdefault("exclude-apps", [])
    for k in ("schedule_monthly", "schedule_weekly", "schedule_daily", "schedule_hourly", "schedule_boot"):
        cfg.setdefault(k, "false")
    for k in ("count_monthly", "count_weekly", "count_daily", "count_hourly", "count_boot"):
        cfg.setdefault(k, "2" if k == "count_monthly" else "5")

    if not _write_file_root_safe(cfg_path, json.dumps(cfg, indent=2)):
        return {"success": False, "message": "設定ファイルの書き出しに失敗しました（権限を確認してください）"}
    return {"success": True, "mode": mode}


@app.post("/api/timeshift/install")
async def timeshift_install():
    """Install Timeshift via apt."""
    r = await run_cmd(_sudo("apt install -y timeshift"), timeout=120)
    return {
        "success": r["returncode"] == 0,
        "stdout": r["stdout"],
        "stderr": r["stderr"],
    }


def _get_timeshift_snapshot_size(name: str) -> str:
    """Return formatted size string for a Timeshift snapshot."""
    paths = [
        f"/timeshift/snapshots/{name}/rsync-log",
        f"/timeshift/snapshots-ondemand/{name}/rsync-log",
        f"/timeshift/snapshots-boot/{name}/rsync-log",
        f"/timeshift/snapshots-daily/{name}/rsync-log",
        f"/timeshift/snapshots-hourly/{name}/rsync-log",
        f"/timeshift/snapshots-weekly/{name}/rsync-log",
        f"/timeshift/snapshots-monthly/{name}/rsync-log",
    ]
    paths.extend(glob.glob(f"/run/timeshift/*/backup/timeshift/snapshots/{name}/rsync-log"))
    for p in paths:
        if os.path.isfile(p):
            try:
                with open(p, "rb") as f:
                    f.seek(max(0, f.seek(0, 2) - 4096))
                    content = f.read().decode("utf-8", errors="replace")
                m = re.search(r"Total file size:\s*([\d,]+)\s*bytes", content)
                if not m:
                    m = re.search(r"total size is\s*([\d,]+)", content)
                if m:
                    b = float(int(m.group(1).replace(",", "")))
                    for unit in ["B", "KB", "MB", "GB", "TB"]:
                        if b < 1024:
                            return f"{b:.1f} {unit}" if unit != "B" else f"{int(b)} B"
                        b /= 1024
                    return f"{b:.1f} PB"
            except Exception:
                pass
    return "-"


def _write_file_root_safe(path: str, payload: str, mkdir_dir: str | None = None) -> bool:
    """Write a file as the current user, falling back to sudo via a temp copy."""
    try:
        if mkdir_dir:
            os.makedirs(mkdir_dir, exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(payload)
        return True
    except OSError:
        pass
    try:
        fd, tmp = tempfile.mkstemp(prefix="debianui_", suffix=".tmp")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(payload)
        cmd = f"cp '{tmp}' '{path}'"
        if mkdir_dir:
            cmd = f"mkdir -p '{mkdir_dir}' && {cmd}"
        r = subprocess.run(_sudo(cmd), shell=True, capture_output=True, timeout=15)
        os.unlink(tmp)
        return r.returncode == 0
    except Exception:
        return False


_SERVUI_TS_EXCLUDES_PATH = "/etc/debianui/timeshift-excludes.json"


def _read_debianui_ts_excludes() -> list[str] | None:
    """Read the debian-UI managed exclude list (source of truth for the UI)."""
    try:
        with open(_SERVUI_TS_EXCLUDES_PATH, encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data.get("excludes"), list):
            return [str(x) for x in data["excludes"] if str(x).strip()]
    except (OSError, json.JSONDecodeError):
        pass
    return None


def _write_debianui_ts_excludes(excludes: list[str]) -> bool:
    payload = json.dumps({"excludes": excludes}, indent=2)
    return _write_file_root_safe(
        _SERVUI_TS_EXCLUDES_PATH, payload, mkdir_dir=os.path.dirname(_SERVUI_TS_EXCLUDES_PATH)
    )


def _default_ts_excludes() -> list[str]:
    """Build the default exclude list (home dirs, /root, non-root mounts)."""
    default_excludes: list[str] = []
    try:
        for u in os.listdir("/home"):
            if os.path.isdir(os.path.join("/home", u)) and not u.startswith("."):
                default_excludes.append(f"/home/{u}/**")
    except OSError:
        pass
    if not default_excludes:
        default_excludes = ["/home/user/**"]
    default_excludes.append("/root/**")
    try:
        root_src = subprocess.check_output(
            "findmnt -n -o SOURCE /", shell=True, text=True, timeout=5
        ).strip()
        for line in subprocess.check_output(
            "findmnt -n -o SOURCE,TARGET", shell=True, text=True, timeout=5
        ).splitlines():
            parts = line.split()
            if len(parts) >= 2 and parts[0] != root_src and parts[0].startswith("/dev/"):
                mp = parts[1].rstrip("/")
                if mp and mp != "/":
                    default_excludes.append(f"{mp}/**")
    except Exception:
        pass
    return default_excludes


_TS_SCHEDULE_TYPES = ("monthly", "weekly", "daily", "hourly", "boot")
_TS_DEFAULT_COUNTS = {"monthly": 2, "weekly": 3, "daily": 5, "hourly": 6, "boot": 5}


def _cfg_bool(value: object, default: bool = False) -> bool:
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value.strip().lower() == "true"
    return default


def _read_ts_schedule(cfg: dict) -> dict:
    """Build the schedule view of a Timeshift config dict."""
    schedule: dict = {
        "stop_cron_emails": _cfg_bool(cfg.get("stop_cron_emails"), True),
    }
    for t in _TS_SCHEDULE_TYPES:
        raw = cfg.get(f"count_{t}", _TS_DEFAULT_COUNTS[t])
        try:
            keep = int(raw)
        except (TypeError, ValueError):
            keep = _TS_DEFAULT_COUNTS[t]
        schedule[t] = {
            "enabled": _cfg_bool(cfg.get(f"schedule_{t}"), False),
            "keep": keep,
        }
    return schedule


def _ts_cron_content(line: str, stop_emails: bool) -> str:
    sh = "SHELL=/bin/bash\nPATH=/usr/local/sbin:/usr/local/bin:/sbin:/bin:/usr/sbin:/usr/bin\n"
    if stop_emails:
        sh += 'MAILTO=""\n'
    return sh + "\n" + line + "\n"


def _sync_ts_cron(schedule: dict) -> None:
    """Sync /etc/cron.d/timeshift-* files with the configured schedule."""
    scheduled = any(schedule[t]["enabled"] for t in _TS_SCHEDULE_TYPES)
    stop = bool(schedule.get("stop_cron_emails", True))
    hourly_path = "/etc/cron.d/timeshift-hourly"
    boot_path = "/etc/cron.d/timeshift-boot"

    def write_cron(path: str, line: str) -> None:
        if _write_file_root_safe(path, _ts_cron_content(line, stop)):
            subprocess.run(
                _sudo(f"chown root:root '{path}' && chmod 644 '{path}'"),
                shell=True, capture_output=True, timeout=15,
            )

    def remove_cron(path: str) -> None:
        try:
            os.remove(path)
            return
        except OSError:
            pass
        subprocess.run(_sudo(f"rm -f '{path}'"), shell=True, capture_output=True, timeout=15)

    if scheduled:
        write_cron(hourly_path, "0 * * * * root timeshift --check --scripted")
    else:
        remove_cron(hourly_path)

    if schedule.get("boot", {}).get("enabled"):
        write_cron(boot_path, "@reboot root sleep 10m && timeshift --create --scripted --tags B")
    else:
        remove_cron(boot_path)


@app.get("/api/timeshift/snapshots")
async def timeshift_snapshots():
    """List existing Timeshift snapshots."""
    r = await run_cmd("timeshift --list 2>&1", timeout=30)
    if r["returncode"] != 0 and "no snapshots found" not in r["stdout"].lower():
        raise HTTPException(status_code=500, detail=r["stderr"] or r["stdout"])

    snapshots = []
    for line in r["stdout"].splitlines():
        m = re.match(r"^\s*(\d+)\s+>\s+(\S+)\s+(\S+)\s*(.*)", line)
        if m:
            s_name = m.group(2).strip()
            snapshots.append({
                "id": int(m.group(1)),
                "name": s_name,
                "tags": m.group(3).strip(),
                "description": m.group(4).strip(),
                "size": _get_timeshift_snapshot_size(s_name),
            })

    # Snapshot names are "YYYY-MM-DD_HH-MM-SS", so descending name order is
    # newest first.
    snapshots.sort(key=lambda s: s["name"], reverse=True)

    # Read the currently configured exclude list from the Timeshift config.
    excludes: list[str] = []
    has_config = False
    cfg = {}
    try:
        with open("/etc/timeshift/timeshift.json", encoding="utf-8") as f:
            cfg = json.load(f)
            has_config = True
            excludes = cfg.get("exclude", [])
    except (OSError, json.JSONDecodeError):
        pass

    if not has_config:
        # First run: persist the defaults into the config file so that later
        # edits made in the UI are kept instead of being overwritten on reload.
        excludes = _default_ts_excludes()
        cfg = {
            "exclude": excludes,
            "do_first_run": "false",
            "btrfs_mode": "false",
            "exclude-apps": [],
        }
        _write_file_root_safe(
            "/etc/timeshift/timeshift.json", json.dumps(cfg, indent=2)
        )
        _write_debianui_ts_excludes(excludes)
    elif not excludes and cfg.get("do_first_run") == "true":
        excludes = _default_ts_excludes()

    debianui_excludes = _read_debianui_ts_excludes()
    if debianui_excludes is not None:
        excludes = debianui_excludes

    return {"snapshots": snapshots, "excludes": excludes, "schedule": _read_ts_schedule(cfg)}


@app.post("/api/timeshift/schedule")
async def timeshift_save_schedule(req: Request):
    """Save the snapshot schedule to /etc/timeshift/timeshift.json and sync cron."""
    data = await _get_json(req)
    sched = data.get("schedule")
    stop_emails = data.get("stop_cron_emails")

    cfg_path = "/etc/timeshift/timeshift.json"
    cfg: dict = {}
    try:
        with open(cfg_path, encoding="utf-8") as f:
            cfg = json.load(f)
    except (OSError, json.JSONDecodeError):
        pass

    if isinstance(sched, dict):
        for t in _TS_SCHEDULE_TYPES:
            item = sched.get(t)
            if not isinstance(item, dict):
                continue
            cfg[f"schedule_{t}"] = "true" if bool(item.get("enabled")) else "false"
            keep = item.get("keep")
            if isinstance(keep, (int, float)) and 0 < keep <= 999:
                cfg[f"count_{t}"] = int(keep)
    if stop_emails is not None:
        cfg["stop_cron_emails"] = "true" if bool(stop_emails) else "false"

    schedule = _read_ts_schedule(cfg)
    if not _write_file_root_safe(cfg_path, json.dumps(cfg, indent=2)):
        return {"success": False, "message": "設定ファイルの書き出しに失敗しました（権限を確認してください）"}

    _sync_ts_cron(schedule)

    return {"success": True, "message": "スケジュールを保存しました", "schedule": schedule}


@app.post("/api/timeshift/excludes")
async def timeshift_save_excludes(req: Request):
    """Save the exclude list to /etc/timeshift/timeshift.json."""
    data = await _get_json(req)
    excludes_raw = data.get("excludes")

    excludes: list[str] = []
    if isinstance(excludes_raw, list):
        excludes = [str(x).strip() for x in excludes_raw if str(x).strip()]
    elif isinstance(excludes_raw, str) and excludes_raw.strip():
        excludes = [l.strip() for l in excludes_raw.splitlines() if l.strip()]

    cfg_path = "/etc/timeshift/timeshift.json"
    cfg: dict = {}
    try:
        with open(cfg_path, encoding="utf-8") as f:
            cfg = json.load(f)
    except (OSError, json.JSONDecodeError):
        pass

    cfg["exclude"] = excludes
    cfg.setdefault("do_first_run", "false")
    cfg.setdefault("btrfs_mode", "false")
    cfg.setdefault("exclude-apps", [])

    if not _write_file_root_safe(cfg_path, json.dumps(cfg, indent=2)):
        return {"success": False, "message": "設定ファイルの書き出しに失敗しました（権限を確認してください）"}
    _write_debianui_ts_excludes(excludes)

    # Verify what actually landed on disk (external processes may rewrite it).
    try:
        with open(cfg_path, encoding="utf-8") as f:
            on_disk = json.load(f).get("exclude", [])
        print(f"[timeshift-save] written={excludes} on_disk_after={on_disk}", flush=True)
        if on_disk != excludes:
            return {"success": False, "message": f"保存後に設定が他プロセスによって書き換えられました: {on_disk}"}
    except (OSError, json.JSONDecodeError):
        pass

    return {"success": True, "message": "除外設定を保存しました"}


@app.post("/api/timeshift/create")
async def timeshift_create(req: Request):
    """Build the command to create a Timeshift snapshot (sent to terminal).

    The exclude paths are written into /etc/timeshift/timeshift.json first
    because the Timeshift CLI does not accept ``--exclude`` flags.
    """
    data = await _get_json(req)
    comment = (data.get("comment") or "").strip()
    excludes_raw = data.get("excludes")

    excludes: list[str] = []
    if isinstance(excludes_raw, list):
        excludes = [str(x).strip() for x in excludes_raw if str(x).strip()]
    elif isinstance(excludes_raw, str) and excludes_raw.strip():
        excludes = [l.strip() for l in excludes_raw.splitlines() if l.strip()]

    exclude_json = json.dumps(excludes)
    print(f"[timeshift-create] excludes from client: {exclude_json}", flush=True)
    _write_debianui_ts_excludes(excludes)
    safe_comment = comment.replace("'", "'\\''") if comment else ""
    comment_arg = f" --comments '{safe_comment}'" if comment else ""

    # Detect root device for config and stdin fallback.
    r = await run_cmd("findmnt -n -o SOURCE /", timeout=5)
    root_dev = _plain_block_dev(r["stdout"]) if r["returncode"] == 0 else ""
    r_uuid = await run_cmd("findmnt -n -o UUID /", timeout=5)
    root_uuid = r_uuid["stdout"].strip() if r_uuid["returncode"] == 0 else ""

    script_body = (
        "#!/usr/bin/env python3\n"
        "import json, os\n"
        "c = '/etc/timeshift/timeshift.json'\n"
        "d = {}\n"
        "if os.path.isfile(c):\n"
        "    with open(c) as _f: d = json.load(_f)\n"
        f"d['exclude'] = {exclude_json}\n"
        "d['do_first_run'] = 'false'\n"
        "d.setdefault('btrfs_mode', 'false')\n"
        "d.setdefault('schedule_monthly', 'false')\n"
        "d.setdefault('schedule_weekly', 'false')\n"
        "d.setdefault('schedule_daily', 'false')\n"
        "d.setdefault('schedule_hourly', 'false')\n"
        "d.setdefault('schedule_boot', 'false')\n"
        "d.setdefault('count_monthly', '2')\n"
        "d.setdefault('count_weekly', '3')\n"
        "d.setdefault('count_daily', '5')\n"
        "d.setdefault('count_hourly', '6')\n"
        "d.setdefault('count_boot', '5')\n"
        "d.setdefault('exclude-apps', [])\n"
        f"d['backup_device_uuid'] = '{root_uuid}'\n"
        "with open(c, 'w') as _f: json.dump(d, _f, indent=2)\n"
    )

    # Write the helper script directly (no shell, no subprocess).
    ts_script = f"/tmp/ts_update_{os.getpid()}.py"
    try:
        with open(ts_script, "w", encoding="utf-8") as f:
            f.write(script_body)
    except OSError as e:
        return {"success": False, "message": f"ヘルパースクリプトの書き出しに失敗しました: {e}"}

    # Pipe device name to stdin as fallback for the backup-device prompt
    # (--yes only answers y/n questions, not the numbered device selector).
    stdin_arg = f"echo '{root_dev}' |" if root_dev else ""
    cmd = f"sudo python3 {ts_script} && {stdin_arg} sudo timeshift --create --yes{comment_arg}"

    label = comment or "(コメントなし)"
    return {"success": True, "cmd": cmd, "message": f"スナップショットを作成中: {label}"}


@app.post("/api/timeshift/restore")
async def timeshift_restore(req: Request):
    """Build the command to restore a Timeshift snapshot (sent to terminal)."""
    data = await _get_json(req)
    snapshot_id = data.get("snapshot_id")
    if snapshot_id is None:
        raise HTTPException(status_code=400, detail="snapshot_id is required")

    # Validate snapshot_id is a non-negative integer
    try:
        snapshot_id = int(snapshot_id)
        if snapshot_id < 0:
            raise ValueError
    except (TypeError, ValueError):
        raise HTTPException(status_code=400, detail="invalid snapshot_id")

    snapshots_resp = await timeshift_snapshots()
    snapshots = snapshots_resp["snapshots"]
    target = next((s for s in snapshots if s["id"] == snapshot_id), None)
    if target is None:
        raise HTTPException(status_code=404, detail=f"スナップショット {snapshot_id} が見つかりません")

    root_dev = ""
    r = await run_cmd("findmnt -n -o SOURCE /", timeout=5)
    if r["returncode"] == 0 and r["stdout"].strip():
        # findmnt appends the btrfs subvolume (e.g. "/dev/vda3[/@]") and
        # timeshift rejects it with "E: Device not found", so strip it.
        root_dev = _plain_block_dev(r["stdout"])

    target_arg = f" --target '{root_dev}'" if root_dev else ""
    cmd = f"sudo timeshift --restore --snapshot '{target['name']}'{target_arg} --skip-grub --scripted --yes"
    return {"success": True, "cmd": cmd, "message": f"スナップショット {snapshot_id} ({target['name']}) を復元します"}


@app.post("/api/timeshift/delete")
async def timeshift_delete(req: Request):
    """Delete a Timeshift snapshot."""
    data = await _get_json(req)
    snapshot_id = data.get("snapshot_id")
    if snapshot_id is None:
        raise HTTPException(status_code=400, detail="snapshot_id is required")

    try:
        snapshot_id = int(snapshot_id)
        if snapshot_id < 0:
            raise ValueError
    except (TypeError, ValueError):
        raise HTTPException(status_code=400, detail="invalid snapshot_id")

    snapshots_resp = await timeshift_snapshots()
    snapshots = snapshots_resp["snapshots"]
    target = next((s for s in snapshots if s["id"] == snapshot_id), None)
    if target is None:
        raise HTTPException(status_code=404, detail=f"スナップショット {snapshot_id} が見つかりません")

    r = await run_cmd(
        _sudo(f"timeshift --delete --snapshot '{target['name']}' --yes"),
        timeout=300,
    )
    return {
        "success": r["returncode"] == 0,
        "message": f"スナップショット {snapshot_id} ({target['name']}) を削除しました" if r["returncode"] == 0 else f"削除に失敗しました: {r['stderr'] or r['stdout']}",
    }


# ============================================================
# 8. アプリ/設定 (Cachy-UI の「アプリ/設定」ページを参考にした、apt 版)
# ============================================================
# cachy-UI / ubuntu-UI の実装を参考に debian-UI 用に作成。
# パッケージ操作は Debian 向けの apt に置き換えている。
APP_INSTALL_KEYS = ("chrome", "edge", "thunderbird", "libreoffice", "vlc", "ssh", "spice_vdagent", "bing_wall")

APP_LABELS: dict[str, str] = {
    "chrome": "Google Chrome",
    "edge": "Microsoft Edge",
    "thunderbird": "Thunderbird",
    "libreoffice": "LibreOffice",
    "vlc": "VLC",
    "ssh": "SSH",
    "spice_vdagent": "spice-vdagent",
    "bing_wall": "Bing壁紙",
}

CHROME_DEB_URL = "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb"
# fwlink (linkid=2099617) は現状 Windows 用の実行ファイルを返すため、
# 公式 apt リポジトリ経由でインストールする。
EDGE_GPG_KEY = "https://packages.microsoft.com/keys/microsoft.asc"
EDGE_REPO_LIST = "deb [arch=amd64 signed-by=/usr/share/keyrings/microsoft-edge.gpg] https://packages.microsoft.com/repos/edge/ stable main"


async def _dpkg_installed_status(package: str) -> dict:
    """dpkg での導入状態を確認する。"""
    q = await run_cmd(f"dpkg -s {shlex.quote(package)} 2>/dev/null | grep -q 'ok installed'", timeout=10)
    v = await run_cmd(f"dpkg-query -W -f='${{Version}}' {shlex.quote(package)} 2>/dev/null", timeout=10)
    installed = q["returncode"] == 0
    detail = v["stdout"].strip() if (installed and v["returncode"] == 0 and v["stdout"].strip()) else ""
    return {"installed": installed, "detail": detail}


async def _check_app_status() -> dict:
    status: dict = {}

    status["chrome"] = await _dpkg_installed_status("google-chrome-stable")
    if not status["chrome"]["installed"]:
        w_chrome = await run_cmd("which google-chrome google-chrome-stable 2>/dev/null", timeout=5)
        status["chrome"]["installed"] = w_chrome["returncode"] == 0

    status["edge"] = await _dpkg_installed_status("microsoft-edge-stable")
    if not status["edge"]["installed"]:
        w_edge = await run_cmd("which microsoft-edge-stable microsoft-edge 2>/dev/null", timeout=5)
        status["edge"]["installed"] = w_edge["returncode"] == 0

    status["thunderbird"] = await _dpkg_installed_status("thunderbird")
    status["vlc"] = await _dpkg_installed_status("vlc")

    lo = await _dpkg_installed_status("libreoffice-core")
    if not lo["installed"]:
        w_lo = await run_cmd("which libreoffice 2>/dev/null", timeout=5)
        lo["installed"] = w_lo["returncode"] == 0
    status["libreoffice"] = lo

    q_ssh = await _dpkg_installed_status("openssh-server")
    en_ssh = await run_cmd("systemctl is-enabled ssh 2>/dev/null", timeout=5)
    ac_ssh = await run_cmd("systemctl is-active ssh 2>/dev/null", timeout=5)
    svc_on = en_ssh["stdout"].strip() == "enabled" or ac_ssh["stdout"].strip() == "active"
    svc_state = f"{en_ssh['stdout'].strip()} / {ac_ssh['stdout'].strip()}" if (en_ssh["stdout"].strip() or ac_ssh["stdout"].strip()) else ""
    status["ssh"] = {
        "installed": q_ssh["installed"] or svc_on,
        "detail": svc_state or q_ssh["detail"],
    }

    status["spice_vdagent"] = await _dpkg_installed_status("spice-vdagent")

    # Debian には snap 版 BingWall が無いため、同梱 cron スクリプト方式で判定する
    bw_installed = os.path.isfile(BING_WP_SCRIPT) or os.path.isfile(BING_WP_CRON)
    status["bing_wall"] = {"installed": bw_installed,
                           "detail": "bing-wallpaper.sh (cron)" if bw_installed else ""}
    return status


async def _install_single_app(key: str) -> dict:
    """アプリを1件インストールする。戻り値: {success, output}。"""
    logs: list[str] = []

    async def _step(cmd: str, timeout: int = 900) -> bool:
        r = await run_cmd(cmd, timeout=timeout)
        if r["stdout"].strip():
            logs.append(r["stdout"].strip()[-2000:])
        if r["returncode"] != 0:
            logs.append(f"エラー: {(r['stderr'] or r['stdout']).strip()[-2000:]}")
            return False
        return True

    if key == "chrome":
        if not await _step(f"curl -fsSL {CHROME_DEB_URL} -o /tmp/google-chrome-stable.deb", timeout=300):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        ok = await _step(_sudo("apt-get install -y /tmp/google-chrome-stable.deb"), timeout=1800)
        return {"success": ok, "output": "\n".join(logs)[-3000:]}
    elif key == "edge":
        if not await _step(f"curl -fsSL {EDGE_GPG_KEY} | gpg --dearmor --yes -o /tmp/microsoft-edge.gpg", timeout=300):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        if not await _step(_sudo("install -m 0644 /tmp/microsoft-edge.gpg /usr/share/keyrings/microsoft-edge.gpg")):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        if not await _step(_sudo(f"echo '{EDGE_REPO_LIST}' > /etc/apt/sources.list.d/microsoft-edge.list")):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        if not await _step(_sudo("apt-get update && apt-get install -y microsoft-edge-stable"), timeout=1800):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        return {"success": True, "output": "\n".join(logs)[-3000:]}
    elif key == "thunderbird":
        # Debian には thunderbird-locale-ja が無い (本体にロケール同梱) ためベストエフォートで試す
        if not await _step(_sudo("apt-get install -y thunderbird"), timeout=1800):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        await _step(_sudo("apt-get install -y thunderbird-locale-ja"), timeout=600)
        return {"success": True, "output": "\n".join(logs)[-3000:]}
    elif key == "libreoffice":
        # メタパッケージ libreoffice に加え、GTK3 VCL プラグインと CJK フォントも入れる
        # (無いと gen プラグインで起動してファイルダイアログ等が見た目通りにならない)
        ok = await _step(_sudo("apt-get install -y libreoffice libreoffice-l10n-ja libreoffice-help-ja libreoffice-gtk3 fonts-noto-cjk"), timeout=1800)
        return {"success": ok, "output": "\n".join(logs)[-3000:]}
    elif key == "vlc":
        ok = await _step(_sudo("apt-get install -y vlc"), timeout=1800)
        return {"success": ok, "output": "\n".join(logs)[-3000:]}
    elif key == "ssh":
        if not await _step(_sudo("apt-get install -y openssh-server"), timeout=1800):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        # セキュリティ設定で無効化 (マスク) されていた場合の復旧も兼ねる
        await _step(_sudo("systemctl unmask ssh ssh.socket"), timeout=120)
        ok = await _step(_sudo("systemctl enable --now ssh"), timeout=120)
        return {"success": ok, "output": "\n".join(logs)[-3000:]}
    elif key == "spice_vdagent":
        if not await _step(_sudo("apt-get install -y spice-vdagent"), timeout=1800):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        # デーモン有効化はベストエフォート (ユーザーセッション側エージェントは
        # /etc/xdg/autostart 経由でデスクトップログイン時に自動起動する)
        await _step(_sudo("systemctl enable --now spice-vdagentd"), timeout=120)
        return {"success": True, "output": "\n".join(logs)[-3000:]}
    elif key == "bing_wall":
        # Debian (snap なし) でも動くよう、同梱の bing-wallpaper.sh + cron で導入する
        if not await _step(_sudo(f"install -m 0755 {shlex.quote(BING_WP_REPO_SCRIPT)} {shlex.quote(BING_WP_SCRIPT)}"), timeout=120):
            return {"success": False, "output": "\n".join(logs)[-3000:]}
        ok = await _step(
            f"{_sudo('mkdir -p /etc/cron.d')} && printf %s {shlex.quote(BING_WP_CRON_CONTENT)} | {_sudo('tee ' + shlex.quote(BING_WP_CRON))} >/dev/null",
            timeout=120,
        )
        return {"success": ok, "output": "\n".join(logs)[-3000:]}
    return {"success": False, "output": "不明なアプリ指定です"}


@app.get("/api/apps/status")
async def apps_status():
    """各アプリの導入状態を返す。"""
    return {"apps": await _check_app_status()}


@app.post("/api/apps/install")
async def apps_install(req: Request):
    """チェックされたアプリをインストールする。"""
    data = await _get_json(req)
    keys = data.get("apps") or []
    if not isinstance(keys, list) or not keys:
        raise HTTPException(status_code=400, detail="apps are required")
    clean = [k for k in keys if k in APP_INSTALL_KEYS]
    if not clean:
        raise HTTPException(status_code=400, detail="invalid apps")
    seen: list[str] = []
    for k in clean:
        if k not in seen:
            seen.append(k)
    results: dict = {}
    for k in seen:
        results[k] = await _install_single_app(k)
    success = all(v["success"] for v in results.values())
    summary = ", ".join(f"{APP_LABELS[k]}: {'OK' if v['success'] else 'NG'}" for k, v in results.items())
    return {"success": success, "results": results, "message": summary}


# --- デスクトップ環境 (Xfce + LightDM + 日本語入力) の状態 ---
# 参考: hirogura.com/post/79878「最小限のデスクトップと日本語入力を追加」+「自動ログイン」。
# 導入自体は重い apt 処理のため、他のアプリと同様にターミナルからスクリプトで実行する。
@app.get("/api/apps/desktop/status")
async def desktop_env_status():
    """Xfce / LightDM / 日本語入力 / 電源管理 / ターミナル / ごみ箱 / GRUB / 自動ログインの状態を返す。"""
    username, _home, _shell = get_primary_user()
    xfce, lightdm_pkg, mozc, gvfs_pkg, terminal_pkg, polkit_pkg = await asyncio.gather(*[
        _dpkg_installed_status("xfce4"),
        _dpkg_installed_status("lightdm"),
        _dpkg_installed_status("fcitx5-mozc"),
        _dpkg_installed_status("gvfs"),
        _dpkg_installed_status("xfce4-terminal"),
        _dpkg_installed_status("polkitd"),
    ])
    en_lightdm, default_target = await asyncio.gather(
        run_cmd("systemctl is-enabled lightdm 2>/dev/null", timeout=5),
        run_cmd("systemctl get-default 2>/dev/null", timeout=5),
    )
    grub_timeout = None
    try:
        with open("/etc/default/grub", encoding="utf-8", errors="replace") as f:
            for line in f:
                m = re.match(r"^GRUB_TIMEOUT=(-?\d+)", line.strip())
                if m:
                    grub_timeout = int(m.group(1))
    except OSError:
        pass
    autologin_user = ""
    try:
        with open("/etc/lightdm/lightdm.conf.d/20-autologin.conf", encoding="utf-8", errors="replace") as f:
            for line in f:
                m = re.match(r"^autologin-user=(.+)$", line.strip())
                if m:
                    autologin_user = m.group(1).strip()
    except OSError:
        pass
    return {
        "installed": xfce["installed"] and lightdm_pkg["installed"],
        "primary_user": username,
        "xfce": xfce["installed"],
        "lightdm": lightdm_pkg["installed"],
        "lightdm_enabled": en_lightdm["stdout"].strip() == "enabled",
        "default_target_graphical": default_target["stdout"].strip() == "graphical.target",
        "japanese_input": mozc["installed"],
        "terminal": terminal_pkg["installed"],
        "power_management": polkit_pkg["installed"],
        "trash": gvfs_pkg["installed"],
        "grub_timeout": grub_timeout,
        "autologin_user": autologin_user,
    }


# --- デスクトップショートカット (.desktop をデスクトップへコピー) ---
SHORTCUT_DEFS: dict[str, dict] = {
    "google-chrome": {"label": "Google Chrome", "candidates": ["google-chrome.desktop"]},
    "microsoft-edge": {"label": "Microsoft Edge", "candidates": ["microsoft-edge.desktop", "microsoft-edge-stable.desktop", "com.microsoft.Edge.desktop"]},
    "thunderbird": {"label": "Thunderbird", "candidates": ["thunderbird.desktop", "org.mozilla.Thunderbird.desktop", "thunderbird_thunderbird.desktop"]},
    "libreoffice-calc": {"label": "LibreOffice Calc", "candidates": ["libreoffice-calc.desktop", "org.libreoffice.calc.desktop"]},
    "libreoffice-writer": {"label": "LibreOffice Writer", "candidates": ["libreoffice-writer.desktop", "org.libreoffice.writer.desktop"]},
    "libreoffice-impress": {"label": "LibreOffice Impress", "candidates": ["libreoffice-impress.desktop", "org.libreoffice.impress.desktop"]},
    "vlc": {"label": "VLC", "candidates": ["vlc.desktop"]},
    # 電源ショートカットはコピー元が無いため .desktop を生成する
    # (参考: hirogura.com/post/80137#hg-toc-9)
    "shutdown": {
        "label": "シャットダウン", "candidates": [], "filename": "shutdown.desktop",
        "content": "[Desktop Entry]\nType=Application\nName=シャットダウン\n"
                   "Comment=システムのシャットダウン\nExec=xfce4-session-logout --halt\n"
                   "Icon=org.xfce.panel.actions\nTerminal=false\nCategories=System;\n",
    },
    "reboot": {
        "label": "再起動", "candidates": [], "filename": "reboot.desktop",
        "content": "[Desktop Entry]\nType=Application\nName=再起動\n"
                   "Comment=システムの再起動\nExec=xfce4-session-logout --reboot\n"
                   "Icon=edit-undo\nTerminal=false\nCategories=System;\n",
    },
    "suspend": {
        "label": "サスペンド", "candidates": [], "filename": "suspend.desktop",
        "content": "[Desktop Entry]\nType=Application\nName=サスペンド\n"
                   "Comment=システムのサスペンド\nExec=xfce4-session-logout --suspend\n"
                   "Icon=go-first-rtl\nTerminal=false\nCategories=System;\n",
    },
    "update": {
        "label": "アップデート", "candidates": [], "filename": "update.desktop",
        "requires": "apt",
        "content": "[Desktop Entry]\nType=Application\nName=アップデート\n"
                   "Comment=sudo apt update && sudo apt upgrade -y\n"
                   "Exec=bash -c \"sudo apt update && sudo apt upgrade -y; echo; "
                   "echo '完了しました。Enterキーで閉じます。'; read\"\n"
                   "Icon=system-software-update\nTerminal=true\nCategories=System;\n",
    },
}

SHORTCUT_APPDIRS = [
    "/usr/local/share/applications",
    "/usr/share/applications",
    ".local/share/applications",  # ホーム相対
    ".local/share/flatpak/exports/share/applications",
    "/var/lib/flatpak/exports/share/applications",
    "/var/lib/snapd/desktop/applications",
]


def _get_desktop_dir(username: str, home: str) -> str:
    """プライマリユーザーのデスクトップディレクトリを取得する。"""
    dest = ""
    r = subprocess.run(
        ["sudo", "-u", username, "xdg-user-dir", "DESKTOP"],
        capture_output=True, text=True, timeout=10,
    ) if IS_ROOT else subprocess.run(
        ["xdg-user-dir", "DESKTOP"],
        capture_output=True, text=True, timeout=10,
    )
    if r.returncode == 0 and r.stdout.strip():
        dest = r.stdout.strip()
    if not dest:
        cand_jp = os.path.join(home, "デスクトップ")
        dest = cand_jp if os.path.isdir(cand_jp) else os.path.join(home, "Desktop")
    os.makedirs(dest, exist_ok=True)
    try:
        pw = pwd.getpwnam(username)
        os.chown(dest, pw.pw_uid, pw.pw_gid)
    except Exception:
        pass
    return dest


def _is_nodisplay_desktop(path: str) -> bool:
    """NoDisplay=true の .desktop か判定する (transitional パッケージ等)。

    NoDisplay=true の .desktop はデスクトップに置いても
    アプリメニューに表示されない実体 (Icon= が解決しない名前の
    場合がありアイコン無し表示になる) のため、ショートカットの
    コピー元としては避ける。
    """
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fp:
            head = fp.read(4096)
    except OSError:
        return False
    return re.search(r"^NoDisplay=true\s*$", head, flags=re.MULTILINE) is not None


def _find_desktop_source(candidates: list[str], home: str) -> str | None:
    """XDG 標準ディレクトリから .desktop ファイルを探す。

    候補ファイル名を優先して全ディレクトリを検索する。
    全候補が NoDisplay=true の場合は最初に見つかったものを返す。
    """
    fallback: str | None = None
    for f in candidates:
        for d in SHORTCUT_APPDIRS:
            base = os.path.join(home, d) if d.startswith(".") else d
            if not os.path.isdir(base):
                continue
            full = os.path.join(base, f)
            if not os.path.isfile(full):
                continue
            if _is_nodisplay_desktop(full):
                if fallback is None:
                    fallback = full
                continue
            return full
    return fallback


def _shortcut_generated_content(spec: dict) -> str:
    """生成型ショートカット (電源系) の .desktop 内容。コピー型は空文字。"""
    return spec.get("content") or ""


def _shortcut_source_found(spec: dict, home: str) -> tuple[bool, str]:
    """ショートカットの作成可否とコピー元パスを返す。

    生成型は xfce4-session-logout があれば作成可能 (コピー元は無し)。
    """
    if _shortcut_generated_content(spec):
        import shutil as _shutil
        return bool(_shutil.which(spec.get("requires") or "xfce4-session-logout")), ""
    src = _find_desktop_source(spec["candidates"], home)
    return bool(src), src or ""


def _shortcut_dest_name(key: str, spec: dict, src: str) -> str:
    return spec.get("filename") or (os.path.basename(src) if src else f"{key}.desktop")


def _write_shortcut_file(spec: dict, src: str, dest: str, username: str) -> None:
    """ショートカットを dest へ配置する (生成型は内容を書き、コピー型はコピー)。"""
    content = _shortcut_generated_content(spec)
    if content:
        with open(dest, "w", encoding="utf-8") as fp:
            fp.write(content)
    else:
        import shutil as _shutil
        _shutil.copyfile(src, dest)
    os.chmod(dest, 0o755)
    _chown_user(dest, username)


def _chown_user(path: str, username: str) -> None:
    try:
        pw = pwd.getpwnam(username)
        os.chown(path, pw.pw_uid, pw.pw_gid)
    except Exception:
        pass


@app.get("/api/apps/shortcuts")
async def apps_shortcuts_list():
    """作成可能なショートカット一覧 (ソース有無・作成済み) を返す。"""
    username, home, _shell = get_primary_user()
    try:
        desktop_dir = await asyncio.to_thread(_get_desktop_dir, username, home)
    except Exception as e:
        raise HTTPException(status_code=500, detail=f"デスクトップディレクトリを取得できませんでした: {e}")
    items = []
    for key, spec in SHORTCUT_DEFS.items():
        source_found, src_path = await asyncio.to_thread(
            _shortcut_source_found, spec, home)
        dest = os.path.join(desktop_dir, _shortcut_dest_name(key, spec, src_path))
        items.append({
            "key": key,
            "label": spec["label"],
            "source_found": source_found,
            "created": os.path.isfile(dest),
            "dest": dest,
        })
    return {"desktop_dir": desktop_dir, "shortcuts": items}


@app.post("/api/apps/shortcuts")
async def apps_shortcuts_create(req: Request):
    """チェックされたデスクトップショートカットを作成する。"""
    data = await _get_json(req)
    keys = data.get("shortcuts") or []
    if not isinstance(keys, list) or not keys:
        raise HTTPException(status_code=400, detail="shortcuts are required")
    clean = [k for k in keys if k in SHORTCUT_DEFS]
    if not clean:
        raise HTTPException(status_code=400, detail="invalid shortcuts")
    username, home, _shell = get_primary_user()
    try:
        desktop_dir = await asyncio.to_thread(_get_desktop_dir, username, home)
    except Exception as e:
        return {"success": False, "message": f"デスクトップディレクトリを取得できませんでした: {e}"}
    results: dict = {}
    for key in dict.fromkeys(clean):
        spec = SHORTCUT_DEFS[key]
        try:
            source_found, src = await asyncio.to_thread(
                _shortcut_source_found, spec, home)
            if not source_found:
                results[key] = {"success": False, "message": ".desktop ファイルが見つかりません (アプリ未インストールの可能性)"}
                continue
            dest = os.path.join(desktop_dir, _shortcut_dest_name(key, spec, src))

            def _copy() -> None:
                _write_shortcut_file(spec, src, dest, username)

            def _mark_trusted() -> None:
                # GNOME (desktop-icons-ng) は metadata::trusted が無いと
                # 「不許可」オーバーレイ付きアイコンで表示するため、
                # ユーザー権限で trusted を設定する。
                # dbus-run-session では独立バスの gvfsd-metadata が呼ばれて
                # デスクトップに反映されないため、ユーザーの既存セッションバスに直結する。
                try:
                    pw = pwd.getpwnam(username)
                    runtime = f"/run/user/{pw.pw_uid}"
                    if not os.path.isdir(runtime):
                        return
                    env_vars = (
                        f"XDG_RUNTIME_DIR={runtime}",
                        f"DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus",
                    )
                    # Xfce は metadata::xfce-exe-checksum (ファイルの SHA-256) が
                    # 無いと信頼確認ダイアログを出すため、あわせて設定する。
                    import hashlib as _hashlib
                    with open(dest, "rb") as _fp:
                        checksum = _hashlib.sha256(_fp.read()).hexdigest()
                    for attr, value in (("metadata::trusted", "true"),
                                        ("metadata::xfce-exe-checksum", checksum)):
                        if IS_ROOT:
                            subprocess.run(
                                ["sudo", "-u", username, "env", *env_vars,
                                 "gio", "set", dest, attr, value],
                                capture_output=True, text=True, timeout=60,
                            )
                        else:
                            subprocess.run(
                                ["env", *env_vars, "gio", "set", dest, attr, value],
                                capture_output=True, text=True, timeout=60,
                            )
                except Exception:
                    pass

            await asyncio.to_thread(_copy)
            await asyncio.to_thread(_mark_trusted)
            results[key] = {"success": True, "message": dest}
        except Exception as e:
            results[key] = {"success": False, "message": str(e)}
    success = all(v["success"] for v in results.values())
    summary = ", ".join(f"{SHORTCUT_DEFS[k]['label']}: {'OK' if v['success'] else 'NG'}" for k, v in results.items())
    return {"success": success, "results": results, "message": summary}


# --- パネル2へ追加 (Xfce パネル2にランチャーを追加) ---
def _panel2_config(home: str) -> dict:
    """xfce4-panel.xml からパネル2のプラグイン構成を読む。"""
    import xml.etree.ElementTree as ET

    xml_path = os.path.join(
        home, ".config", "xfce4", "xfconf", "xfce-perchannel-xml", "xfce4-panel.xml")
    result = {"exists": os.path.isfile(xml_path), "plugin_ids": [], "plugins": {}}
    if not result["exists"]:
        return result
    try:
        root = ET.parse(xml_path).getroot()
    except Exception:
        return result
    for prop in root.iter("property"):
        name = prop.get("name") or ""
        if name == "panel-2":
            for sub in prop.iter("property"):
                if sub.get("name") == "plugin-ids":
                    result["plugin_ids"] = [
                        int(v.get("value")) for v in sub.findall("value")
                        if (v.get("value") or "").isdigit()
                    ]
        elif name.startswith("plugin-") and name[7:].isdigit():
            items = []
            for sub in prop.findall("property"):
                if sub.get("name") == "items":
                    items = [v.get("value") or "" for v in sub.findall("value")]
            result["plugins"][int(name[7:])] = {
                "type": prop.get("value") or "", "items": items}
    return result


def _panel2_launcher_files(home: str, cfg: dict) -> list[str]:
    """パネル2のランチャーが参照する .desktop ファイル一覧。"""
    files = []
    for pid in cfg["plugin_ids"]:
        plugin = cfg["plugins"].get(pid) or {}
        if plugin.get("type") != "launcher":
            continue
        for item in plugin.get("items") or []:
            files.append(os.path.join(
                home, ".config", "xfce4", "panel", f"launcher-{pid}", item))
    return files


def _desktop_exec_line(path: str) -> str:
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as fp:
            for line in fp:
                if line.startswith("Exec="):
                    return line.strip()
    except OSError:
        pass
    return ""


def _run_as_user_session(username: str, argv: list[str]) -> subprocess.CompletedProcess:
    """ユーザーの既存セッションバスに直結してコマンドを実行する。"""
    pw = pwd.getpwnam(username)
    runtime = f"/run/user/{pw.pw_uid}"
    env_vars = [
        f"XDG_RUNTIME_DIR={runtime}",
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus",
        f"HOME={pw.pw_dir}",
    ]
    if IS_ROOT:
        cmd = ["sudo", "-u", username, "env", *env_vars, *argv]
    else:
        cmd = ["env", *env_vars, *argv]
    return subprocess.run(cmd, capture_output=True, text=True, timeout=30)


@app.get("/api/apps/panel2")
async def apps_panel2_list():
    """パネル2へ追加可能な項目一覧 (ソース有無・追加済み) を返す。"""
    username, home, _shell = get_primary_user()
    cfg = await asyncio.to_thread(_panel2_config, home)
    launcher_files = await asyncio.to_thread(_panel2_launcher_files, home, cfg)
    launcher_names = {os.path.basename(f) for f in launcher_files}
    launcher_execs = {
        _desktop_exec_line(f) for f in launcher_files if os.path.isfile(f)}
    items = []
    for key, spec in SHORTCUT_DEFS.items():
        source_found, src_path = await asyncio.to_thread(
            _shortcut_source_found, spec, home)
        content = _shortcut_generated_content(spec)
        content_exec = ""
        for line in content.splitlines():
            if line.startswith("Exec="):
                content_exec = line.strip()
        added = f"{key}.desktop" in launcher_names or (
            bool(src_path) and _desktop_exec_line(src_path) in launcher_execs
            and _desktop_exec_line(src_path) != "") or (
            bool(content_exec) and content_exec in launcher_execs)
        items.append({
            "key": key,
            "label": spec["label"],
            "source_found": source_found,
            "created": added,
        })
    return {"panel2_exists": bool(cfg["plugin_ids"]), "shortcuts": items}


@app.post("/api/apps/panel2")
async def apps_panel2_add(req: Request):
    """チェックされた項目を Xfce パネル2にランチャーとして追加する。"""
    data = await _get_json(req)
    keys = data.get("shortcuts") or []
    if not isinstance(keys, list) or not keys:
        raise HTTPException(status_code=400, detail="shortcuts are required")
    clean = [k for k in keys if k in SHORTCUT_DEFS]
    if not clean:
        raise HTTPException(status_code=400, detail="invalid shortcuts")
    username, home, _shell = get_primary_user()

    # xfconf の書き込みは XML ファイルへ即時反映されないため、
    # 複数件追加時は構成をメモリ上で引き継いで番号の再利用を防ぐ
    cfg = _panel2_config(home)

    def _add_one(key: str) -> dict:
        if not cfg["plugin_ids"]:
            return {"success": False, "message": "パネル2が見つかりません (Xfceパネル設定を確認してください)"}
        spec = SHORTCUT_DEFS[key]
        source_found, src = _shortcut_source_found(spec, home)
        if not source_found:
            return {"success": False, "message": ".desktop ファイルが見つかりません (アプリ未インストールの可能性)"}
        launcher_files = _panel2_launcher_files(home, cfg)
        if f"{key}.desktop" in {os.path.basename(f) for f in launcher_files}:
            return {"success": True, "message": "追加済みです"}
        new_id = max(list(cfg["plugins"].keys()) + cfg["plugin_ids"]) + 1
        launcher_dir = os.path.join(home, ".config", "xfce4", "panel", f"launcher-{new_id}")
        os.makedirs(launcher_dir, exist_ok=True)
        _chown_user(launcher_dir, username)
        dest = os.path.join(launcher_dir, f"{key}.desktop")
        _write_shortcut_file(spec, src, dest, username)
        # xfconf 経由で登録する (稼働中のパネルに即時反映させるため)
        r = _run_as_user_session(username, [
            "xfconf-query", "-c", "xfce4-panel",
            "-p", f"/plugins/plugin-{new_id}", "-n", "-t", "string", "-s", "launcher"])
        if r.returncode != 0:
            return {"success": False, "message": f"xfconf 登録に失敗しました: {(r.stderr or r.stdout).strip()}"}
        r = _run_as_user_session(username, [
            "xfconf-query", "-c", "xfce4-panel",
            "-p", f"/plugins/plugin-{new_id}/items", "-n", "-a",
            "-t", "string", "-s", f"{key}.desktop"])
        if r.returncode != 0:
            return {"success": False, "message": f"xfconf 登録に失敗しました: {(r.stderr or r.stdout).strip()}"}
        # 既存ランチャーの直後へ挿入する (無ければ末尾)
        ids = list(cfg["plugin_ids"])
        insert_at = len(ids)
        for idx, pid in enumerate(ids):
            if (cfg["plugins"].get(pid) or {}).get("type") == "launcher":
                insert_at = idx + 1
        ids.insert(insert_at, new_id)
        argv = ["xfconf-query", "-c", "xfce4-panel",
                "-p", "/panels/panel-2/plugin-ids", "-a"]
        for pid in ids:
            argv += ["-t", "int", "-s", str(pid)]
        r = _run_as_user_session(username, argv)
        if r.returncode != 0:
            return {"success": False, "message": f"xfconf 登録に失敗しました: {(r.stderr or r.stdout).strip()}"}
        cfg["plugin_ids"] = ids
        cfg["plugins"][new_id] = {"type": "launcher", "items": [f"{key}.desktop"]}
        return {"success": True, "message": f"パネル2に追加しました (launcher-{new_id})"}

    results: dict = {}
    for key in dict.fromkeys(clean):
        try:
            results[key] = await asyncio.to_thread(_add_one, key)
        except Exception as e:
            results[key] = {"success": False, "message": str(e)}
    success = all(v["success"] for v in results.values())
    summary = ", ".join(
        f"{SHORTCUT_DEFS[k]['label']}: {'OK' if v['success'] else 'NG'}"
        for k, v in results.items())
    return {"success": success, "results": results, "message": summary}


# ============================================================
# 8.5 Webアプリ: Ventoy-UI (同梱ソースから導入)
# ============================================================
# 同梱ソースを workspace 配下に配置し、systemd サービス (ventoy-ui) として
# 常駐させ、Tailscale Serve 経由で使う Webアプリ。外部リポジトリは参照しない。
VENTOY_UI_DIR = (
    Path(get_primary_user()[1]) / "workspace" / "ventoyui" / "ventoyui-main"
)
VENTOY_UI_LEGACY_DIR = Path("/opt/ventoy-ui")
VENTOY_UI_LEGACY_DIR = (
    Path(get_primary_user()[1]) / "workspace" / "ventoyui" / "ventoyui-main"
)
VENTOY_UI_SRC = Path(__file__).parent / "ventoyui"
VENTOY_UI_PORT = 3363
VENTOY_UI_SERVICE = "ventoy-ui"


async def _tailscale_https_url(port: int) -> str | None:
    """Tailscale の DNS名から https URL を組み立てる (取得できなければ None)。"""
    ts = await run_cmd("tailscale status --json 2>/dev/null", timeout=5)
    try:
        data = json.loads(ts["stdout"])
        dns = data.get("Self", {}).get("DNSName", "")
        if dns:
            hostname = dns.rstrip(".")
            return f"https://{hostname}:{port}/"
    except (json.JSONDecodeError, KeyError, AttributeError):
        pass
    return None


@app.get("/api/ventoyui/status")
async def ventoyui_status():
    """Ventoy-UI の導入状態と起動用 URL を返す。"""
    svc = await run_cmd(f"systemctl is-enabled {VENTOY_UI_SERVICE} 2>/dev/null", timeout=5)
    checks = await asyncio.gather(*[
        run_cmd(f"test -d {shlex.quote(str(path))}", timeout=5)
        for path in (VENTOY_UI_DIR, VENTOY_UI_LEGACY_DIR)
    ])
    installed = svc["returncode"] == 0 or any(r["returncode"] == 0 for r in checks)

    active = ""
    if installed:
        act = await run_cmd(f"systemctl is-active {VENTOY_UI_SERVICE} 2>/dev/null", timeout=5)
        active = act["stdout"].strip()

    url = await _tailscale_https_url(VENTOY_UI_PORT) if installed else None
    return {"installed": installed, "active": active, "url": url, "port": VENTOY_UI_PORT}


@app.post("/api/ventoyui/install")
async def ventoyui_install():
    """同梱ソースから Ventoy-UI をインストール/更新する (外部リポジトリ不使用)。"""
    logs: list[str] = []
    if not (VENTOY_UI_SRC / "app.py").is_file():
        return {"success": False, "message": "同梱の Ventoy-UI ソースが見つかりません"}
    r = await run_cmd(
        _sudo(
            f"mkdir -p {shlex.quote(str(VENTOY_UI_DIR))} && "
            f"cp -a {shlex.quote(str(VENTOY_UI_SRC))}/. {shlex.quote(str(VENTOY_UI_DIR))}/"
        ),
        timeout=300,
    )
    logs.append((r["stdout"] or r["stderr"]).strip())
    if r["returncode"] != 0:
        return {"success": False,
                "message": f"ソースの配置に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}"}

    # 同梱ユニットのプレースホルダを実際のインストール先に置き換える
    svc_content = (VENTOY_UI_SRC / "ventoy-ui.service").read_text(encoding="utf-8")
    svc_content = svc_content.replace("__VENTOYUI_DIR__", str(VENTOY_UI_DIR))
    svc_src = os.path.join(VENTOY_UI_DIR, "ventoy-ui.service")
    r = await run_cmd(
        _sudo(f"tee {shlex.quote(svc_src)} >/dev/null"),
        timeout=60,
        stdin_data=svc_content,
    )
    if r["returncode"] != 0:
        return {"success": False, "message": "systemd ユニットの配置に失敗しました"}
    steps = [
        _sudo(f"cp {shlex.quote(svc_src)} /etc/systemd/system/{VENTOY_UI_SERVICE}.service"),
        _sudo("systemctl daemon-reload"),
        _sudo(f"systemctl enable --now {VENTOY_UI_SERVICE}"),
    ]
    for cmd in steps:
        r = await run_cmd(cmd, timeout=120)
        if (r["stdout"] or "").strip():
            logs.append(r["stdout"].strip()[-1000:])
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"サービス登録に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}"}

    # Tailscale Serve で https 公開する (既存の Serve 設定は残したまま追加。失敗しても導入自体は成功扱い)
    ts = await run_cmd(
        f"tailscale serve --bg --https={VENTOY_UI_PORT} http://127.0.0.1:{VENTOY_UI_PORT} 2>&1",
        timeout=30,
    )
    tail = (ts["stdout"] or ts["stderr"] or "").strip()[-500:]
    if tail:
        logs.append(tail)

    url = await _tailscale_https_url(VENTOY_UI_PORT)
    msg = "Ventoy-UI をインストールしました。"
    if url:
        msg += f" 「起動」ボタンで開けます ({url})"
    detail = "\n".join(l for l in logs if l).strip()[-2000:]
    return {"success": True, "message": msg, "url": url, "output": detail}


# ============================================================
# 7.x Webアプリ: Ookla Speedtest CLI (回線速度測定)
# ============================================================
# 公式 tarball に同梱されたバイナリを /usr/local/bin に配置する。
# Python 版 speedtest-cli と混同しないよう、--version の出力で公式版を確認する。
SPEEDTEST_BIN = "/usr/local/bin/speedtest"
SPEEDTEST_VERSION = "1.2.0"
SPEEDTEST_DOWNLOAD_BASE = "https://install.speedtest.net/app/cli"
_SPEEDTEST_ARCH_MAP = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
    "i386": "i386",
    "i686": "i386",
    "armv7l": "armhf",
    "armv6l": "armel",
}


async def _speedtest_binary() -> str | None:
    """公式 Ookla CLI が実行可能な場合にそのパスを返す。"""
    for path in (SPEEDTEST_BIN, "/usr/bin/speedtest"):
        if (await run_cmd(f"test -x {shlex.quote(path)}", timeout=5))["returncode"] != 0:
            continue
        version = await run_cmd(f"{shlex.quote(path)} --version 2>&1", timeout=10)
        if "speedtest by ookla" in version["stdout"].lower():
            return path
    return None


@app.get("/api/speedtest/status")
async def speedtest_status():
    """Ookla Speedtest CLI の導入状態を返す。"""
    path = await _speedtest_binary()
    version = None
    if path:
        version_out = await run_cmd(f"{shlex.quote(path)} --version 2>&1", timeout=10)
        match = re.search(r"\d+\.\d+\.\d+(?:\.\d+)?", version_out["stdout"])
        version = match.group(0) if match else None
    return {"installed": bool(path), "version": version, "path": path}


@app.post("/api/speedtest/install")
async def speedtest_install():
    """Ookla 公式の Linux バイナリをダウンロードして /usr/local/bin に導入する。"""
    arch = _SPEEDTEST_ARCH_MAP.get(platform.machine().lower())
    if not arch:
        return {"success": False,
                "message": f"未対応のアーキテクチャです: {platform.machine()}"}

    archive = f"ookla-speedtest-{SPEEDTEST_VERSION}-linux-{arch}.tgz"
    tmpdir = tempfile.mkdtemp(prefix="debianui-speedtest-")
    try:
        url = shlex.quote(f"{SPEEDTEST_DOWNLOAD_BASE}/{archive}")
        downloaded = os.path.join(tmpdir, archive)
        dl = await run_cmd(
            f"curl -fsSL --max-time 120 {url} -o {shlex.quote(downloaded)}",
            timeout=150,
        )
        if dl["returncode"] != 0:
            return {"success": False,
                    "message": f"ダウンロードに失敗しました: {(dl['stderr'] or dl['stdout']).strip()[:300]}"}

        extracted = await run_cmd(
            f"tar -xzf {shlex.quote(downloaded)} -C {shlex.quote(tmpdir)}", timeout=60)
        if extracted["returncode"] != 0:
            return {"success": False,
                    "message": f"展開に失敗しました: {(extracted['stderr'] or extracted['stdout']).strip()[:300]}"}

        installed = await run_cmd(
            _sudo(f"install -m 755 {shlex.quote(os.path.join(tmpdir, 'speedtest'))} "
                  f"{SPEEDTEST_BIN}"),
            timeout=60,
        )
        if installed["returncode"] != 0:
            return {"success": False,
                    "message": f"配置に失敗しました: {(installed['stderr'] or installed['stdout']).strip()[:300]}"}

        version = await run_cmd(f"{SPEEDTEST_BIN} --version 2>&1", timeout=10)
        match = re.search(r"\d+\.\d+\.\d+(?:\.\d+)?", version["stdout"])
        if "speedtest by ookla" not in version["stdout"].lower() or not match:
            return {"success": False, "message": "公式バイナリの確認に失敗しました"}
        return {"success": True,
                "message": f"Ookla Speedtest CLI {match.group(0)} をインストールしました。"}
    finally:
        shutil.rmtree(tmpdir, ignore_errors=True)


@app.post("/api/speedtest/run")
async def speedtest_run():
    """日本のサーバーを選んで Ookla Speedtest を実行し、結果を返す。"""
    binary = await _speedtest_binary()
    if not binary:
        raise HTTPException(status_code=400, detail="Speedtest CLI がインストールされていません")

    listing = await run_cmd(
        f"{shlex.quote(binary)} --accept-license --accept-gdpr --servers --format=json",
        timeout=90,
    )
    if listing["returncode"] != 0:
        detail = (listing["stderr"] or listing["stdout"]).strip()[-300:]
        raise HTTPException(status_code=502, detail=f"サーバー一覧の取得に失敗しました: {detail}")
    try:
        servers = json.loads(listing["stdout"]).get("servers", [])
    except (json.JSONDecodeError, AttributeError):
        raise HTTPException(status_code=502, detail="サーバー一覧の解析に失敗しました")

    japanese = [s for s in servers
                if str(s.get("country", "")).lower() in ("japan", "jp")]
    if not japanese:
        raise HTTPException(status_code=502, detail="日本のサーバーが見つかりませんでした")
    server = japanese[0]

    result = await run_cmd(
        f"{shlex.quote(binary)} --accept-license --accept-gdpr "
        f"--server-id={int(server['id'])} --format=json",
        timeout=240,
    )
    if result["returncode"] != 0:
        detail = (result["stderr"] or result["stdout"]).strip()[-300:]
        raise HTTPException(status_code=502, detail=f"計測に失敗しました: {detail}")
    try:
        data = json.loads(result["stdout"])
    except json.JSONDecodeError:
        raise HTTPException(status_code=502, detail="計測結果の解析に失敗しました")

    def to_mbps(value) -> float:
        try:
            return round(float(value) * 8 / 1_000_000, 2)
        except (TypeError, ValueError):
            return 0.0

    def ms(value) -> float:
        try:
            return round(float(value), 2)
        except (TypeError, ValueError):
            return 0.0

    ping = data.get("ping") or {}
    result_url = (data.get("result") or {}).get("url")
    return {
        "success": True,
        "server": {
            "id": server["id"],
            "name": server.get("name", ""),
            "location": server.get("location", ""),
            "country": server.get("country", ""),
        },
        "download_mbps": to_mbps((data.get("download") or {}).get("bandwidth")),
        "upload_mbps": to_mbps((data.get("upload") or {}).get("bandwidth")),
        "ping_ms": ms(ping.get("latency")),
        "jitter_ms": ms(ping.get("jitter")),
        "packet_loss": data.get("packetLoss"),
        "result_url": result_url,
        "timestamp": data.get("timestamp"),
    }


# ============================================================
# 7.x Webアプリ: OpenCode Desktop のペアリングリンク / パスワード
# ============================================================
# どちらもサービスの所有者の設定 (~/.config/opencode) を参照するため、
# 実際に 49374 を待ち受けているサービス所有者として実行する (下記参照)。
# 秘密情報なのでログには出さず、UI にだけ返す。
OPENCODE_DESKTOP_SERVE_PORT = 3379


def _as_user_cmd(username: str, cmd: str) -> str:
    """指定ユーザーとしてコマンドを実行する。"""
    if IS_ROOT:
        return f"sudo -u {shlex.quote(username)} {cmd}"
    # すでにそのユーザーとして動いている場合は sudo 不要 (パスワードなし sudo が
    # 無い環境で無駄なパスワード要求を避ける。ユーザーサービスで稼働中など)。
    try:
        current_user = pwd.getpwuid(os.getuid()).pw_name
    except (KeyError, OSError):
        current_user = ""
    if username and username == current_user:
        return cmd
    return f"sudo -u {shlex.quote(username)} {cmd}"


def _opencode_service_owner() -> tuple[str, str]:
    """49374 を待ち受けている OpenCode サービスの所有ユーザー (username, home) を返す。

    別ユーザーのサービスが 49374 を占有していると、プライマリユーザーで
    `opencode pair` を実行してもポート競合で失敗する (約20秒のリトライ後に
    エラー)。ペアリング/パスワード/再起動は、実際に待ち受けているサービスの
    所有者として実行することで、そのサービスに対する操作として成立させる。
    待ち受けが無い/特定できない場合はプライマリユーザーにフォールバックする
    (その場合は実行時にそのユーザーのサービスが自動起動する)。
    """
    username, home, _shell = get_primary_user()
    try:
        r = subprocess.run(
            ["ss", "-ltnp", "sport = :49374"],
            capture_output=True, text=True, timeout=5,
        )
        m = re.search(r"pid=(\d+)", r.stdout or "")
        if not m:
            return username, home
        pid = int(m.group(1))
        with open(f"/proc/{pid}/status", encoding="utf-8") as f:
            for line in f:
                if line.startswith("Uid:"):
                    uid = int(line.split()[1])
                    pw = pwd.getpwuid(uid)
                    return pw.pw_name, pw.pw_dir
    except (OSError, ValueError, KeyError, subprocess.SubprocessError):
        pass
    return username, home


def _opencode_error_summary(text: str, limit: int = 300) -> str:
    """opencode のエラー出力から要点 (Error: 行) を抽出して返す。

    スタックトレース末尾だけを返すと原因が分からないため、先頭の Error 行を優先する。"""
    lines = [l.strip() for l in (text or "").splitlines() if l.strip()]
    errs = [l for l in lines if l.startswith("Error:")]
    chosen = errs[:2] if errs else lines[:2]
    summary = " ".join(chosen)
    return summary[:limit]


@app.get("/api/opencode-desktop/user")
async def opencode_desktop_user():
    """OpenCode サービスを起動すべきプライマリユーザーを返す。

    root で起動すると 49374 を root が占有し、ユーザーの OpenCode Desktop が
    接続できなくなる (「このサーバーにアクセスできません」) ため、
    インストール側では必ずここで解決したユーザーを使う。
    """
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"success": False, "message": f"ユーザー {username} が見つかりません。"}
    if username == "root" or uid < 1000:
        return {"success": False,
                "message": "ログインユーザーを特定できませんでした。root で起動しないためインストールを中止します。"}
    runtime = f"/run/user/{uid}"
    return {"success": True, "username": username, "home": home, "uid": uid,
            "runtime_dir": runtime if os.path.isdir(runtime) else ""}


def _opencode_bin(home: str) -> str:
    """service / pair に対応する opencode CLI を解決して返す。

    指定ユーザー (サービス所有者) のホームにある公式インストーラ配置の
    ~/.opencode/bin/opencode を優先する。サービス所有者と CLI を導入した
    ユーザーが食い違う場合 (selfcode が root で CLI を起動して 49374 を
    占有するなど) でも見つかるよう、プライマリユーザーと root の導入先
    も探す (pair / service restart は所有者として実行すれば、バイナリの
    置き場所は所有者のホームでなくてよい)。

    Desktop (.deb) の /usr/bin/opencode は GUI アプリ (Rune 製) で
    CLI ではない。`service --help` でも rc=0 を返すため、その判定だけでは
    GUI を採用してしまい、起動時に "rune: no GPU: ..." で失敗する。
    --version の出力に "rune" を含むものは Desktop とみなして除外する
    (selfcode の isOpencodeDesktopBin と同じ判定)。
    """
    candidates: list[str] = []

    def _add(path: str) -> None:
        if path and path not in candidates:
            candidates.append(path)

    _add(os.path.join(home, ".opencode", "bin", "opencode"))
    try:
        _add(os.path.join(get_primary_user()[1], ".opencode", "bin", "opencode"))
    except Exception:
        pass
    _add("/root/.opencode/bin/opencode")
    _add("/usr/local/bin/opencode")
    _add("/usr/bin/opencode")
    _add(shutil.which("opencode") or "")
    for candidate in candidates:
        if not os.access(candidate, os.X_OK):
            continue
        try:
            version = subprocess.run(
                [candidate, "--version"],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=5,
            )
        except (OSError, subprocess.SubprocessError):
            continue
        if "rune" in (version.stdout or "").lower():
            continue
        try:
            probe = subprocess.run(
                [candidate, "service", "--help"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
            )
        except (OSError, subprocess.SubprocessError):
            continue
        if probe.returncode == 0:
            return shlex.quote(candidate)
    return "opencode"


@app.post("/api/opencode-desktop/pair")
async def opencode_desktop_pair():
    """Web UI サインイン用のペアリングリンクを発行する (1回限り・5分で失効)。"""
    # 実際に 49374 を待ち受けているサービスの所有者として実行する。
    # プライマリユーザーと所有者が異なるとポート競合で約20秒リトライして失敗する。
    username, home = _opencode_service_owner()
    base = await _tailscale_https_url(OPENCODE_DESKTOP_SERVE_PORT)
    if not base:
        return {"success": False,
                "message": "Tailscale のホスト名を取得できませんでした。Tailscale の接続を確認してください。"}
    base = base.rstrip("/")
    opencode = _opencode_bin(home)
    r = await run_cmd(
        _as_user_cmd(username, f"{opencode} pair --url {shlex.quote(base)}"),
        timeout=30, extra_env={"HOME": home},
    )
    combined = ((r["stdout"] or "") + "\n" + (r["stderr"] or "")).strip()
    urls = re.findall(r"https?://[^\s'\"<>]+", combined)
    if r["returncode"] == 0 and urls:
        # トークン付きリンクはベース URL より長いため、最長のものを採用する。
        link = max(urls, key=len).rstrip(".,;)")
        return {"success": True, "link": link}
    return {"success": False,
            "message": _opencode_error_summary(combined) or "ペアリングリンクを取得できませんでした"}


@app.get("/api/opencode-desktop/password")
async def opencode_desktop_password():
    """service.json に保存された自動生成パスワードを返す。

    実際に待ち受けているサービスの所有者の service.json を読む。"""
    username, home = _opencode_service_owner()
    path = os.path.join(home, ".config", "opencode", "service.json")
    r = await run_cmd(_as_user_cmd(username, f"cat {shlex.quote(path)}"),
                      timeout=10, extra_env={"HOME": home})
    if r["returncode"] != 0:
        return {"success": False,
                "message": "service.json が見つかりません。OpenCode Desktop をインストールしてサービスを起動してください。"}
    try:
        password = json.loads(r["stdout"])["password"]
    except (json.JSONDecodeError, KeyError, TypeError):
        return {"success": False, "message": "service.json からパスワードを取得できませんでした。"}
    if not isinstance(password, str) or not password:
        return {"success": False, "message": "パスワードが設定されていません。"}
    return {"success": True, "password": password}


def _opencode_serve_configured(cfg) -> bool:
    """serve status JSON に OpenCode 用ポート (3379) の設定があるか。"""
    tcp = (cfg.get("TCP") or {}).get(str(OPENCODE_DESKTOP_SERVE_PORT))
    web = any(f":{OPENCODE_DESKTOP_SERVE_PORT}" in name
              for name in (cfg.get("Web") or {}))
    return bool(tcp or web)


@app.get("/api/opencode-desktop/url")
async def opencode_desktop_url():
    """Tailscale Serve 経由の OpenCode Web UI URL を返す。"""
    # Serve が未設定のときに URL だけ返すと、ブラウザで
    # 「このサーバーにアクセスできません」になって原因が分からない。
    ts = await run_cmd("tailscale serve status --json 2>/dev/null", timeout=5)
    try:
        cfg = json.loads(ts["stdout"])
        if not _opencode_serve_configured(cfg):
            # インストール時の Serve 設定が漏れた場合に自動で設定し直す。
            # 長いインストール実行中にターミナルへ先読み入力した後続行が
            # フラッシュされて Serve 設定が実行されないことがあるため、
            # 「開く」時にも自己修復できるようにする。バックエンドは root で
            # 実行されるため sudo は不要。自動設定後も未設定なら再実行を促す。
            port = OPENCODE_DESKTOP_SERVE_PORT
            fix = await run_cmd(
                f"tailscale serve --bg --https={port} http://127.0.0.1:49374 2>/dev/null",
                timeout=30,
            )
            configured = False
            if fix["returncode"] == 0:
                ts2 = await run_cmd("tailscale serve status --json 2>/dev/null", timeout=5)
                try:
                    configured = _opencode_serve_configured(json.loads(ts2["stdout"]))
                except (json.JSONDecodeError, AttributeError, TypeError):
                    configured = False
            if not configured:
                return {"success": False,
                        "message": f"Tailscale Serve の {port} 番が設定されていません。"
                                   "自動設定にも失敗しました。"
                                   "「OpenCode Desktopをインストール」を再実行してください。"}
    except (json.JSONDecodeError, AttributeError, TypeError):
        pass  # 設定を読めない場合はホスト名から URL を返す (従来動作)

    url = await _tailscale_https_url(OPENCODE_DESKTOP_SERVE_PORT)
    if not url:
        return {"success": False,
                "message": "Tailscale のホスト名を取得できませんでした。Tailscale の接続を確認してください。"}
    return {"success": True, "url": url}


@app.post("/api/opencode-desktop/restart")
async def opencode_desktop_restart():
    """OpenCode のバックグラウンドサービスを再起動する。

    実際に待ち受けているサービスの所有者として再起動する。"""
    username, home = _opencode_service_owner()
    opencode = _opencode_bin(home)
    r = await run_cmd(_as_user_cmd(username, f"{opencode} service restart"),
                      timeout=60, extra_env={"HOME": home})
    output = (r["stdout"] or r["stderr"] or "").strip()[-500:]
    if r["returncode"] != 0:
        return {"success": False,
                "message": _opencode_error_summary(output) or "OpenCodeサービスの再起動に失敗しました。"}
    return {"success": True, "message": "OpenCodeサービスを再起動しました。", "output": output}


# --- 共通: ログイン中デスクトップセッションの検出 ---
# debian-UI (root) には DISPLAY 等が引き継がれないため、ログイン中の
# ユーザープロセスの environ から引く (下記の noVNC / 最小化 共通)。
_DESKTOP_ENV_KEYS = (
    "DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS", "XDG_SESSION_TYPE", "XDG_DATA_DIRS",
    "XDG_CURRENT_DESKTOP", "DESKTOP_SESSION", "XDG_SESSION_DESKTOP",
)


def _as_bool(value) -> bool:
    """JSON の真偽値を解釈する (文字列の false / 0 も False として扱う)。"""
    if isinstance(value, str):
        return value.strip().lower() not in ("false", "0", "no", "off", "disable", "disabled")
    return bool(value)


def _detect_desktop_session(uid: int) -> dict[str, str] | None:
    """指定 UID のデスクトップセッション環境を /proc から検出する。

    複数の候補があれば、環境変数の揃ったものを優先する。
    値は返却用ではなく起動コマンド組み立て専用とし、API では返さない。
    """
    best: dict[str, str] | None = None
    best_score = -1
    try:
        pids = [p for p in os.listdir("/proc") if p.isdigit()]
    except OSError:
        return None
    for pid in pids:
        try:
            if os.stat(f"/proc/{pid}").st_uid != uid:
                continue
            with open(f"/proc/{pid}/environ", "rb") as f:
                entries = f.read().split(b"\0")
        except OSError:
            continue
        env: dict[str, str] = {}
        for entry in entries:
            key, sep, value = entry.partition(b"=")
            if sep:
                env[key.decode("utf-8", errors="replace")] = \
                    value.decode("utf-8", errors="replace")
        if not (env.get("DISPLAY") or env.get("WAYLAND_DISPLAY")):
            continue
        if not env.get("XDG_RUNTIME_DIR"):
            continue
        picked = {k: env[k] for k in _DESKTOP_ENV_KEYS
                  if env.get(k) and "\n" not in env[k] and "\r" not in env[k]}
        score = len(picked)
        if score > best_score:
            best, best_score = picked, score
    return best


def _user_has_proc(uid: int, needle: bytes) -> bool:
    """指定 UID のプロセスの cmdline に needle を含むものがあるか。"""
    try:
        pids = [p for p in os.listdir("/proc") if p.isdigit()]
    except OSError:
        return False
    for pid in pids:
        try:
            if os.stat(f"/proc/{pid}").st_uid != uid:
                continue
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                if needle in f.read():
                    return True
        except OSError:
            continue
    return False


def _desktop_kind(uid: int, session_env: dict[str, str] | None) -> str:
    """「最小化で起動する」をどの仕組みで実現するか (kde / gnome / 空) を返す。"""
    desktop = " ".join(
        (session_env or {}).get(k, "")
        for k in ("XDG_CURRENT_DESKTOP", "DESKTOP_SESSION", "XDG_SESSION_DESKTOP"))
    upper = desktop.upper()
    if "KDE" in upper or _user_has_proc(uid, b"/kwin_") or _user_has_proc(uid, b"kwin_wayland"):
        return "kde"
    if "GNOME" in upper or "UBUNTU" in upper or _user_has_proc(uid, b"gnome-shell"):
        return "gnome"
    return ""


# --- OpenCode Desktop: 最小化で起動する ---
# アプリ側に最小化起動のオプションは無いため、デスクトップ環境ごとに
# ウィンドウ側の仕組みで「起動時に最小化」を実現する。
# - KDE Plasma: KWin ウィンドウルール (~/.config/kwinrulesrc) に
#   OpenCode のウィンドウ (wmclass: ai.opencode.desktop) の最小化ルールを置く
#   (cachy-UI と同じ方式。minimizerule=3 は新規ウィンドウの初回マッピング時だけ
#   適用され、既存ウィンドウには影響せず、起動後はタスクバーから復元できる)。
# - GNOME (Debian の既定デスクトップ): KWin ルールに相当する仕組みが無いため、最小化用の
#   GNOME Shell 拡張機能をログイン時に有効化し、新しく作られる OpenCode の
#   ウィンドウ (wm_class / アプリ ID / タイトルで判定) を最小化する。
OPENCODE_DESKTOP_MINIMIZE_RULE_ID = str(
    uuid.uuid5(uuid.NAMESPACE_URL, "debianui:opencode-desktop-minimized-start"))
OPENCODE_DESKTOP_WMCLASS = "ai.opencode.desktop"
GNOME_MINIMIZE_EXT_UUID = "debianui-opencode-minimize@debianui.local"

_OPENCODE_MINIMIZE_EXT_JS = """import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import GLib from 'gi://GLib';

const OPENCODE_WM_CLASS = 'ai.opencode.desktop';

function isOpenCodeWindow(win) {
    try {
        const wmClass = win.get_wm_class ? win.get_wm_class() : null;
        if (wmClass && wmClass === OPENCODE_WM_CLASS)
            return true;
    } catch (e) {}
    try {
        const appId = win.get_gtk_app_id ? win.get_gtk_app_id() : null;
        if (appId && appId === OPENCODE_WM_CLASS)
            return true;
    } catch (e) {}
    try {
        const title = win.get_title ? win.get_title() : '';
        if (title && title.includes('OpenCode'))
            return true;
    } catch (e) {}
    return false;
}

export default class DebianuiOpencodeMinimizeExtension extends Extension {
    enable() {
        this._handler = global.display.connect('window-created', (_display, win) => {
            this._scheduleMinimize(win);
        });
    }

    _scheduleMinimize(win) {
        // ウィンドウがマップされる前に最小化すると効かない場合があるため少し待つ。
        GLib.timeout_add(GLib.PRIORITY_DEFAULT, 300, () => {
            try {
                if (isOpenCodeWindow(win) && !win.minimized)
                    win.minimize();
            } catch (e) {}
            return GLib.SOURCE_REMOVE;
        });
    }

    disable() {
        if (this._handler) {
            global.display.disconnect(this._handler);
            this._handler = null;
        }
    }
}
"""


def _parse_kconfig_sections(config_path: str) -> dict[tuple, dict[str, str]]:
    """KConfig ファイルを {セクションのグループ列: {キー(小文字): 値}} として読む。"""
    sections: dict[tuple, dict[str, str]] = {}
    current: tuple | None = None
    try:
        with open(config_path, encoding="utf-8", errors="replace") as f:
            lines = f.read().splitlines()
    except OSError:
        return sections
    for raw in lines:
        line = raw.strip()
        if line.startswith("[") and line.endswith("]"):
            current = tuple(line[1:-1].split("]["))
            sections.setdefault(current, {})
            continue
        if current is None or "=" not in line:
            continue
        key, _, value = line.partition("=")
        sections[current][key.strip().lower()] = value.strip()
    return sections


def _opencode_minimize_rule_lines() -> list[str]:
    return [
        f"[{OPENCODE_DESKTOP_MINIMIZE_RULE_ID}]",
        "Description=debian-UI: OpenCode Desktop minimized on start",
        "Enabled=true",
        f"wmclass={OPENCODE_DESKTOP_WMCLASS}",
        "wmclassmatch=2",
        "wmclasscomplete=false",
        "minimize=true",
        "minimizerule=3",
    ]


def _opencode_minimize_state(kwinrulesrc_path: str | None = None) -> dict:
    """「最小化で起動する」の現在の設定 (当該 KWin ウィンドウルールの有無) を返す。"""
    if kwinrulesrc_path is None:
        _username, home, _shell = get_primary_user()
        kwinrulesrc_path = os.path.join(home, ".config", "kwinrulesrc")
    sections = _parse_kconfig_sections(kwinrulesrc_path)
    rule = sections.get((OPENCODE_DESKTOP_MINIMIZE_RULE_ID,), {})
    order = [x.strip() for x in
             sections.get(("General",), {}).get("order", "").split(",") if x.strip()]
    rule_enabled = rule.get("enabled", "true").strip().lower() not in ("false", "0", "no", "off")
    minimize = rule.get("minimize", "").strip().lower() in ("true", "1", "on", "yes")
    enabled = (bool(rule) and OPENCODE_DESKTOP_MINIMIZE_RULE_ID in order
               and rule_enabled and minimize)
    detail = ("次に起動するウィンドウから最小化して起動します" if enabled
              else "通常どおり前面に表示して起動します")
    return {"enabled": enabled, "detail": detail,
            "backend": "kde", "kwinrulesrc": kwinrulesrc_path}


def _split_kconfig_blocks(text: str) -> list[tuple[str | None, list[str]]]:
    """設定テキストをセクション単位のブロックに分ける (ヘッダー前は名前なしブロック)。"""
    blocks: list[tuple[str | None, list[str]]] = [(None, [])]
    for raw in text.splitlines():
        stripped = raw.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            blocks.append((stripped[1:-1], [raw]))
        else:
            blocks[-1][1].append(raw)
    return blocks


def _join_kconfig_blocks(blocks: list[tuple[str | None, list[str]]]) -> str:
    chunks = ["\n".join(lines).strip("\n") for _name, lines in blocks]
    chunks = [c for c in chunks if c.strip()]
    return "\n\n".join(chunks) + "\n" if chunks else ""


def _opencode_minimize_text(text: str, enabled: bool) -> str:
    """kwinrulesrc テキストに当該ルールを追加 (有効化) / 削除 (無効化) する。"""
    rule_id = OPENCODE_DESKTOP_MINIMIZE_RULE_ID
    blocks = _split_kconfig_blocks(text)
    if enabled:
        found = False
        for name, lines in blocks:
            if name == rule_id:
                lines[:] = _opencode_minimize_rule_lines()
                found = True
        if not found:
            blocks.append((rule_id, _opencode_minimize_rule_lines()))
    else:
        blocks = [(name, lines) for name, lines in blocks if name != rule_id]
    # [General] Order への登録/解除
    general = next((lines for name, lines in blocks if name == "General"), None)
    order: list[str] = []
    order_idx = None
    if general is not None:
        for idx, raw in enumerate(general):
            if "=" in raw and raw.partition("=")[0].strip().lower() == "order":
                order_idx = idx
                order = [x.strip() for x in raw.partition("=")[2].split(",") if x.strip()]
                break
    if enabled and rule_id not in order:
        order.append(rule_id)
    if not enabled:
        order = [x for x in order if x != rule_id]
    if general is None and enabled:
        general = ["[General]"]
        blocks.insert(1 if blocks and blocks[0][0] is None else 0, ("General", general))
        order_idx = None
    if general is not None:
        if order:
            line = f"Order={','.join(order)}"
            if order_idx is not None:
                general[order_idx] = line
            else:
                general.append(line)
        elif order_idx is not None:
            del general[order_idx]
    if not enabled:
        # [General] だけが残る場合はファイルを空にする (呼び出し側で削除する)
        named = [(n, l) for n, l in blocks if n is not None and any(
            "=" in x and not x.strip().startswith("[") for x in l)]
        if not named:
            return ""
    return _join_kconfig_blocks(blocks)


def _write_opencode_minimize_rule(username: str, enabled: bool,
                                  kwinrulesrc_path: str | None = None) -> None:
    """kwinrulesrc に当該ルールを書き込む (原子的に置換し、所有者はプライマリユーザーに戻す)。"""
    if kwinrulesrc_path is None:
        _username, home, _shell = get_primary_user()
        kwinrulesrc_path = os.path.join(home, ".config", "kwinrulesrc")
    try:
        with open(kwinrulesrc_path, encoding="utf-8", errors="replace") as f:
            text = f.read()
        mode = os.stat(kwinrulesrc_path).st_mode & 0o7777
    except OSError:
        text, mode = "", 0o644
    new_text = _opencode_minimize_text(text, enabled)
    if not new_text.strip():
        try:
            os.unlink(kwinrulesrc_path)
        except FileNotFoundError:
            pass
        return
    directory = os.path.dirname(kwinrulesrc_path) or "."
    os.makedirs(directory, exist_ok=True)
    fd, tmp_path = tempfile.mkstemp(dir=directory, prefix=".kwinrulesrc-", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(new_text)
        os.chmod(tmp_path, mode)
        _chown_user(tmp_path, username)
        os.replace(tmp_path, kwinrulesrc_path)
    except BaseException:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
        raise


async def _reconfigure_kwin() -> dict:
    """プライマリユーザーのセッションに KWin の再設定を通知する (best effort)。"""
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"returncode": -1, "stdout": "", "stderr": f"user not found: {username}"}
    qdbus = shutil.which("qdbus6") or shutil.which("qdbus")
    if not qdbus:
        return {"returncode": -1, "stdout": "", "stderr": "qdbus6 / qdbus が見つかりません"}
    runtime = f"/run/user/{uid}"
    env_prefix = (
        f"env HOME={shlex.quote(home)} XDG_RUNTIME_DIR={shlex.quote(runtime)} "
        f"DBUS_SESSION_BUS_ADDRESS={shlex.quote('unix:path=' + runtime + '/bus')} "
    )
    return await run_cmd(
        _as_user_cmd(username, f"{env_prefix}{shlex.quote(qdbus)} org.kde.KWin /KWin reconfigure"),
        timeout=10,
    )


def _gnome_shell_versions() -> list[str]:
    """実行中の GNOME Shell のメジャーバージョンを返す (拡張機能 metadata 用)。"""
    try:
        r = subprocess.run(
            ["gnome-shell", "--version"], capture_output=True, text=True, timeout=5,
        )
        m = re.search(r"(\d+)\.", r.stdout or "")
        if m:
            return [m.group(1)]
    except (OSError, subprocess.SubprocessError):
        pass
    return [str(v) for v in range(43, 55)]


def _gnome_minimize_ext_dir(home: str) -> Path:
    return (Path(home) / ".local" / "share" / "gnome-shell" / "extensions"
            / GNOME_MINIMIZE_EXT_UUID)


def _write_gnome_minimize_extension(username: str, home: str) -> Path:
    """最小化用 GNOME Shell 拡張機能をユーザーの拡張機能置き場に置く (同期処理)。"""
    ext_dir = _gnome_minimize_ext_dir(home)
    ext_dir.mkdir(parents=True, exist_ok=True)
    metadata = {
        "name": "debian-UI: OpenCode Desktop minimized on start",
        "description": "Minimize OpenCode Desktop windows when they are created.",
        "uuid": GNOME_MINIMIZE_EXT_UUID,
        "shell-version": _gnome_shell_versions(),
        "version": 1,
    }
    for name, content in (
        ("metadata.json", json.dumps(metadata, ensure_ascii=False, indent=2) + "\n"),
        ("extension.js", _OPENCODE_MINIMIZE_EXT_JS),
    ):
        target = ext_dir / name
        target.write_text(content, encoding="utf-8")
        os.chmod(target, 0o644)
        _chown_user(str(target), username)
    _chown_user(str(ext_dir), username)
    parent = ext_dir.parent
    while parent != Path(home) and str(parent).startswith(home):
        _chown_user(str(parent), username)
        parent = parent.parent
    return ext_dir


def _gnome_user_cmd(username: str, home: str, uid: int, cmd: str) -> str:
    """ログイン中の GNOME セッションに対してユーザーとして実行するコマンドを作る。"""
    runtime = f"/run/user/{uid}"
    env_prefix = (
        f"env HOME={shlex.quote(home)} XDG_RUNTIME_DIR={shlex.quote(runtime)} "
        f"DBUS_SESSION_BUS_ADDRESS={shlex.quote('unix:path=' + runtime + '/bus')} "
    )
    return _as_user_cmd(username, env_prefix + cmd)


def _gnome_minimize_state_sync(username: str, home: str, uid: int) -> dict:
    """GNOME 拡張機能の有効状態を返す (同期処理)。"""
    enabled = False
    try:
        r = subprocess.run(
            _gnome_user_cmd(username, home, uid,
                            "gsettings get org.gnome.shell enabled-extensions"),
            shell=True, capture_output=True, text=True, timeout=10,
        )
        enabled = GNOME_MINIMIZE_EXT_UUID in (r.stdout or "")
    except (OSError, subprocess.SubprocessError):
        enabled = False
    detail = ("次に起動するウィンドウから最小化して起動します" if enabled
              else "通常どおり前面に表示して起動します")
    return {"enabled": enabled, "detail": detail, "backend": "gnome",
            "extension": GNOME_MINIMIZE_EXT_UUID}


def _gnome_enabled_extensions(username: str, home: str, uid: int) -> list[str]:
    """org.gnome.shell enabled-extensions の一覧を返す (同期処理)。"""
    try:
        r = subprocess.run(
            _gnome_user_cmd(username, home, uid,
                            "gsettings get org.gnome.shell enabled-extensions"),
            shell=True, capture_output=True, text=True, timeout=10,
        )
        import ast
        text = (r.stdout or "").strip()
        if text.startswith("@as "):
            text = text[4:].strip()
        value = ast.literal_eval(text or "[]")
        if isinstance(value, list):
            return [str(v) for v in value]
    except Exception:
        pass
    return []


def _gnome_ext_live(username: str, home: str, uid: int) -> bool:
    """拡張機能が実行中の GNOME Shell に認識されて有効か (同期処理)。

    新しく置いたローカル拡張機能は実行中のシェルに認識されない場合があり
    (再ログインで認識される)、その場合は False になる。
    """
    try:
        r = subprocess.run(
            _gnome_user_cmd(username, home, uid,
                            "gnome-extensions list --enabled"),
            shell=True, capture_output=True, text=True, timeout=10,
        )
        return GNOME_MINIMIZE_EXT_UUID in (r.stdout or "")
    except (OSError, subprocess.SubprocessError):
        return False


def _set_gnome_minimize(username: str, home: str, uid: int, enabled: bool) -> bool:
    """GNOME 拡張機能を有効/無効にする (同期処理)。成功したかを返す。

    有効化は enabled-extensions 設定への登録で行う (次回ログインから確実に
    読み込まれる)。実行中のシェルに認識される場合は即時有効化も試みるが、
    新規配置の拡張機能は認識されず失敗し得るため、その成否は成功判定に含めない。
    """
    if enabled:
        _write_gnome_minimize_extension(username, home)
    current = _gnome_enabled_extensions(username, home, uid)
    if enabled and GNOME_MINIMIZE_EXT_UUID not in current:
        current.append(GNOME_MINIMIZE_EXT_UUID)
    if not enabled:
        current = [u for u in current if u != GNOME_MINIMIZE_EXT_UUID]
    value = "[" + ", ".join(f"'{u}'" for u in current) + "]"
    r = subprocess.run(
        _gnome_user_cmd(username, home, uid,
                        f"gsettings set org.gnome.shell enabled-extensions {shlex.quote(value)}"),
        shell=True, capture_output=True, text=True, timeout=15,
    )
    if r.returncode != 0:
        return False
    # 即時反映できる環境ではそのまま読み込ませる (best effort)。
    live_cmd = ("gnome-extensions enable " if enabled else "gnome-extensions disable ") \
        + shlex.quote(GNOME_MINIMIZE_EXT_UUID)
    subprocess.run(
        _gnome_user_cmd(username, home, uid, live_cmd),
        shell=True, capture_output=True, text=True, timeout=15,
    )
    return True


def _opencode_minimize_state_any() -> dict:
    """デスクトップ環境に応じた「最小化で起動する」の状態を返す。"""
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        uid = -1
    if username == "root" or uid < 1000:
        return {"enabled": False,
                "detail": "ログインユーザーを特定できませんでした",
                "backend": ""}
    session_env = _detect_desktop_session(uid)
    kind = _desktop_kind(uid, session_env)
    if kind == "kde":
        return _opencode_minimize_state()
    if kind == "gnome":
        return _gnome_minimize_state_sync(username, home, uid)
    return {"enabled": False,
            "detail": ("デスクトップセッション (GNOME / KDE) が見つかりませんでした。"
                       "デスクトップにログインしてから再度お試しください。"),
            "backend": ""}


@app.get("/api/opencode-desktop/minimize-start")
async def opencode_desktop_minimize_start_status():
    """「最小化で起動する」の現在の設定を返す。"""
    return await asyncio.to_thread(_opencode_minimize_state_any)


@app.post("/api/opencode-desktop/minimize-start")
async def opencode_desktop_minimize_start_set(req: Request):
    """「最小化で起動する」を有効/無効にする (KDE: KWin ルール / GNOME: Shell 拡張)。"""
    data = await _get_json(req)
    if "enabled" not in data:
        return {"success": False, "message": "enabled を指定してください。",
                **_opencode_minimize_state_any()}
    enabled = _as_bool(data.get("enabled"))
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"success": False, "message": f"ユーザー {username} が見つかりません。",
                **_opencode_minimize_state_any()}
    if username == "root" or uid < 1000:
        return {"success": False,
                "message": "ログインユーザーを特定できませんでした。"
                           "root ではデスクトップの設定をしないため中止します。",
                **_opencode_minimize_state_any()}
    session_env = _detect_desktop_session(uid)
    kind = _desktop_kind(uid, session_env)
    if not kind:
        return {"success": False,
                "message": "デスクトップセッション (GNOME / KDE) が見つかりませんでした。"
                           "デスクトップにログインしてから再度お試しください。",
                **_opencode_minimize_state_any()}
    reconfig_note = ""
    try:
        if kind == "kde":
            await asyncio.to_thread(_write_opencode_minimize_rule, username, enabled)
            reconfig = await _reconfigure_kwin()
            if reconfig["returncode"] != 0:
                reconfig_note = " KWin への即時反映はできませんでした。再ログイン後に反映されます。"
        else:
            ok = await asyncio.to_thread(_set_gnome_minimize, username, home, uid, enabled)
            if not ok and enabled:
                return {"success": False,
                        "message": "GNOME Shell 拡張機能の有効化に失敗しました。"
                                   "再ログイン後に再度お試しください。",
                        **_opencode_minimize_state_any()}
    except OSError as e:
        return {"success": False, "message": f"設定の書き込みに失敗しました: {e}",
                **_opencode_minimize_state_any()}
    state = _opencode_minimize_state_any()
    if state["enabled"] != enabled:
        return {"success": False,
                "message": "設定できませんでした (書き込み後の状態が一致していません)。"
                           + ("反映には再ログインが必要な場合があります。" if kind == "gnome" else ""),
                **state}
    message = ("「最小化で起動する」を有効にしました"
               " (次に起動するウィンドウから最小化して起動します)。" if enabled
               else "「最小化で起動する」を無効にしました"
                    " (通常どおり前面に表示して起動します)。")
    if kind == "gnome" and enabled:
        live = await asyncio.to_thread(_gnome_ext_live, username, home, uid)
        if not live:
            message += (" 初回は再ログイン後に反映されます"
                        " (次回ログイン以降に有効になります)。")
    return {"success": True, "message": message + reconfig_note, **state}


@app.post("/api/opencode-desktop/headless-script")
async def opencode_headless_script():
    """ヘッドレスブラウザの設定スクリプトを /tmp/opencode へ配置する。

    バックエンド(root)がリポジトリのファイルを読み、実行ユーザーの所有物として置く。
    """
    username, _home, _shell = get_primary_user()
    src = os.path.join(os.path.dirname(os.path.abspath(__file__)), "headless_browser.py")
    dest_dir = "/tmp/opencode"
    dest = os.path.join(dest_dir, "headless_browser.py")
    try:
        with open(src, "r", encoding="utf-8") as f:
            content = f.read()
        os.makedirs(dest_dir, exist_ok=True)
        with open(dest, "w", encoding="utf-8") as f:
            f.write(content)
        pw = pwd.getpwnam(username)
        os.chown(dest, pw.pw_uid, pw.pw_gid)
        os.chmod(dest, 0o644)
    except (OSError, KeyError) as e:
        return {"success": False, "message": f"設定スクリプトを配置できませんでした: {e}"}
    return {"success": True, "path": dest}


# --- OpenCode Desktop: noVNC同時表示 / リモート操作: VNCで接続 (VNC サーバー) ---
# 同じ VNC サーバー (127.0.0.1:5910) を両方から共用する。ブラウザへの中継は
# websockify プロセスを立てず debian-UI (3355) が同一オリジンで WebSocket<->TCP
# を中継するため、新しい公開ポートは作らない。
# VNC サーバーの方式はデスクトップセッションに合わせて自動選択する:
# - Wayland + TigerVNC w0vncserver がある環境 (cachy-UI と同じ方式):
#   xdg-desktop-portal (ScreenCast/RemoteDesktop) + PipeWire 経由で実画面を取得。
#   初回のみ Portal の画面共有許可ダイアログが出るが、RememberDisplayChoice=Always
#   で restore token が保存され、2回目以降は再起動後もダイアログなしで接続できる
#   (token 形式の不一致対策は後述の同期処理で行う)。
# - Wayland + GNOME リモートデスクトップの VNC (grdctl vnc 対応ビルドのみ。
#   Ubuntu の標準パッケージは VNC 無効ビルドのため基本的に使われない):
#   パスワード認証を設定すれば Portal の許可ダイアログ自体が出ない。
# - Wayland + 同梱ポータルブリッジ (portalvnc.py、既定で使われる方式):
#   w0vncserver が Debian/Ubuntu パッケージに無いため、ポータル経由の画面取得と
#   RFB 配信を行う自前のブリッジを使う。persist_mode + restore token を保存する
#   ため、初回の画面共有許可後は再起動後もダイアログなしで接続できる。
# - Wayland + KRfb (apt で導入可、portal 経由、上記が使えない場合の予備):
#   persist_mode + restore token を保存するため、初回の画面共有許可後は
#   再起動後もダイアログなしで接続できる (unattended パスワード必須)。
# - X11 + TigerVNC x0vncserver / x0tigervncserver (Debian の
#   tigervnc-scraping-server): Portal を使わないため初回認証も不要。
# VNC パスワードは自動生成し 0600 でサーバー側に保存するため、毎回の入力も不要。
OPENCODE_NOVNC_PREFIX = "/novnc-desktop"
DESKTOP_NOVNC_VNC_PORT = int(os.environ.get("DESKTOP_NOVNC_PORT", "5910"))
DESKTOP_NOVNC_TIGER_UNIT = "debianui-novnc.service"
DESKTOP_NOVNC_KRFB_UNIT = "debianui-krfb.service"
DESKTOP_NOVNC_GRD_UNIT = "gnome-remote-desktop.service"


def _desktop_novnc_asset_dir() -> Path:
    """同梱 noVNC 資産のディレクトリを解決する (旧配置先も許容)。"""
    for candidate in (
        BASE_DIR / "vmmanager" / "novnc",
        VMMANAGER_DIR / "novnc",
        Path("/usr/share/novnc"),
    ):
        if (candidate / "vnc.html").is_file():
            return candidate
    return BASE_DIR / "vmmanager" / "novnc"


def _desktop_novnc_config_dir(home: str) -> Path:
    return Path(home) / ".config" / "debianui-novnc"


def _write_private_file(path: Path, data: bytes, username: str) -> None:
    """0600 で書き込み、所有者をプライマリユーザーに戻す。"""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)
    os.chmod(path, 0o600)
    _chown_user(str(path), username)


def _ensure_desktop_novnc_password(username: str, home: str) -> tuple[str, bool]:
    """VNC パスワード平文を用意して (平文, 再生成したか) を返す (同期処理)。

    平文は同一オリジンのページ (noVNC) へフラグメント経由で渡すために 0600 で
    保持する。方式ごとの保存形式 (TigerVNC の vncpasswd / KRfb の obscured /
    GNOME の VNC パスワード) への変換は方式側で行う。
    """
    config_dir = _desktop_novnc_config_dir(home)
    config_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(config_dir, 0o700)
    _chown_user(str(config_dir), username)
    plain_path = config_dir / "vnc-password"
    password = ""
    if plain_path.is_file():
        password = plain_path.read_text(encoding="utf-8", errors="replace").strip()
    regenerated = not password
    if regenerated:
        alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        password = "".join(secrets.choice(alphabet) for _ in range(16))
        _write_private_file(plain_path, (password + "\n").encode(), username)
    return password, regenerated


def _read_desktop_novnc_password(home: str) -> str:
    """保存済み VNC パスワード平文を読む (無ければ空文字列)。"""
    plain_path = _desktop_novnc_config_dir(home) / "vnc-password"
    try:
        return plain_path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""


def _tiger_vnc_binary(wayland: bool) -> tuple[str | None, str]:
    """TigerVNC の実画面配信サーバー (パス, 名前) を探す。"""
    names = ("w0vncserver", "w0tigervncserver") if wayland else (
        "x0vncserver", "x0tigervncserver")
    for name in names:
        found = shutil.which(name)
        if found:
            return found, name
        for prefix in ("/usr/bin", "/usr/sbin"):
            candidate = f"{prefix}/{name}"
            if os.path.isfile(candidate):
                return candidate, name
    return None, names[0]


def _tiger_password_tool() -> str | None:
    """vncpasswd (Debian では tigervncpasswd) のパスを返す。"""
    for name in ("vncpasswd", "tigervncpasswd"):
        found = shutil.which(name)
        if found:
            return found
        for prefix in ("/usr/bin", "/usr/sbin"):
            candidate = f"{prefix}/{name}"
            if os.path.isfile(candidate):
                return candidate
    return None


def _ensure_tiger_vncpasswd(password: str, password_regenerated: bool,
                            username: str, home: str) -> str:
    """TigerVNC 用の vncpasswd 形式ファイルを用意してパスを返す (同期処理)。"""
    passwd_path = _desktop_novnc_config_dir(home) / "vncpasswd"
    if not (password_regenerated or not passwd_path.is_file()
            or passwd_path.stat().st_size == 0):
        return str(passwd_path)
    tool = _tiger_password_tool()
    if not tool:
        raise OSError("vncpasswd (tigervncpasswd) が見つかりません。"
                      "tigervnc-tools を導入してください。")
    proc = subprocess.run(
        [tool, "-f"], input=(password + "\n").encode("utf-8"),
        capture_output=True, timeout=10,
    )
    if proc.returncode != 0 or not proc.stdout:
        detail = (proc.stderr or b"").decode("utf-8", errors="replace").strip()
        raise OSError(f"vncpasswd によるパスワードファイル生成に失敗しました: {detail}")
    _write_private_file(passwd_path, proc.stdout, username)
    return str(passwd_path)


def _desktop_novnc_port_listening(port: int) -> bool:
    """VNC ポートが待受しているか (接続してすぐ閉じる。認証は行わない)。"""
    import socket
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1):
            return True
    except OSError:
        return False


async def _desktop_novnc_password_payload() -> dict:
    """noVNC へ自動入力するための VNC パスワードを返す共通処理。

    OpenCode パスワード表示と同様に debian-UI (Tailscale 内 HTTPS) からのみ
    アクセスできる前提。パスワード自体は URL には載せず、ページ側が
    フラグメント (#password=...) 経由で noVNC に渡す。
    """
    _username, home, _shell = get_primary_user()
    password = await asyncio.to_thread(_read_desktop_novnc_password, home)
    if not password:
        return {"success": False, "message": "VNCパスワードがまだありません。「noVNC同時表示」または「VNCで接続」を押して準備してください。"}
    return {"success": True, "password": password}


@app.get("/api/opencode-desktop/novnc-password")
async def opencode_desktop_novnc_password():
    """分割ページ (noVNC同時表示) 用の VNC パスワード取得エンドポイント。"""
    return await _desktop_novnc_password_payload()


@app.get("/api/remotedesktop/novnc-password")
async def remotedesktop_novnc_password():
    """「リモート操作」タブの「VNCで接続」カード用の VNC パスワード取得エンドポイント。

    VNC サーバーとパスワードは OpenCode の noVNC同時表示と共用する。
    """
    return await _desktop_novnc_password_payload()


# TigerVNC 1.16.2 の w0vncserver は restore token を UUID 形式でしか読めない
# (uuid_parse に失敗すると "Invalid restore token, not a valid UUID string" で
# 捨てる) が、xdg-desktop-portal 1.22 は 22 文字の base64url token を返す。
# その結果、再起動のたびに restore が効かず画面共有の許可ダイアログが毎回出る。
# 対策として、base64url token を UUID 形式に変換した別名キー (同じ restore_data)
# を portal の PermissionStore にも複製し、~/.local/state/tigervnc/restoretoken
# には UUID 形式の方を書く。portal は restore_token の文字列で検索するので、
# UUID 形式でも保存済みの許可 (restore_data) が見つかり、ダイアログが出ない。
# PermissionStore への接続はログインユーザーのセッションバスに対して行う
# (debian-UI は root で動作するため、そのままでは接続できない)。
def _desktop_novnc_restore_token_uuid(token: str) -> str:
    """base64url の restore token を TigerVNC が読める UUID 文字列へ変換する。"""
    import base64
    import binascii

    token = token.strip()
    if not token:
        return token
    try:
        uuid.UUID(token)
        return token
    except ValueError:
        pass
    try:
        raw = base64.urlsafe_b64decode(token + "=" * (-len(token) % 4))
        if len(raw) == 16:
            return str(uuid.UUID(bytes=raw))
    except (binascii.Error, ValueError):
        pass
    return token


def _gdbus_session_call_as_user(username: str, uid: int, home: str,
                                args: list[str]) -> "subprocess.CompletedProcess":
    """ログインユーザーのセッションバスへ gdbus で接続する (同期処理)。

    debian-UI は root で動作するため、そのまま --session を叩いてもユーザー
    セッションのバスには接続できない (PermissionStore へ届かず、restore token
    の複製が静かに失敗して再起動後も毎回画面共有の許可ダイアログが出る)。
    そのためプライマリユーザーとして実行し、DBUS_SESSION_BUS_ADDRESS /
    XDG_RUNTIME_DIR / HOME をそのセッションのものにする。
    """
    runtime = f"/run/user/{uid}"
    env_args = [
        f"XDG_RUNTIME_DIR={runtime}",
        f"DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus",
        f"HOME={home}",
    ]
    cmd = ("env " + " ".join(shlex.quote(a) for a in env_args)
           + " gdbus " + " ".join(shlex.quote(a) for a in args))
    if IS_ROOT or os.getuid() != uid:
        cmd = _as_user_cmd(username, cmd)
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=10)


def _desktop_novnc_clone_portal_perm(raw_token: str, uuid_token: str) -> bool:
    """portal の PermissionStore に restore_token の別名キーを作る (同期処理)。

    raw_token の権限と restore_data を uuid_token のキーへ複製する。
    uuid_token のキーが既にある場合も raw_token 側の restore_data で上書きする
    (ユーザーが再度許可して restore_data が新しくなったときのため)。
    """
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return False

    perm_dest = "org.freedesktop.impl.portal.PermissionStore"
    perm_obj = "/org/freedesktop/impl/portal/PermissionStore"
    perm_iface = "org.freedesktop.impl.portal.PermissionStore"

    def _redact(text: str) -> str:
        return text.replace(raw_token, "<token>").replace(uuid_token, "<token>")

    # gdbus call の引数は各パラメーターを個別に渡す (introspection のシグネチャで
    # 解釈される)。型シグネチャ "(sbsas)" 等を最初の引数として渡すと、それ自体が
    # 第1パラメーターとして解釈されて型不一致で失敗するため、渡さないこと。
    def call(method: str, *args: str) -> bool:
        r = _gdbus_session_call_as_user(username, uid, home, [
            "call", "--session", "--dest", perm_dest,
            "--object-path", perm_obj, "--method", f"{perm_iface}.{method}",
            *args])
        if r.returncode != 0:
            detail = (r.stderr or r.stdout or "").strip().splitlines()
            logging.warning(
                "noVNC restore token: PermissionStore %s に失敗しました (rc=%s): %s",
                method, r.returncode,
                _redact(detail[0])[:200] if detail else "(no output)")
            return False
        return True

    try:
        look = _gdbus_session_call_as_user(username, uid, home, [
            "call", "--session", "--dest", perm_dest,
            "--object-path", perm_obj,
            "--method", f"{perm_iface}.Lookup", "remote-desktop", raw_token])
        if look.returncode != 0:
            detail = (look.stderr or look.stdout or "").strip().splitlines()
            logging.warning(
                "noVNC restore token: PermissionStore Lookup に失敗しました (rc=%s): %s",
                look.returncode,
                _redact(detail[0])[:200] if detail else "(no output)")
            return False
        out = look.stdout.strip()
        sep = out.find(", <(")
        if sep < 0:
            return False
        m = re.search(r"^\('([^']*)', uint32 (\d+), <\[(.*)\]>\)>\)$",
                      out[sep + 3:], re.S)
        if not m:
            return False
        payload = bytes(int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]{2})", m.group(3)))
        # Lookup の permission はアプリ '': ['yes'] のみ (w0vncserver は非サンド
        # ボックスなので app_id は空文字列)。
        if not call("SetPermission", "remote-desktop", "true",
                    uuid_token, "''", "['yes']"):
            return False
        # variant ("v") 型の引数は "<(... )>" 形式で渡す必要があり、内側の
        # ay (byte 配列) は "[byte 0x.., ...]" と [...] で囲む (末尾カンマなし)。
        gv = f"<('{m.group(1)}', uint32 {m.group(2)}, <[" + ", ".join(
            f"byte 0x{b:02x}" for b in payload) + "]>)>"
        return call("SetValue", "remote-desktop", "true", uuid_token, gv)
    except Exception as e:
        logging.warning(
            "noVNC restore token: PermissionStore への複製で例外が発生しました: %s",
            _redact(str(e))[:200])
        return False


def _sync_desktop_novnc_restore_token(home: str) -> str | None:
    """~/.local/state/tigervnc/restoretoken を UUID 形式へ揃える (同期処理)。

    - ファイルが base64url 形式なら、portal の PermissionStore に UUID 形式の
      別名キー (同じ restore_data) を複製し、ファイルを UUID 形式へ書き換える。
    - 既に UUID 形式なら何もしない。
    """
    token_path = Path(home) / ".local" / "state" / "tigervnc" / "restoretoken"
    try:
        raw = token_path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return None
    uuid_token = _desktop_novnc_restore_token_uuid(raw)
    if uuid_token == raw:
        return None
    if not _desktop_novnc_clone_portal_perm(raw, uuid_token):
        logging.warning(
            "noVNC restore token: PermissionStore への別名キー複製に失敗したため"
            "変換を中止しました (次回接続時に画面共有の許可ダイアログが表示される場合があります)")
        return None
    try:
        token_path.write_text(uuid_token + "\n", encoding="utf-8")
        os.chmod(token_path, 0o600)
        _chown_user(str(token_path), get_primary_user()[0])
    except OSError:
        return None
    return uuid_token


def _grd_vnc_supported(username: str, home: str, uid: int) -> bool:
    """gnome-remote-desktop が VNC 対応ビルドか (grdctl に vnc があるか)。"""
    if not shutil.which("grdctl"):
        return False
    try:
        r = subprocess.run(
            _gnome_user_cmd(username, home, uid, "grdctl --help"),
            shell=True, capture_output=True, text=True, timeout=10,
        )
        return "set-password" in (r.stdout or "") and "vnc" in (r.stdout or "").lower()
    except (OSError, subprocess.SubprocessError):
        return False


def _krfb_obscure(text: str) -> str:
    """KRfb が設定ファイルにパスワードを書くときの難読化 (KStringHandler::obscure)。

    復号 (読む側) も同じ関数を通すため、暗号化と復号は同一変換になる。
    """
    return "".join(ch if ord(ch) <= 0x21 else chr(0x1001F - ord(ch)) for ch in text)


def _write_krfb_config(username: str, home: str, password: str, port: int) -> Path:
    """KRfb の unattended 設定 (~/.config/krfbrc) を書く (同期処理)。

    - noWallet: KWallet を使わず設定ファイルに難読化パスワードを保存する
    - allowUnattendedAccess: パスワード一致で確認なし接続を許可する
    - allowDesktopControl: 起動時に自動で共有を開始する (MainWindow が参照)
    - preferredFrameBufferPlugin=pw: Wayland では PipeWire (portal) を使う
    - 本人以外の既存設定は保持する。
    """
    config_path = Path(home) / ".config" / "krfbrc"
    obscure = _krfb_obscure(password)
    wanted: dict[str, dict[str, str]] = {
        "MainWindow": {"startMinimized": "true"},
        "TCP": {
            "useDefaultPort": "false",
            "port": str(port),
            "listenIPv6": "false",
            "publishService": "false",
        },
        "Security": {
            "noWallet": "true",
            "allowUnattendedAccess": "true",
            "allowDesktopControl": "true",
            "unattendedPassword": obscure,
            "desktopPassword": obscure,
        },
        "FrameBuffer": {"preferredFrameBufferPlugin": "pw"},
    }
    try:
        text = config_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        text = ""
    blocks = _split_kconfig_blocks(text)
    for section, entries in wanted.items():
        block = next((lines for name, lines in blocks if name == section), None)
        if block is None:
            block = [f"[{section}]"]
            blocks.append((section, block))
        for key, value in entries.items():
            line = f"{key}={value}"
            replaced = False
            for idx, raw in enumerate(block):
                if "=" in raw and raw.partition("=")[0].strip().lower() == key.lower():
                    block[idx] = line
                    replaced = True
                    break
            if not replaced:
                block.append(line)
    new_text = _join_kconfig_blocks(blocks)
    config_path.parent.mkdir(parents=True, exist_ok=True)
    _write_private_file(config_path, new_text.encode("utf-8"), username)
    return config_path


def _krfb_first_time(home: str) -> bool:
    """KRfb が portal の restore token をまだ持っていないか (初回許可が必要か)。"""
    for candidate in (
        Path(home) / ".local" / "state" / "krfbrc",
        Path(home) / ".config" / "krfbrc",
    ):
        try:
            if "RestoreToken" in candidate.read_text(encoding="utf-8", errors="replace"):
                return False
        except OSError:
            continue
    return True


_APT_UPDATE_DONE = False


def _vnc_need_terminal(r: dict, what: str) -> dict:
    """sudo パスワードが必要で自動導入できない場合の応答 (ターミナル導入へ誘導する)。"""
    return {"success": False, "need_terminal": True,
            "terminal_command": r.get("terminal_command", ""),
            "message": f"{what} の導入には sudo パスワードが必要です。"
                       "ターミナルで導入してから再試行してください。"}


async def _apt_install_desktop_novnc(packages: list[str]) -> dict:
    """apt で VNC サーバー用パッケージを導入する (初回のみ呼ばれる)。

    root 以外でパスワードなし sudo が使えない環境 (ユーザーサービスで
    稼働中など) では sudo が対話なしで失敗するため、Web ターミナルでの
    導入に切り替えられるよう need_terminal + terminal_command を返す。
    """
    global _APT_UPDATE_DONE
    if not IS_ROOT:
        sudo_ok = await run_cmd("sudo -n true 2>/dev/null", timeout=10)
        if sudo_ok["returncode"] != 0:
            cmd = ("sudo apt-get update && sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y "
                   "--no-install-recommends " + " ".join(packages))
            return {"returncode": -1, "stdout": "",
                    "stderr": "sudo: パスワードが必要です",
                    "need_terminal": True, "terminal_command": cmd}
    if not _APT_UPDATE_DONE:
        await run_cmd(_sudo("apt-get update"), timeout=300)
        _APT_UPDATE_DONE = True
    return await run_cmd(
        _sudo("apt-get install -y --no-install-recommends " + " ".join(packages)),
        timeout=900, stdin_data="",
    )


def _desktop_novnc_session_prefix(username: str, home: str, uid: int,
                                  session_env: dict[str, str]) -> tuple[str, str]:
    """ユーザーセッションで systemd-run するための env 前置詞とコマンド装飾を返す。"""
    env_args = [f"HOME={home}"] + [
        f"{key}={value}" for key, value in sorted(session_env.items())
    ]
    env_prefix = " ".join(shlex.quote(arg) for arg in env_args)
    return env_prefix, env_args


async def _wait_desktop_novnc_port() -> bool:
    for _ in range(20):
        if await asyncio.to_thread(
                _desktop_novnc_port_listening, DESKTOP_NOVNC_VNC_PORT):
            return True
        await asyncio.sleep(0.5)
    return False


async def _setup_tiger_desktop_novnc(username: str, home: str, uid: int,
                                     session_env: dict[str, str], is_wayland: bool,
                                     password: str, password_regenerated: bool,
                                     binary: str, binary_name: str) -> dict:
    """TigerVNC (w0vncserver / x0vncserver) をユーザーサービスとして起動する。"""
    try:
        passwd_path = await asyncio.to_thread(
            _ensure_tiger_vncpasswd, password, password_regenerated, username, home)
    except OSError as e:
        return {"success": False, "message": f"VNCパスワードの準備に失敗しました: {e}"}
    is_w0 = binary_name.startswith("w0")

    # TigerVNC と portal の restore token 形式の不一致対策 (w0 のみ)。
    # 既存の base64url token を UUID 形式の別名キーへ複製してから起動する
    # (次回の接続で承認ダイアログが出ないようにする)。
    synced_token: str | None = None
    if is_wayland and is_w0:
        try:
            synced_token = await asyncio.to_thread(
                _sync_desktop_novnc_restore_token, home)
        except Exception:
            logging.exception("noVNC restore token sync failed")

    env_prefix, env_args = _desktop_novnc_session_prefix(
        username, home, uid, session_env)

    def _user_unit_cmd(action: str) -> str:
        return _as_user_cmd(
            username, f"env {env_prefix} systemctl --user {action}")

    active = await run_cmd(
        _user_unit_cmd(f"is-active {DESKTOP_NOVNC_TIGER_UNIT} 2>/dev/null"), timeout=15)
    # 稼働中でも restore token を UUID 形式へ変換した場合は再起動する
    # (起動中の w0vncserver は起動時/接続開始時に読み込んだ旧形式の token を
    # 持ち続けるため、再起動しないと変換が効かず許可ダイアログが再び出る)。
    is_active = active["stdout"].strip() == "active"
    if synced_token and is_active:
        logging.info("noVNC restore token を変換したため VNC サーバーを再起動します")
    if not is_active or synced_token:
        await run_cmd(
            _user_unit_cmd(f"stop {DESKTOP_NOVNC_TIGER_UNIT} 2>/dev/null; true"),
            timeout=20)
        await run_cmd(
            _user_unit_cmd(f"reset-failed {DESKTOP_NOVNC_TIGER_UNIT} 2>/dev/null; true"),
            timeout=20)
        args = [
            binary,
            "-localhost", "1",
            "-rfbport", str(DESKTOP_NOVNC_VNC_PORT),
            "-rfbauth", passwd_path,
            "-SecurityTypes", "VncAuth",
            "-desktop", "debian-ui-desktop",
        ]
        if is_w0:
            # 画面共有ダイアログの許可を記憶させ、2回目以降は自動接続にする
            args += ["-RememberDisplayChoice", "Always"]
        elif binary_name.startswith("x0"):
            # x0vncserver / x0tigervncserver は Perl ラッパーで既定ではデーモン化
            # (fork して親が終了) するため、systemd-run --collect 管理下では
            # 親終了時のクリーンアップで子プロセスも消えてしまう。-fg で固定する。
            args += ["-fg"]
        setenv_args = " ".join(
            shlex.quote(f"--setenv={arg}") for arg in env_args)
        cmdline = " ".join(shlex.quote(arg) for arg in args)
        # systemd-run 自体がユーザーセッションバスに接続するため env_prefix を付ける
        # (ユニットへ渡す環境は --setenv でも指定する)。
        start_cmd = (
            f"env {env_prefix} systemd-run --user "
            f"--unit={DESKTOP_NOVNC_TIGER_UNIT} --collect "
            f"--property=Restart=on-failure --property=RestartSec=3 "
            f"{setenv_args} {cmdline}"
        )
        r = await run_cmd(_as_user_cmd(username, start_cmd), timeout=30,
                          extra_env={"HOME": home})
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
            return {"success": False,
                    "message": f"{binary_name} の起動に失敗しました。"
                               + (f" ({detail})" if detail else "")}

    if not await _wait_desktop_novnc_port():
        return {"success": False,
                "message": f"{binary_name} が起動しませんでした。"
                           f"`journalctl --user -u {DESKTOP_NOVNC_TIGER_UNIT}` でログを確認してください。"}

    token_path = Path(home) / ".local" / "state" / "tigervnc" / "restoretoken"
    first_time = bool(is_w0 and not token_path.is_file())
    message = "VNC (noVNC) の準備ができました。"
    if first_time:
        message += (" 初回接続時は、このPCの画面に画面共有の許可ダイアログが"
                    "表示されます。実機または SelfRDP で許可してください"
                    "（一度許可すれば記憶され、次回以降はダイアログなしで接続できます）。")
    return {"success": True, "message": message, "first_time": first_time,
            "server": binary_name, "port": DESKTOP_NOVNC_VNC_PORT}


async def _setup_grd_desktop_novnc(username: str, home: str, uid: int,
                                   password: str) -> dict:
    """GNOME リモートデスクトップの VNC バックエンドを設定して起動する。

    grdctl vnc 対応ビルドのみ。パスワード認証を設定するため、Portal の
    画面共有許可ダイアログ (初回認証) 自体が出ず、再起動後も同様に接続できる。
    VNC パスワードは 8 文字までしか持てないため、先頭 8 文字を使う
    (VNC プロトコル自体が先頭 8 バイトしか使わない)。
    """
    pw8 = password[:8]

    def _grd_cmd(args: str) -> str:
        return _gnome_user_cmd(username, home, uid, f"grdctl vnc {args}")

    for args in (
        f"set-port {DESKTOP_NOVNC_VNC_PORT}",
        "set-auth-method password",
        "disable-view-only",
        # 対話プロンプトは tty 前提で自動化しにくいため引数形式を使う
        # (grdctl はパスワードをログに出さない。値はエラー詳細にも含めない)。
        f"set-password {shlex.quote(pw8)}",
        "enable",
    ):
        r = await run_cmd(_grd_cmd(args), timeout=30)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
            detail = detail.replace(pw8, "<password>")
            return {"success": False,
                    "message": "GNOME リモートデスクトップの VNC の設定に失敗しました。"
                               + (f" ({detail})" if detail else "")}
    r = await run_cmd(
        _gnome_user_cmd(username, home, uid,
                        f"systemctl --user enable --now {DESKTOP_NOVNC_GRD_UNIT}"),
        timeout=30)
    if r["returncode"] != 0:
        detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
        return {"success": False,
                "message": f"{DESKTOP_NOVNC_GRD_UNIT} の起動に失敗しました。"
                           + (f" ({detail})" if detail else "")}
    if not await _wait_desktop_novnc_port():
        return {"success": False,
                "message": "GNOME リモートデスクトップの VNC が起動しませんでした。"
                           f"`journalctl --user -u {DESKTOP_NOVNC_GRD_UNIT}` でログを確認してください。"}
    return {"success": True,
            "message": ("VNC (noVNC) の準備ができました (GNOME リモートデスクトップ)。"
                        "パスワード認証のみで、画面共有の許可ダイアログは出ません。"),
            "first_time": False, "server": "gnome-remote-desktop",
            "port": DESKTOP_NOVNC_VNC_PORT}


async def _setup_krfb_desktop_novnc(username: str, home: str, uid: int,
                                    session_env: dict[str, str],
                                    password: str) -> dict:
    """KRfb (portal + PipeWire) をユーザーサービスとして起動する。

    KRfb は RemoteDesktop ポータルに persist_mode=2 と restore token を渡すため、
    初回に画面共有を許可すれば、その後の起動 (PC 再起動後含む) ではダイアログなしで
    接続できる。unattended パスワードにより接続ごとの確認も出ない。
    """
    try:
        await asyncio.to_thread(_write_krfb_config, username, home, password,
                                DESKTOP_NOVNC_VNC_PORT)
    except OSError as e:
        return {"success": False, "message": f"KRfb 設定の準備に失敗しました: {e}"}
    binary = shutil.which("krfb") or "/usr/bin/krfb"
    # Qt の Wayland プラットフォームプラグイン (qt6-wayland) が無いと
    # XWayland 経由の xcb にフォールバックして画面を取得できないため、
    # 無い場合は導入する (krfb 本体の依存には含まれていない)。
    # libqwayland.so 自体は libqt6waylandclient6 にも含まれるため、
    # シェル統合プラグイン (libxdg-shell.so) の有無で判定する。
    def _qt_wayland_ready() -> bool:
        return bool(
            glob.glob("/usr/lib/*/qt6/plugins/platforms/libqwayland.so")
            and glob.glob("/usr/lib/*/qt6/plugins/wayland-shell-integration/libxdg-shell.so"))

    if not _qt_wayland_ready():
        r = await _apt_install_desktop_novnc(["qt6-wayland"])
        if r.get("need_terminal"):
            return _vnc_need_terminal(r, "qt6-wayland")
        if not _qt_wayland_ready():
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
            return {"success": False,
                    "message": "qt6-wayland の導入に失敗しました。"
                               + (f" ({detail})" if detail else "")}
    env_prefix, env_args = _desktop_novnc_session_prefix(
        username, home, uid, session_env)
    # XWayland の DISPLAY が環境にあっても Wayland プラットフォームを強制する
    env_args.append("QT_QPA_PLATFORM=wayland")
    env_prefix = " ".join(shlex.quote(arg) for arg in env_args)

    def _user_unit_cmd(action: str) -> str:
        return _as_user_cmd(
            username, f"env {env_prefix} systemctl --user {action}")

    async def _krfb_unit_active() -> bool:
        r = await run_cmd(
            _user_unit_cmd(f"is-active {DESKTOP_NOVNC_KRFB_UNIT} 2>/dev/null"),
            timeout=15)
        return r["stdout"].strip() == "active"

    async def _start_krfb_unit() -> dict | None:
        await run_cmd(
            _user_unit_cmd(f"stop {DESKTOP_NOVNC_KRFB_UNIT} 2>/dev/null; true"),
            timeout=20)
        await run_cmd(
            _user_unit_cmd(f"reset-failed {DESKTOP_NOVNC_KRFB_UNIT} 2>/dev/null; true"),
            timeout=20)
        setenv_args = " ".join(
            shlex.quote(f"--setenv={arg}") for arg in env_args)
        start_cmd = (
            f"env {env_prefix} systemd-run --user "
            f"--unit={DESKTOP_NOVNC_KRFB_UNIT} --collect "
            f"--property=Restart=on-failure --property=RestartSec=3 "
            f"{setenv_args} {shlex.quote(binary)} --nodialog"
        )
        r = await run_cmd(_as_user_cmd(username, start_cmd), timeout=30,
                          extra_env={"HOME": home})
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
            return {"success": False,
                    "message": "krfb の起動に失敗しました。"
                               + (f" ({detail})" if detail else "")}
        return None

    if not await _krfb_unit_active():
        failure = await _start_krfb_unit()
        if failure:
            return failure

    # KRfb は portal のセッションが始まる (初回は許可ダイアログで承認される) まで
    # ポートを開けないため、待受できなくても即失敗とはしない。
    # ロック中などに失敗した前回の残骸を掴まないよう、1回だけ再起動して再判定する。
    if not await _wait_desktop_novnc_port():
        failure = await _start_krfb_unit()
        if failure:
            return failure
        await _wait_desktop_novnc_port()

    first_time = _krfb_first_time(home)
    if not await asyncio.to_thread(
            _desktop_novnc_port_listening, DESKTOP_NOVNC_VNC_PORT):
        if first_time and await _krfb_unit_active():
            # 初回の画面共有許可待ち。プロセスはダイアログ承認を待ち続けているため、
            # 失敗扱いにはせず、表示側の自動再接続でそのまま繋がるようにする。
            return {"success": True,
                    "message": ("VNC サーバーの起動が画面共有の許可待ちです。"
                                "このPCの画面に表示される許可ダイアログで許可してください"
                                "（許可後、自動で接続可能になります。"
                                "一度許可すれば記憶され、次回以降はダイアログなしで接続できます）。"),
                    "first_time": True, "server": "krfb",
                    "port": DESKTOP_NOVNC_VNC_PORT}
        return {"success": False,
                "message": "krfb が起動しませんでした。"
                           "画面がロックされている場合はロックを解除してから再度お試しください。 "
                           f"`journalctl --user -u {DESKTOP_NOVNC_KRFB_UNIT}` でログを確認してください。"}
    message = "VNC (noVNC) の準備ができました。"
    if first_time:
        message += (" 初回接続時は、このPCの画面に画面共有の許可ダイアログが"
                    "表示されます。実機または SelfRDP で許可してください"
                    "（一度許可すれば記憶され、次回以降はダイアログなしで接続できます）。")
    return {"success": True, "message": message, "first_time": first_time,
            "server": "krfb", "port": DESKTOP_NOVNC_VNC_PORT}


DESKTOP_NOVNC_PORTAL_UNIT = "debianui-portalvnc.service"
PORTALVNC_DEPS_PACKAGES = (
    "python3-gi", "gir1.2-gstreamer-1.0",
    "gstreamer1.0-pipewire", "gstreamer1.0-plugins-base",
)


def _portalvnc_deps_ready(username: str, home: str) -> bool:
    """同梱ポータルブリッジ (portalvnc.py) の実行に必要なものが揃っているか。

    システムの python3 で gi/GStreamer を読み、pipewiresrc 等の要素が
    見つかるかを確認する (同期処理)。チェック自体がユーザーのホームに
    GStreamer レジストリキャッシュを書くため、プライマリユーザーとして実行する。
    """
    script = (
        "import gi\n"
        "gi.require_version('Gst', '1.0')\n"
        "gi.require_version('Gio', '2.0')\n"
        "from gi.repository import Gst\n"
        "Gst.init(None)\n"
        "names = ('pipewiresrc', 'appsink', 'videoconvert', 'videoscale')\n"
        "print(all(Gst.ElementFactory.find(n) is not None for n in names))\n"
    )
    python_bin = shutil.which("python3") or "/usr/bin/python3"
    if not (BASE_DIR / "portalvnc.py").is_file():
        return False
    cmd = _as_user_cmd(
        username,
        f"env HOME={shlex.quote(home)} {shlex.quote(python_bin)} -c {shlex.quote(script)}")
    try:
        r = subprocess.run(
            cmd, shell=True, capture_output=True, text=True, timeout=20,
        )
        return r.returncode == 0 and (r.stdout or "").strip() == "True"
    except (OSError, subprocess.SubprocessError):
        return False


async def _setup_portalvnc_desktop_novnc(username: str, home: str, uid: int,
                                         session_env: dict[str, str]) -> dict:
    """同梱ポータルブリッジ (portalvnc.py) をユーザーサービスとして起動する。

    XDG ポータル (ScreenCast+RemoteDesktop) で実画面を取得し RFB で配信する。
    TigerVNC w0vncserver が Debian/Ubuntu パッケージに無い環境でも動作する。
    persist_mode + restore token で初回許可後はダイアログなしで接続できる。
    ブリッジはポータルセッション確立 (初回は承認) 後に待受を開始するため、
    初回は「許可待ち」を成功として返す (表示側の自動再接続でそのまま繋がる)。
    """
    bridge_path = BASE_DIR / "portalvnc.py"
    if not bridge_path.is_file():
        return {"success": False,
                "message": f"ポータルブリッジ ({bridge_path}) が見つかりません。"}
    config_dir = _desktop_novnc_config_dir(home)
    token_path = config_dir / "portal-restore-token"
    try:
        first_time = not token_path.read_text(encoding="utf-8").strip()
    except OSError:
        first_time = True
    python_bin = shutil.which("python3") or "/usr/bin/python3"
    password_path = str(_desktop_novnc_config_dir(home) / "vnc-password")

    env_prefix, env_args = _desktop_novnc_session_prefix(
        username, home, uid, session_env)

    def _user_unit_cmd(action: str) -> str:
        return _as_user_cmd(
            username, f"env {env_prefix} systemctl --user {action}")

    async def _unit_active() -> bool:
        r = await run_cmd(
            _user_unit_cmd(f"is-active {DESKTOP_NOVNC_PORTAL_UNIT} 2>/dev/null"),
            timeout=15)
        return r["stdout"].strip() == "active"

    async def _start_unit() -> dict | None:
        await run_cmd(
            _user_unit_cmd(f"stop {DESKTOP_NOVNC_PORTAL_UNIT} 2>/dev/null; true"),
            timeout=20)
        await run_cmd(
            _user_unit_cmd(f"reset-failed {DESKTOP_NOVNC_PORTAL_UNIT} 2>/dev/null; true"),
            timeout=20)
        setenv_args = " ".join(
            shlex.quote(f"--setenv={arg}") for arg in env_args)
        cmdline = " ".join(shlex.quote(arg) for arg in [
            python_bin, str(bridge_path),
            "--port", str(DESKTOP_NOVNC_VNC_PORT),
            "--password-file", password_path,
            "--restore-token-file", str(token_path),
            "--desktop-name", "debian-ui-desktop",
        ])
        start_cmd = (
            f"env {env_prefix} systemd-run --user "
            f"--unit={DESKTOP_NOVNC_PORTAL_UNIT} --collect "
            f"--property=Restart=on-failure --property=RestartSec=3 "
            f"--property=StartLimitIntervalSec=0 "
            f"{setenv_args} {cmdline}"
        )
        r = await run_cmd(_as_user_cmd(username, start_cmd), timeout=30,
                          extra_env={"HOME": home})
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
            return {"success": False,
                    "message": "ポータルブリッジの起動に失敗しました。"
                               + (f" ({detail})" if detail else "")}
        return None

    if not await _unit_active():
        failure = await _start_unit()
        if failure:
            return failure

    # ブリッジは承認 (初回) とフレーム受信が揃うまでポートを開けないため、
    # 1回だけ再起動して再判定する (ロック解除直後などの回復用)。
    if not await _wait_desktop_novnc_port():
        failure = await _start_unit()
        if failure:
            return failure
        await _wait_desktop_novnc_port()

    if not await asyncio.to_thread(
            _desktop_novnc_port_listening, DESKTOP_NOVNC_VNC_PORT):
        if first_time and await _unit_active():
            return {"success": True,
                    "message": ("VNC サーバーの起動が画面共有の許可待ちです。"
                                "このPCの画面に表示される許可ダイアログで許可してください"
                                "（許可後、自動で接続可能になります。"
                                "一度許可すれば記憶され、次回以降はダイアログなしで接続できます）。"),
                    "first_time": True, "server": "portalvnc",
                    "port": DESKTOP_NOVNC_VNC_PORT}
        return {"success": False,
                "message": "ポータルブリッジが起動しませんでした。"
                           "画面がロックされている場合はロックを解除してから再度お試しください。 "
                           f"`journalctl --user -u {DESKTOP_NOVNC_PORTAL_UNIT}` でログを確認してください。"}

    message = "VNC (noVNC) の準備ができました。"
    if first_time:
        message += (" 初回接続時は、このPCの画面に画面共有の許可ダイアログが"
                    "表示されます。実機または SelfRDP で許可してください"
                    "（一度許可すれば記憶され、次回以降はダイアログなしで接続できます）。")
    return {"success": True, "message": message, "first_time": first_time,
            "server": "portalvnc", "port": DESKTOP_NOVNC_VNC_PORT}


async def _setup_desktop_novnc() -> dict:
    """デスクトップセッションの VNC サーバーを自動選択して準備を整える共通処理。

    OpenCode の「noVNC同時表示」と「リモート操作」タブの「VNCで接続」で
    同じ VNC サーバー (127.0.0.1:5910) を共用する。方式はセッションと
    導入済みバイナリから自動選択し、無い場合は apt で導入する (冪等)。
    """
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"success": False, "message": f"ユーザー {username} が見つかりません。"}
    if username == "root" or uid < 1000:
        return {"success": False,
                "message": "ログインユーザーを特定できませんでした。"
                           "root ではデスクトップの VNC サーバーを起動しないため中止します。"}
    session_env = _detect_desktop_session(uid)
    if not session_env:
        return {"success": False,
                "message": "デスクトップセッションが見つかりませんでした。"
                           "このPCにログイン中のデスクトップがないと画面を配信できません。"
                           "デスクトップにログインしてから再度お試しください。"}
    is_wayland = bool(session_env.get("WAYLAND_DISPLAY"))
    if not is_wayland and not session_env.get("DISPLAY"):
        return {"success": False,
                "message": "画面を取得できるセッション (Wayland / X11) が見つかりませんでした。"}
    session_type = "wayland" if is_wayland else "x11"

    try:
        password, password_regenerated = await asyncio.to_thread(
            _ensure_desktop_novnc_password, username, home)
    except OSError as e:
        return {"success": False, "message": f"VNCパスワードの準備に失敗しました: {e}"}

    # 既に VNC サーバーが待受している場合はそのまま再利用する
    if await asyncio.to_thread(_desktop_novnc_port_listening, DESKTOP_NOVNC_VNC_PORT):
        return {"success": True, "message": "VNC (noVNC) の準備ができました。",
                "session_type": session_type, "first_time": False,
                "port": DESKTOP_NOVNC_VNC_PORT}

    tiger_binary, tiger_name = _tiger_vnc_binary(is_wayland)
    grd_supported = False
    if is_wayland and not tiger_binary:
        grd_supported = await asyncio.to_thread(
            _grd_vnc_supported, username, home, uid)
    krfb_binary = shutil.which("krfb") or (
        "/usr/bin/krfb" if os.path.isfile("/usr/bin/krfb") else None)

    if is_wayland:
        portal_ready = False
        if not tiger_binary and not grd_supported:
            portal_ready = await asyncio.to_thread(_portalvnc_deps_ready, username, home)
        if not tiger_binary and not grd_supported and not portal_ready \
                and not krfb_binary:
            # Debian/Ubuntu では w0vncserver が同梱されていないため、
            # 導入しても w0 は得られない場合がある。その場合は同梱の
            # ポータルブリッジ (依存パッケージを導入) へ進み、それも無理なら KRfb。
            r = await _apt_install_desktop_novnc(
                ["tigervnc-scraping-server", "tigervnc-tools"])
            tiger_binary, tiger_name = _tiger_vnc_binary(True)
            if not tiger_binary and not grd_supported:
                grd_supported = await asyncio.to_thread(
                    _grd_vnc_supported, username, home, uid)
            if not tiger_binary and not grd_supported:
                portal_ready = await asyncio.to_thread(_portalvnc_deps_ready, username, home)
                if not portal_ready:
                    await _apt_install_desktop_novnc(list(PORTALVNC_DEPS_PACKAGES))
                    portal_ready = await asyncio.to_thread(
                        _portalvnc_deps_ready, username, home)
            krfb_binary = shutil.which("krfb") or (
                "/usr/bin/krfb" if os.path.isfile("/usr/bin/krfb") else None)
            if not tiger_binary and not grd_supported and not portal_ready \
                    and not krfb_binary:
                r2 = await _apt_install_desktop_novnc(["krfb", "qt6-wayland"])
                krfb_binary = shutil.which("krfb") or (
                    "/usr/bin/krfb" if os.path.isfile("/usr/bin/krfb") else None)
                if not krfb_binary:
                    if r.get("need_terminal") or r2.get("need_terminal"):
                        pkgs = list(dict.fromkeys(
                            ["tigervnc-scraping-server", "tigervnc-tools"]
                            + list(PORTALVNC_DEPS_PACKAGES) + ["krfb", "qt6-wayland"]))
                        return _vnc_need_terminal(
                            {"terminal_command":
                             "sudo apt-get update && sudo env DEBIAN_FRONTEND=noninteractive "
                             "apt-get install -y --no-install-recommends " + " ".join(pkgs)},
                            "VNC サーバー (TigerVNC / ポータルブリッジ依存 / KRfb)")
                    detail = ((r2["stderr"] or r2["stdout"] or "").strip())[-300:]
                    return {"success": False,
                            "message": "VNC サーバーの導入に失敗しました。"
                                       "tigervnc-scraping-server / ポータルブリッジ依存 / krfb を導入できませんでした。"
                                       + (f" ({detail})" if detail else "")}
        if tiger_binary:
            result = await _setup_tiger_desktop_novnc(
                username, home, uid, session_env, True,
                password, password_regenerated, tiger_binary, tiger_name)
        elif grd_supported:
            result = await _setup_grd_desktop_novnc(username, home, uid, password)
        elif portal_ready:
            result = await _setup_portalvnc_desktop_novnc(
                username, home, uid, session_env)
        else:
            result = await _setup_krfb_desktop_novnc(
                username, home, uid, session_env, password)
    else:
        if not tiger_binary:
            r = await _apt_install_desktop_novnc(
                ["tigervnc-scraping-server", "tigervnc-tools"])
            tiger_binary, tiger_name = _tiger_vnc_binary(False)
            if not tiger_binary and r.get("need_terminal"):
                return _vnc_need_terminal(r, "TigerVNC (x0vncserver)")
            if not tiger_binary:
                detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
                return {"success": False,
                        "message": "TigerVNC (x0vncserver) の導入に失敗しました。"
                                   + (f" ({detail})" if detail else "")}
        result = await _setup_tiger_desktop_novnc(
            username, home, uid, session_env, False,
            password, password_regenerated, tiger_binary, tiger_name)

    result.setdefault("session_type", session_type)
    result.setdefault("port", DESKTOP_NOVNC_VNC_PORT)
    return result


@app.post("/api/opencode-desktop/novnc-setup")
async def opencode_desktop_novnc_setup():
    """OpenCode の noVNC同時表示用に VNC サーバーの準備を整える。"""
    return await _setup_desktop_novnc()


@app.post("/api/remotedesktop/novnc-setup")
async def remotedesktop_novnc_setup():
    """「リモート操作」タブの「VNCで接続」用に VNC サーバーの準備を整える。

    VNC サーバーの自動選択・導入 (初回のみ)・VNC パスワードの自動生成・
    ユーザーサービス起動は OpenCode の noVNC同時表示と同一処理を共用する。
    RDP サーバーの設定は不要で、稼働中の VNC サーバーがあれば再利用される。
    """
    return await _setup_desktop_novnc()


@app.get("/api/remotedesktop/novnc/status")
async def remotedesktop_novnc_status():
    """「VNCで接続」カードのバッジ用に VNC サーバーの状態を返す。"""
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        uid = -1
    tiger_binary, _name = _tiger_vnc_binary(True)
    if not tiger_binary:
        tiger_binary, _name = _tiger_vnc_binary(False)
    krfb_binary = shutil.which("krfb") or (
        "/usr/bin/krfb" if os.path.isfile("/usr/bin/krfb") else None)
    grd_supported = False
    portal_ready = False
    if uid >= 1000:
        grd_supported = await asyncio.to_thread(
            _grd_vnc_supported, username, home, uid)
        if not tiger_binary and not grd_supported:
            portal_ready = await asyncio.to_thread(_portalvnc_deps_ready, username, home)
    installed = bool(tiger_binary or krfb_binary or grd_supported or portal_ready)
    active = await asyncio.to_thread(
        _desktop_novnc_port_listening, DESKTOP_NOVNC_VNC_PORT)
    return {"installed": installed, "active": active,
            "port": DESKTOP_NOVNC_VNC_PORT}


@app.websocket(OPENCODE_NOVNC_PREFIX + "/websockify")
async def opencode_novnc_websockify(websocket: WebSocket):
    """noVNC の WebSocket をローカル VNC (127.0.0.1:5910) の TCP へ中継する。

    websockify プロセスは立てず、debian-UI が同一オリジンで中継する
    (VM Manager の websockify 中継と同じ方式。サブプロトコルも揃える)。
    """
    offered = [
        p.strip() for p in websocket.headers.get("sec-websocket-protocol", "").split(",")
    ]
    subprotocol = "binary" if "binary" in offered else None
    await websocket.accept(subprotocol=subprotocol)
    writer = None
    try:
        reader, writer = await asyncio.open_connection(
            "127.0.0.1", DESKTOP_NOVNC_VNC_PORT)

        async def ws_to_tcp():
            while True:
                message = await websocket.receive()
                if message["type"] == "websocket.disconnect":
                    break
                data = message.get("bytes")
                if data is not None:
                    writer.write(data)
                    await writer.drain()
                elif message.get("text") is not None:
                    writer.write(message["text"].encode("utf-8"))
                    await writer.drain()

        async def tcp_to_ws():
            while True:
                data = await reader.read(65536)
                if not data:
                    break
                await websocket.send_bytes(data)

        tasks = [asyncio.create_task(ws_to_tcp()),
                 asyncio.create_task(tcp_to_ws())]
        _done, pending = await asyncio.wait(
            tasks, return_when=asyncio.FIRST_COMPLETED)
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
    except Exception as exc:
        logging.info("OpenCode noVNC relay closed: %s", exc)
    finally:
        if writer is not None:
            try:
                writer.close()
            except Exception:
                pass
        try:
            await websocket.close()
        except Exception:
            pass


@app.get(OPENCODE_NOVNC_PREFIX + "/{asset_path:path}")
async def opencode_novnc_asset(asset_path: str):
    """同梱 noVNC 資産を debian-UI と同一オリジンで配信する。"""
    if not asset_path:
        return RedirectResponse(url=f"{OPENCODE_NOVNC_PREFIX}/vnc.html")
    base = _desktop_novnc_asset_dir().resolve()
    target = (base / asset_path).resolve()
    if target != base and base not in target.parents:
        raise HTTPException(status_code=404, detail="invalid asset path")
    if not target.is_file():
        raise HTTPException(status_code=404, detail="asset not found")
    suffix = target.suffix.lower()
    media_type = {
        ".html": "text/html",
        ".js": "text/javascript",
        ".json": "application/json",
        ".css": "text/css",
        ".svg": "image/svg+xml",
        ".png": "image/png",
        ".ico": "image/x-icon",
        ".mp3": "audio/mpeg",
        ".ttf": "font/ttf",
    }.get(suffix) or mimetypes.guess_type(target.name)[0] or "application/octet-stream"
    return FileResponse(
        target, media_type=media_type,
        headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
    )


def _ensure_vnc_password_files(username: str, config_dir: Path) -> str:
    """VNC パスワード (平文と vncpasswd 形式) を用意して平文を返す (同期処理)。

    平文は同一オリジンのページから noVNC のフラグメント経由で渡すために
    0600 で保持する。vncpasswd 形式は VNC サーバー (w0vncserver / x11vnc) が読む。
    vncpasswd コマンドが無い環境では x11vnc -storepasswd で代替生成する。
    """
    config_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(config_dir, 0o700)
    _chown_user(str(config_dir), username)
    plain_path = config_dir / "vnc-password"
    passwd_path = config_dir / "vncpasswd"
    password = ""
    if plain_path.is_file():
        password = plain_path.read_text(encoding="utf-8", errors="replace").strip()
    regenerated = not password
    if regenerated:
        alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        password = "".join(secrets.choice(alphabet) for _ in range(16))
        _write_private_file(plain_path, (password + "\n").encode(), username)
    if regenerated or not passwd_path.is_file() or passwd_path.stat().st_size == 0:
        vncpasswd = shutil.which("vncpasswd")
        if vncpasswd is None and Path("/usr/sbin/vncpasswd").is_file():
            vncpasswd = "/usr/sbin/vncpasswd"
        if vncpasswd:
            proc = subprocess.run(
                [vncpasswd, "-f"], input=(password + "\n").encode("utf-8"),
                capture_output=True, timeout=10,
            )
            if proc.returncode != 0 or not proc.stdout:
                detail = (proc.stderr or b"").decode("utf-8", errors="replace").strip()
                raise OSError(f"vncpasswd によるパスワードファイル生成に失敗しました: {detail}")
            _write_private_file(passwd_path, proc.stdout, username)
        else:
            x11vnc_bin = shutil.which("x11vnc")
            if not x11vnc_bin:
                raise OSError("vncpasswd / x11vnc のどちらも見つからず、"
                              "VNC パスワードファイルを作成できません")
            proc = subprocess.run(
                [x11vnc_bin, "-storepasswd", password, str(passwd_path)],
                capture_output=True, timeout=10,
            )
            if proc.returncode != 0 or not passwd_path.is_file():
                detail = (proc.stderr or proc.stdout or b"").decode(
                    "utf-8", errors="replace").strip()
                raise OSError(f"x11vnc -storepasswd によるパスワードファイル生成に失敗しました: {detail}")
            _write_private_file(passwd_path, passwd_path.read_bytes(), username)
    logging.info("VNC password file ready at %s", passwd_path)
    return password


def _ensure_opencode_novnc_password(username: str, home: str) -> str:
    """実画面用 noVNC の VNC パスワードを用意する (同期処理)。"""
    return _ensure_vnc_password_files(username, _opencode_novnc_config_dir(home))


def _read_vnc_password_file(config_dir: Path) -> str:
    """保存済み VNC パスワード平文を読む (無ければ空文字列)。"""
    plain_path = config_dir / "vnc-password"
    try:
        return plain_path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""



async def _relay_websocket_to_tcp(websocket: WebSocket, port: int) -> None:
    """noVNC の WebSocket をローカル VNC の TCP へ中継する共通処理。

    websockify プロセスは立てず、debian-UI が同一オリジンで中継する
    (VM Manager の websockify 中継と同じ方式。サブプロトコルも揃える)。
    """
    offered = [
        p.strip() for p in websocket.headers.get("sec-websocket-protocol", "").split(",")
    ]
    subprotocol = "binary" if "binary" in offered else None
    await websocket.accept(subprotocol=subprotocol)
    writer = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", port)

        async def ws_to_tcp():
            while True:
                message = await websocket.receive()
                if message["type"] == "websocket.disconnect":
                    break
                data = message.get("bytes")
                if data is not None:
                    writer.write(data)
                    await writer.drain()
                elif message.get("text") is not None:
                    writer.write(message["text"].encode("utf-8"))
                    await writer.drain()

        async def tcp_to_ws():
            while True:
                data = await reader.read(65536)
                if not data:
                    break
                await websocket.send_bytes(data)

        tasks = [asyncio.create_task(ws_to_tcp()),
                 asyncio.create_task(tcp_to_ws())]
        _done, pending = await asyncio.wait(
            tasks, return_when=asyncio.FIRST_COMPLETED)
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
    except Exception as exc:
        logging.info("noVNC relay closed (port=%s): %s", port, exc)
    finally:
        if writer is not None:
            try:
                writer.close()
            except Exception:
                pass
        try:
            await websocket.close()
        except Exception:
            pass


@app.websocket(OPENCODE_NOVNC_PREFIX + "/websockify")
async def opencode_novnc_websockify(websocket: WebSocket):
    """noVNC の WebSocket をローカル VNC (127.0.0.1:5910) の TCP へ中継する。"""
    await _relay_websocket_to_tcp(websocket, OPENCODE_NOVNC_VNC_PORT)


def _novnc_asset_response(prefix: str, asset_path: str):
    """同梱 noVNC 資産を debian-UI と同一オリジンで配信する共通処理。"""
    if not asset_path:
        return RedirectResponse(url=f"{prefix}/vnc.html")
    base = _desktop_novnc_asset_dir().resolve()
    target = (base / asset_path).resolve()
    if target != base and base not in target.parents:
        raise HTTPException(status_code=404, detail="invalid asset path")
    if not target.is_file():
        raise HTTPException(status_code=404, detail="asset not found")
    suffix = target.suffix.lower()
    media_type = {
        ".html": "text/html",
        ".js": "text/javascript",
        ".json": "application/json",
        ".css": "text/css",
        ".svg": "image/svg+xml",
        ".png": "image/png",
        ".ico": "image/x-icon",
        ".mp3": "audio/mpeg",
        ".ttf": "font/ttf",
    }.get(suffix) or mimetypes.guess_type(target.name)[0] or "application/octet-stream"
    return FileResponse(
        target, media_type=media_type,
        headers={"Cache-Control": "no-store, no-cache, must-revalidate"},
    )



_USER_SYSTEMCTL_QUERY_ACTIONS = {"is-active", "is-enabled", "is-failed"}


async def _ensure_user_manager_running(username: str) -> bool:
    """ユーザーマネージャー (systemd --user) のバスが利用可能か確認し、必要なら起動する。

    linger を有効化してもユーザーマネージャーは次回起動時に spawn されるため
    (loginctl man 参照)、ヘッドレス環境では enable-linger 直後でも
    /run/user/<uid>/bus が存在せず systemctl --user が接続に失敗する。
    その場合は system scope で user@<uid>.service を起動し、バスの出現を待つ。
    起動済みなら何もせず True を返す。
    """
    uid = pwd.getpwnam(username).pw_uid
    bus_path = f"/run/user/{uid}/bus"
    if os.path.exists(bus_path):
        return True
    r = await run_cmd(_sudo(f"systemctl start user@{uid}.service"), timeout=60)
    if r["returncode"] != 0:
        return os.path.exists(bus_path)
    for _ in range(20):
        if os.path.exists(bus_path):
            return True
        await asyncio.sleep(0.5)
    return os.path.exists(bus_path)


async def _user_systemctl_args(username: str, args: str, timeout: int = 30) -> dict:
    """プライマリユーザーの user systemd を任意の引数で操作する。

    変更系コマンドでは事前にユーザーマネージャーの起動を確認する
    (ヘッドレス環境では未ログインのためバスが無いことがある)。
    照会系 (is-active 等) は起動を試みず、バスが無ければ従来どおり失敗する
    (状態表示のたびにユーザーマネージャーを起こし直すのを避けるため)。
    """
    action = args.strip().split(None, 1)[0] if args.strip() else ""
    if action not in _USER_SYSTEMCTL_QUERY_ACTIONS:
        await _ensure_user_manager_running(username)
    r = await run_cmd(f"id -u {shlex.quote(username)}", timeout=5)
    uid = r["stdout"].strip()
    if not uid.isdigit():
        uid = "1000"
    runtime = f"/run/user/{uid}"
    env_prefix = (
        f"env XDG_RUNTIME_DIR={shlex.quote(runtime)} "
        f"DBUS_SESSION_BUS_ADDRESS={shlex.quote('unix:path=' + runtime + '/bus')} "
    )
    return await run_cmd(
        _as_user_cmd(username, f"{env_prefix}systemctl --user {args}"),
        timeout=timeout,
    )



# ============================================================
# 7.6b デスクトップ環境 (AIブラウザ操作用の最小仮想画面)
# ============================================================
# デスクトップ環境のない (CUI) PC に、フルデスクトップを入れずに
# 「AI が操作する headed Chromium + 人間が noVNC で同じ画面を見る」環境を作る。
# 構成は同梱ランチャー scripts/ai-browser-env.sh が担い、順序は
#   Xvfb (:99, 1280x800) → openbox → fcitx5 → chromium → x11vnc
# Chromium はプロファイル (~/.config/chromium-ai) を永続化し、
# CDP を 127.0.0.1:9222 で公開する (Playwright 等の AI エージェントが接続)。
# x11vnc は 127.0.0.1:5999 のみに待受し、パスワード認証する。
# noVNC の配信と WebSocket 中継は実画面用 noVNC (/novnc-desktop) と同じく
# debian-UI が同一オリジン (/ai-novnc) で行うため、websockify プロセスや
# 新しい公開ポートは作らない (SSH 転送も不要で Tailscale 経由でそのまま開ける)。
# サービスはプライマリユーザーの user systemd ユニット
# (debianui-ai-browser.service、oneshot + RemainAfterExit) で管理し、
# linger を有効化してログインなしでも起動時に自動起動する。
AI_BROWSER_DISPLAY = ":99"
AI_BROWSER_VNC_PORT = int(os.environ.get("AI_BROWSER_VNC_PORT", "5999"))
AI_BROWSER_CDP_PORT = int(os.environ.get("AI_BROWSER_CDP_PORT", "9222"))
AI_BROWSER_UNIT = "debianui-ai-browser.service"
AI_BROWSER_SCRIPT_NAME = "debianui-ai-browser.sh"
AI_BROWSER_PACKAGES = (
    "xvfb", "openbox", "chromium", "chromium-l10n", "x11vnc",
    "fonts-noto-cjk", "fcitx5", "fcitx5-mozc",
)
AI_NOVNC_PREFIX = "/ai-novnc"
AI_BROWSER_SCRIPT_SRC = BASE_DIR / "scripts" / "ai-browser-env.sh"
AI_BROWSER_UNIT_CONTENT = """[Unit]
Description=Debian-UI AI browser virtual desktop (Xvfb :99 + Chromium + x11vnc)
After=default.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=%h/.local/bin/debianui-ai-browser.sh start
ExecStop=%h/.local/bin/debianui-ai-browser.sh stop
TimeoutStartSec=180
TimeoutStopSec=90

[Install]
WantedBy=default.target
"""
_ai_browser_lock = asyncio.Lock()


def _ai_browser_config_dir(home: str) -> Path:
    return Path(home) / ".config" / "debianui-ai-browser"


def _ai_browser_script_path(home: str) -> Path:
    return Path(home) / ".local" / "bin" / AI_BROWSER_SCRIPT_NAME


def _ai_browser_unit_path(home: str) -> Path:
    return Path(home) / ".config" / "systemd" / "user" / AI_BROWSER_UNIT


def _ai_browser_cdp_ok() -> bool:
    """CDP (127.0.0.1:9222/json/version) が Chromium の応答を返すか (同期処理)。"""
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(
                f"http://127.0.0.1:{AI_BROWSER_CDP_PORT}/json/version",
                timeout=2) as resp:
            return resp.status == 200 and b'"Browser"' in resp.read(4096)
    except Exception:
        return False


async def _ai_browser_status_data() -> dict:
    """AIブラウザ用デスクトップ環境のパッケージ/サービス/稼働状態を返す。"""
    username, home, _shell = get_primary_user()
    checks = await asyncio.gather(*[
        run_cmd(f"dpkg-query -W -f='${{Status}}' {pkg} 2>/dev/null | grep -q 'install ok installed'", timeout=10)
        for pkg in AI_BROWSER_PACKAGES
    ])
    packages = {pkg: r["returncode"] == 0
                for pkg, r in zip(AI_BROWSER_PACKAGES, checks)}
    packages_installed = all(packages.values())

    unit_installed = _ai_browser_unit_path(home).is_file()
    script_path = _ai_browser_script_path(home)
    script_installed = script_path.is_file() and os.access(script_path, os.X_OK)
    linger = Path(f"/var/lib/systemd/linger/{username}").is_file()

    unit_state = ""
    unit_enabled = False
    if unit_installed:
        state_r, enabled_r = await asyncio.gather(
            _user_systemctl_args(username, f"is-active {AI_BROWSER_UNIT}"),
            _user_systemctl_args(username, f"is-enabled {AI_BROWSER_UNIT}"),
        )
        unit_state = state_r["stdout"].strip()
        unit_enabled = enabled_r["stdout"].strip() == "enabled"

    cdp_ok, vnc_listening = await asyncio.gather(
        asyncio.to_thread(_ai_browser_cdp_ok),
        asyncio.to_thread(_desktop_novnc_port_listening, AI_BROWSER_VNC_PORT),
    )
    return {
        "installed": packages_installed and unit_installed and script_installed,
        "packages_installed": packages_installed,
        "packages": packages,
        "unit_installed": unit_installed,
        "script_installed": script_installed,
        "unit_state": unit_state,
        "unit_enabled": unit_enabled,
        "linger": linger,
        "running": bool(cdp_ok and vnc_listening),
        "cdp": bool(cdp_ok),
        "vnc_listening": bool(vnc_listening),
        "display": AI_BROWSER_DISPLAY,
        "vnc_port": AI_BROWSER_VNC_PORT,
        "cdp_port": AI_BROWSER_CDP_PORT,
        "cdp_url": f"http://127.0.0.1:{AI_BROWSER_CDP_PORT}",
        "profile_dir": str(Path(home) / ".config" / "chromium-ai"),
        "config_dir": str(_ai_browser_config_dir(home)),
        "script_path": str(script_path),
        "unit": AI_BROWSER_UNIT,
        "user": username,
    }


def _ensure_user_dir(path: Path, home: str, username: str) -> None:
    """ディレクトリを作成し、ホーム配下の親を含めて所有者をユーザーに戻す (同期処理)。"""
    path.mkdir(parents=True, exist_ok=True)
    cur = path
    home_path = Path(home)
    while True:
        _chown_user(str(cur), username)
        if cur == home_path or cur.parent == cur:
            break
        cur = cur.parent


def _install_ai_browser_files(username: str, home: str) -> None:
    """ランチャースクリプト / user ユニット / 運用メモを配置する (同期処理)。"""
    if not AI_BROWSER_SCRIPT_SRC.is_file():
        raise OSError(f"同梱ランチャーが見つかりません: {AI_BROWSER_SCRIPT_SRC}")

    script_path = _ai_browser_script_path(home)
    _ensure_user_dir(script_path.parent, home, username)
    fd = os.open(script_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o755)
    try:
        os.write(fd, AI_BROWSER_SCRIPT_SRC.read_bytes())
    finally:
        os.close(fd)
    os.chmod(script_path, 0o755)
    _chown_user(str(script_path), username)

    unit_path = _ai_browser_unit_path(home)
    _ensure_user_dir(unit_path.parent, home, username)
    fd = os.open(unit_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, AI_BROWSER_UNIT_CONTENT.encode("utf-8"))
    finally:
        os.close(fd)
    os.chmod(unit_path, 0o644)
    _chown_user(str(unit_path), username)

    readme_path = Path(home) / "AI_BROWSER_README.md"
    readme = f"""# AIブラウザ操作用デスクトップ環境 (debian-UI)

デスクトップ環境のない PC 上の仮想画面で、Chromium を headed で動かす最小構成です。
AI エージェントと人間が同じブラウザセッションを共有できます。

## 構成

- 仮想ディスプレイ: Xvfb `DISPLAY={AI_BROWSER_DISPLAY}` (1280x800) + openbox
- ブラウザ: Chromium (プロファイル永続化: `~/.config/chromium-ai`)
- CDP: `http://127.0.0.1:{AI_BROWSER_CDP_PORT}` (AI エージェント接続用 /json/version)
- VNC: x11vnc `127.0.0.1:{AI_BROWSER_VNC_PORT}` (localhost のみ / パスワード認証)
- noVNC: debian-UI が同一オリジンで配信・中継する (`/ai-novnc/`)。
  公開ポートは増えず、Tailscale 経由で debian-UI を開けばそのまま画面が見られます。
- 日本語入力: fcitx5 + mozc (GTK_IM_MODULE=fcitx 等をランチャーが設定)

## 操作

debian-UI の「AIブラウザ」>「デスクトップ環境」カードのボタンで行えます。
手動で行う場合:

```
~/.local/bin/debianui-ai-browser.sh start    # 起動
~/.local/bin/debianui-ai-browser.sh stop     # 停止
~/.local/bin/debianui-ai-browser.sh status   # 状態確認
systemctl --user restart {AI_BROWSER_UNIT}  # サービスとして再起動
journalctl --user -u {AI_BROWSER_UNIT}      # ログ
```

サービスは linger 有効化済みのユーザーサービスとして PC 起動時に自動起動します。

## 人間が画面を見る方法

debian-UI のカードの「画面を開く」ボタン (noVNC) を押すのが基本です
(VNC パスワードは自動で渡されます)。
SSH のポートフォワードで見る場合は次も使えます:

```
ssh -L {AI_BROWSER_VNC_PORT}:127.0.0.1:{AI_BROWSER_VNC_PORT} <user>@<host>
# → VNC クライアントで 127.0.0.1:{AI_BROWSER_VNC_PORT} へ接続
```

## AI エージェントからの接続

```
DISPLAY={AI_BROWSER_DISPLAY}
CDP エンドポイント: http://127.0.0.1:{AI_BROWSER_CDP_PORT}
```

(Playwright 等は既存の Chromium に connect_over_cdp でつないでください)

## VNC パスワード

`~/.config/debianui-ai-browser/` に自動生成して保存しています (0600):

- `vnc-password`: 平文 (debian-UI の noVNC 自動ログイン用)
- `vncpasswd`: x11vnc が読む形式

変更は debian-UI カードの「パスワード再生成」ボタンで行えます
(再生成するとサービスも再起動します)。平文を直接編集した場合は
`vncpasswd` 側も合わせて作り直してください
(`x11vnc -storepasswd <パスワード> ~/.config/debianui-ai-browser/vncpasswd`)。

## 確認コマンド

```
curl -s http://127.0.0.1:{AI_BROWSER_CDP_PORT}/json/version
ss -tlnp | grep -E ':{AI_BROWSER_VNC_PORT}|:{AI_BROWSER_CDP_PORT}'
```
"""
    fd = os.open(readme_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.write(fd, readme.encode("utf-8"))
    finally:
        os.close(fd)
    os.chmod(readme_path, 0o644)
    _chown_user(str(readme_path), username)


def _delete_ai_browser_password_files(home: str) -> None:
    """VNC パスワードファイル2点を削除する (同期処理。再生成用)。"""
    config_dir = _ai_browser_config_dir(home)
    for name in ("vnc-password", "vncpasswd"):
        (config_dir / name).unlink(missing_ok=True)


async def _wait_ai_browser_ready(attempts: int = 30) -> bool:
    """CDP と VNC の両方が応答するまで待つ (最大 attempts 秒)。"""
    for _ in range(attempts):
        cdp_ok = await asyncio.to_thread(_ai_browser_cdp_ok)
        if cdp_ok and await asyncio.to_thread(
                _desktop_novnc_port_listening, AI_BROWSER_VNC_PORT):
            return True
        await asyncio.sleep(1)
    return False


def _ai_browser_user_error(username: str) -> str | None:
    """デスクトップ環境を動かせるユーザーでなければ理由文を返す。"""
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return f"ユーザー {username} が見つかりません。"
    if username == "root" or uid < 1000:
        return ("ログインユーザーを特定できませんでした。"
                "root では仮想デスクトップを起動しないため中止します。")
    return None


def _ai_browser_busy_payload() -> dict:
    return {"success": False,
            "message": "AIブラウザ用デスクトップ環境の処理が実行中のため、完了後に再試行してください。"}


@app.get("/api/ai-browser/status")
async def ai_browser_status():
    """AIブラウザ用デスクトップ環境の状態を返す。"""
    return await _ai_browser_status_data()


@app.post("/api/ai-browser/install")
async def ai_browser_install():
    """パッケージ導入 + ランチャー/ユニット配置 + linger 有効化 + 起動を行う。"""
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, home, _shell = get_primary_user()
        err = _ai_browser_user_error(username)
        if err:
            return {"success": False, "message": err,
                    **await _ai_browser_status_data()}

        r = await run_cmd(
            _sudo("DEBIAN_FRONTEND=noninteractive apt-get install -y " + " ".join(AI_BROWSER_PACKAGES)),
            timeout=1800)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-500:]
            return {"success": False,
                    "message": f"パッケージの導入に失敗しました: {detail}",
                    **await _ai_browser_status_data()}

        try:
            await asyncio.to_thread(_install_ai_browser_files, username, home)
            await asyncio.to_thread(
                _ensure_vnc_password_files, username, _ai_browser_config_dir(home))
        except (OSError, subprocess.SubprocessError) as e:
            return {"success": False, "message": f"ファイルの配置に失敗しました: {e}",
                    **await _ai_browser_status_data()}

        # ヘッドレスでも起動時に自動起動するよう linger を有効化する。
        # linger の有効化だけではユーザーマネージャーは起動しない (次回起動時) ため、
        # 直後の systemctl --user は _user_systemctl_args 側で user@<uid> を起動してから行う。
        linger_r = await run_cmd(
            _sudo(f"loginctl enable-linger {shlex.quote(username)}"), timeout=60)
        linger_ok = linger_r["returncode"] == 0

        await _user_systemctl_args(username, "daemon-reload", timeout=60)
        started = await _user_systemctl_args(
            username, f"enable --now {AI_BROWSER_UNIT}", timeout=240)
        if started["returncode"] != 0:
            detail = ((started["stderr"] or started["stdout"] or "").strip())[-500:]
            msg = (f"サービス ({AI_BROWSER_UNIT}) の有効化に失敗しました: {detail}。"
                   "ファイルとパッケージは導入済みです。PC へのログイン後 (または再起動後)、"
                   "カードの「開始」を押すか手動で有効化してください。")
            if not linger_ok:
                msg += (f" また linger の有効化にも失敗しています "
                        f"(`loginctl enable-linger {username}` を手動で実行してください)。")
            return {"success": False, "message": msg,
                    **await _ai_browser_status_data()}

        ready = await _wait_ai_browser_ready()
        status = await _ai_browser_status_data()
        msg = "AIブラウザ用デスクトップ環境をインストールし、起動しました。"
        if not linger_ok:
            msg += (f" ただし linger の有効化に失敗したため、自動起動は"
                    f"ログイン時に限られます (`loginctl enable-linger {username}` を手動実行してください)。")
        if ready:
            msg += " 「画面を開く」で noVNC を表示できます。"
        else:
            msg += (f" ただしまだ応答を確認できませんでした。"
                    f"`journalctl --user -u {AI_BROWSER_UNIT}` でログを確認してください。")
        return {"success": True, "message": msg, **status}


@app.post("/api/ai-browser/start")
async def ai_browser_start():
    """AIブラウザ用デスクトップ環境のサービスを開始する (自動起動も有効化する)。"""
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, home, _shell = get_primary_user()
        err = _ai_browser_user_error(username)
        if err:
            return {"success": False, "message": err,
                    **await _ai_browser_status_data()}
        if not _ai_browser_unit_path(home).is_file():
            return {"success": False,
                    "message": "まだインストールされていません。「インストール」を押してください。",
                    **await _ai_browser_status_data()}
        await _user_systemctl_args(username, "daemon-reload", timeout=60)
        # start ではなく enable --now にし、「無効化」で自動起動を切った状態からでも
        # 「開始」を押すだけで自動起動込みで復帰できるようにする。
        r = await _user_systemctl_args(
            username, f"enable --now {AI_BROWSER_UNIT}", timeout=240)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-500:]
            return {"success": False, "message": f"起動に失敗しました: {detail}",
                    **await _ai_browser_status_data()}
        ready = await _wait_ai_browser_ready()
        status = await _ai_browser_status_data()
        if ready:
            return {"success": True,
                    "message": "AIブラウザ用デスクトップ環境を起動しました (自動起動も有効です)。",
                    **status}
        return {"success": False,
                "message": ("サービスは開始されましたが、CDP/VNC の応答を確認できませんでした。"
                            f"`journalctl --user -u {AI_BROWSER_UNIT}` でログを確認してください。"),
                **status}


@app.post("/api/ai-browser/stop")
async def ai_browser_stop():
    """AIブラウザ用デスクトップ環境のサービスを停止する。"""
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, _home, _shell = get_primary_user()
        r = await _user_systemctl_args(
            username, f"stop {AI_BROWSER_UNIT}", timeout=180)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-500:]
            return {"success": False, "message": f"停止に失敗しました: {detail}",
                    **await _ai_browser_status_data()}
        return {"success": True,
                "message": "AIブラウザ用デスクトップ環境を停止しました。",
                **await _ai_browser_status_data()}


@app.post("/api/ai-browser/disable")
async def ai_browser_disable():
    """AIブラウザ用デスクトップ環境の自動起動を無効化して停止する。

    「停止」との違いは自動起動 (enable) も解除すること。linger 自体は
    維持する (他のユーザーサービスへの影響を避けるため)。
    再び自動起動させるには「開始」(enable --now) を押す。
    """
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, home, _shell = get_primary_user()
        if not _ai_browser_unit_path(home).is_file():
            return {"success": False,
                    "message": "まだインストールされていません。「インストール」を押してください。",
                    **await _ai_browser_status_data()}
        r = await _user_systemctl_args(
            username, f"disable --now {AI_BROWSER_UNIT}", timeout=180)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-500:]
            return {"success": False, "message": f"無効化に失敗しました: {detail}",
                    **await _ai_browser_status_data()}
        return {"success": True,
                "message": "AIブラウザ用デスクトップ環境の自動起動を無効化し、停止しました。"
                           "再び自動起動させるには「開始」を押してください。",
                **await _ai_browser_status_data()}


@app.post("/api/ai-browser/restart")
async def ai_browser_restart():
    """AIブラウザ用デスクトップ環境のサービスを再起動する。"""
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, _home, _shell = get_primary_user()
        r = await _user_systemctl_args(
            username, f"restart {AI_BROWSER_UNIT}", timeout=300)
        if r["returncode"] != 0:
            detail = ((r["stderr"] or r["stdout"] or "").strip())[-500:]
            return {"success": False, "message": f"再起動に失敗しました: {detail}",
                    **await _ai_browser_status_data()}
        ready = await _wait_ai_browser_ready()
        status = await _ai_browser_status_data()
        if ready:
            return {"success": True,
                    "message": "AIブラウザ用デスクトップ環境を再起動しました。", **status}
        return {"success": False,
                "message": ("再起動しましたが、CDP/VNC の応答を確認できませんでした。"
                            f"`journalctl --user -u {AI_BROWSER_UNIT}` でログを確認してください。"),
                **status}


@app.post("/api/ai-browser/password-reset")
async def ai_browser_password_reset():
    """VNC パスワードを再生成する (稼働中ならサービスも再起動する)。"""
    if _ai_browser_lock.locked():
        return {**_ai_browser_busy_payload(), **await _ai_browser_status_data()}
    async with _ai_browser_lock:
        username, home, _shell = get_primary_user()
        err = _ai_browser_user_error(username)
        if err:
            return {"success": False, "message": err,
                    **await _ai_browser_status_data()}
        if not _ai_browser_unit_path(home).is_file():
            return {"success": False,
                    "message": "まだインストールされていません。「インストール」を押してください。",
                    **await _ai_browser_status_data()}
        try:
            await asyncio.to_thread(_delete_ai_browser_password_files, home)
            await asyncio.to_thread(
                _ensure_vnc_password_files, username, _ai_browser_config_dir(home))
        except (OSError, subprocess.SubprocessError) as e:
            return {"success": False, "message": f"パスワードの再生成に失敗しました: {e}",
                    **await _ai_browser_status_data()}

        state_r = await _user_systemctl_args(
            username, f"is-active {AI_BROWSER_UNIT}")
        if state_r["stdout"].strip() == "active":
            r = await _user_systemctl_args(
                username, f"restart {AI_BROWSER_UNIT}", timeout=300)
            if r["returncode"] != 0:
                detail = ((r["stderr"] or r["stdout"] or "").strip())[-300:]
                return {"success": False,
                        "message": f"パスワードは再生成しましたが再起動に失敗しました: {detail}",
                        **await _ai_browser_status_data()}
            await _wait_ai_browser_ready()
            msg = "VNC パスワードを再生成し、サービスを再起動しました（旧パスワードは無効です）。"
        else:
            msg = "VNC パスワードを再生成しました（旧パスワードは無効です）。次回の起動時から使われます。"
        return {"success": True, "message": msg,
                **await _ai_browser_status_data()}


@app.get("/api/ai-browser/novnc-password")
async def ai_browser_novnc_password():
    """仮想画面用 noVNC へ自動入力するための VNC パスワードを返す。

    実画面用パスワードとは別に ~/.config/debianui-ai-browser/ (0600) で
    管理する。パスワード自体は URL には載せず、ページ側がフラグメント
    経由で noVNC に渡す。
    """
    _username, home, _shell = get_primary_user()
    password = await asyncio.to_thread(
        _read_vnc_password_file, _ai_browser_config_dir(home))
    if not password:
        return {"success": False,
                "message": "VNCパスワードがまだありません。「インストール」を押して準備してください。"}
    return {"success": True, "password": password}


@app.websocket(AI_NOVNC_PREFIX + "/websockify")
async def ai_browser_novnc_websockify(websocket: WebSocket):
    """仮想画面用 noVNC の WebSocket を x11vnc (127.0.0.1:5999) へ中継する。"""
    await _relay_websocket_to_tcp(websocket, AI_BROWSER_VNC_PORT)


@app.get(AI_NOVNC_PREFIX + "/{asset_path:path}")
async def ai_browser_novnc_asset(asset_path: str):
    """同梱 noVNC 資産を debian-UI と同一オリジンで配信する (仮想画面用)。"""
    return _novnc_asset_response(AI_NOVNC_PREFIX, asset_path)


# --- 8.6 ノートPC 蓋閉じでもスリープしない設定 (systemd-logind) ---
# デスクトップ環境なしでサーバー運用するノートPC向け。
# /etc/systemd/logind.conf.d/ に drop-in を置き、蓋閉じ時の動作を ignore にする。
LID_SWITCH_DROPIN = "/etc/systemd/logind.conf.d/99-debianui-no-suspend-on-lid.conf"
LID_SWITCH_CONTENT = (
    "[Login]\n"
    "HandleLidSwitch=ignore\n"
    "HandleLidSwitchExternalPower=ignore\n"
    "HandleLidSwitchDocked=ignore\n"
)
_LID_KEYS = ("HandleLidSwitch", "HandleLidSwitchExternalPower", "HandleLidSwitchDocked")


def _parse_lid_value(text: str, key: str) -> str | None:
    """設定ファイル本文から指定キーの有効値(最後の非コメント行)を返す。"""
    val: str | None = None
    for line in (text or "").splitlines():
        s = line.strip()
        if not s or s.startswith("#") or s.startswith(";") or s.startswith("["):
            continue
        m = re.match(rf"^{re.escape(key)}\s*=\s*(\S+)", s)
        if m:
            # 行末コメント除去
            val = m.group(1).split("#")[0].split(";")[0].strip() or None
    return val


def _lid_switch_state() -> dict:
    """現在の蓋閉じ設定を返す。enabled は本機能の drop-in が有効な場合 True。"""
    values: dict = {}
    dropin_text = ""
    try:
        with open(LID_SWITCH_DROPIN, encoding="utf-8", errors="replace") as f:
            dropin_text = f.read()
    except OSError:
        pass
    main_text = ""
    try:
        with open("/etc/systemd/logind.conf", encoding="utf-8", errors="replace") as f:
            main_text = f.read()
    except OSError:
        pass
    enabled = all(_parse_lid_value(dropin_text, k) == "ignore" for k in _LID_KEYS)
    for k in _LID_KEYS:
        v = _parse_lid_value(dropin_text, k) or _parse_lid_value(main_text, k)
        values[k] = v or "未設定 (既定: suspend)"
    if enabled:
        detail = "有効 (蓋を閉じてもスリープしません)"
    elif any(_parse_lid_value(dropin_text, k) is not None for k in _LID_KEYS):
        detail = "一部のみ設定されています (再有効化推奨)"
    else:
        detail = "無効 (蓋を閉じるとスリープします)"
    return {"enabled": enabled, "values": values, "detail": detail}


@app.get("/api/system/lid-switch")
async def lid_switch_status():
    """蓋閉じスリープ抑止の状態を返す。"""
    return _lid_switch_state()


@app.post("/api/system/lid-switch")
async def lid_switch_set(req: Request):
    """蓋閉じスリープ抑止の有効/無効を切り替える。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    # 文字列 "false"/"0" 等も許容する
    if isinstance(enable, str):
        enable = enable.strip().lower() not in ("false", "0", "no", "off", "disable")
    enable = bool(enable)
    if enable:
        cmd = (
            f"{_sudo('mkdir -p ' + shlex.quote(os.path.dirname(LID_SWITCH_DROPIN)))}"
            f" && printf %s {shlex.quote(LID_SWITCH_CONTENT)} | {_sudo('tee ' + shlex.quote(LID_SWITCH_DROPIN))} >/dev/null"
            f" && {_sudo('systemctl restart systemd-logind')}"
        )
        r = await run_cmd(cmd, timeout=60)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"設定に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}"}
        return {"success": True,
                "message": "有効にしました。蓋を閉じてもスリープしません (systemd-logind を再起動済み)。",
                **_lid_switch_state()}
    else:
        cmd = (
            f"{_sudo('rm -f ' + shlex.quote(LID_SWITCH_DROPIN))}"
            f" && {_sudo('systemctl restart systemd-logind')}"
        )
        r = await run_cmd(cmd, timeout=60)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"無効化に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}"}
        return {"success": True,
                "message": "無効にしました。蓋を閉じると通常通りスリープします。",
                **_lid_switch_state()}


# --- 8.6b 画面をブランクにしない設定 (Xfce power manager + X11 DPMS) ---
# xfce4-power-manager の消灯設定を無効化し、X11 側の DPMS / スクリーンセーバーも
# オフにする。ログイン時に再適用されるよう autostart も置く。
NO_BLANK_PROPS = (
    ("dpms-enabled", "bool", "false"),
    ("blank-on-ac", "int", "0"),
    ("blank-on-battery", "int", "0"),
    ("dpms-on-ac-sleep", "int", "0"),
    ("dpms-on-ac-off", "int", "0"),
    ("dpms-on-battery-sleep", "int", "0"),
    ("dpms-on-battery-off", "int", "0"),
)
NO_BLANK_SCRIPT_CONTENT = """#!/bin/bash
export DISPLAY="${DISPLAY:-:0}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=/run/user/$(id -u)/bus}"

# xfce4-power-manager
P=/xfce4-power-manager
for kv in \\
  "dpms-enabled bool false" \\
  "blank-on-ac int 0" \\
  "blank-on-battery int 0" \\
  "dpms-on-ac-sleep int 0" \\
  "dpms-on-ac-off int 0" \\
  "dpms-on-battery-sleep int 0" \\
  "dpms-on-battery-off int 0"; do
  set -- $kv
  xfconf-query -c xfce4-power-manager -p "$P/$1" -t "$2" -s "$3" 2>/dev/null \\
    || xfconf-query -c xfce4-power-manager -p "$P/$1" -n -t "$2" -s "$3" 2>&1 | sed "s/^/[$1] /"
done

# X11 側
xset s off
xset -dpms
xset s noblank
xset q | grep -A3 -E 'Screen Saver|DPMS'

# スクリーンセーバー/ロッカーの有無
pgrep -a -f 'xfce4-screensaver|light-locker|xscreensaver' || echo "screensaver: none running"
"""
NO_BLANK_AUTOSTART_CONTENT = (
    "[Desktop Entry]\n"
    "Type=Application\n"
    "Name=Disable screen blanking\n"
    "Exec=sh -c 'xset s off; xset -dpms; xset s noblank'\n"
    "Terminal=false\n"
)


def _no_blank_paths(home: str) -> tuple[str, str]:
    return (
        os.path.join(home, "no-blank.sh"),
        os.path.join(home, ".config", "autostart", "no-blank.desktop"),
    )


async def _no_blank_write_file(username: str, path: str, content: str) -> bool:
    """対象ユーザーとしてファイルに内容を書き込む (所有者もそのユーザーになる)。"""
    directory = os.path.dirname(path)
    cmd = (
        f"{_as_user_cmd(username, 'mkdir -p ' + shlex.quote(directory))}"
        f" && printf %s {shlex.quote(content)} | "
        f"{_as_user_cmd(username, 'tee ' + shlex.quote(path))} >/dev/null"
    )
    r = await run_cmd(cmd, timeout=30)
    return r["returncode"] == 0


def _no_blank_session_cmd(username: str, uid: int, inner: str) -> str:
    """ユーザーセッションの環境変数を補って、対象ユーザーとしてシェルを実行する。"""
    env = (
        f"DISPLAY=${{DISPLAY:-:0}} "
        f"XDG_RUNTIME_DIR=/run/user/{uid} "
        f"DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{uid}/bus"
    )
    return _as_user_cmd(username, f"env {env} sh -c {shlex.quote(inner)}")


async def _no_blank_state() -> dict:
    """画面ブランク抑止の現在状態を返す。enabled は autostart 登録の有無。"""
    username, home, _shell = get_primary_user()
    script_path, autostart_path = _no_blank_paths(home)
    enabled = os.path.isfile(autostart_path)
    values: dict = {}
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        uid = -1
    if uid >= 0 and os.path.isdir(f"/run/user/{uid}"):
        r = await run_cmd(
            _no_blank_session_cmd(username, uid, "xfconf-query -c xfce4-power-manager -lv 2>/dev/null"),
            timeout=10,
        )
        for line in (r["stdout"] or "").splitlines():
            parts = line.rsplit(None, 1)
            if len(parts) == 2 and parts[0].startswith("/xfce4-power-manager/"):
                values[parts[0].rsplit("/", 1)[-1]] = parts[1].strip()
    if enabled:
        summary = ", ".join(f"{k}={values[k]}" for k, _t, _v in NO_BLANK_PROPS if k in values)
        detail = "有効 (画面をブランクにしません。ログイン時にも自動適用されます" + (f": {summary})" if summary else ")")
    else:
        detail = "無効 (画面がブランクになる場合があります)"
    return {
        "enabled": enabled,
        "values": values,
        "detail": detail,
        "script": script_path,
        "autostart_file": autostart_path,
        "script_installed": os.path.isfile(script_path),
    }


@app.get("/api/system/no-blank")
async def no_blank_status():
    """画面ブランク抑止の状態を返す。"""
    return await _no_blank_state()


@app.post("/api/system/no-blank")
async def no_blank_set(req: Request):
    """画面ブランク抑止の有効/無効を切り替える。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    if isinstance(enable, str):
        enable = enable.strip().lower() not in ("false", "0", "no", "off", "disable")
    enable = bool(enable)
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"success": False, "message": f"ユーザー {username} が見つかりません。"}
    script_path, autostart_path = _no_blank_paths(home)
    if enable:
        if not await _no_blank_write_file(username, script_path, NO_BLANK_SCRIPT_CONTENT):
            return {"success": False, "message": "no-blank.sh の配置に失敗しました。", **await _no_blank_state()}
        r = await run_cmd(_as_user_cmd(username, f"chmod 0755 {shlex.quote(script_path)}"), timeout=30)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"no-blank.sh の実行権限付与に失敗しました: {(r['stderr'] or r['stdout']).strip()[:300]}"}
        await _no_blank_write_file(username, autostart_path, NO_BLANK_AUTOSTART_CONTENT)
        r = await run_cmd(_no_blank_session_cmd(username, uid, shlex.quote(script_path)), timeout=60)
        output = ((r["stdout"] or "") + (r["stderr"] or "")).strip()
        if r["returncode"] != 0 and not output:
            return {"success": False, "message": "no-blank.sh の実行に失敗しました。", **await _no_blank_state()}
        return {"success": True,
                "message": "有効にしました。画面をブランクにしない設定を適用しました (ログイン時にも自動適用されます)。",
                "output": output[-2000:],
                **await _no_blank_state()}
    # 無効化: autostart とスクリプトを削除し、xfconf プロパティと X11 側を元に戻す
    await run_cmd(_as_user_cmd(username, f"rm -f {shlex.quote(autostart_path)} {shlex.quote(script_path)}"), timeout=30)
    removes = "; ".join(
        f"xfconf-query -c xfce4-power-manager -p /xfce4-power-manager/{key} -r 2>/dev/null; true"
        for key, _t, _v in NO_BLANK_PROPS
    )
    r = await run_cmd(
        _no_blank_session_cmd(username, uid, removes + "; xset s on; xset +dpms; xset s blank; true"),
        timeout=60,
    )
    if r["returncode"] != 0:
        return {"success": False,
                "message": f"無効化に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}",
                **await _no_blank_state()}
    return {"success": True,
            "message": "無効にしました。画面のブランクは通常通り動作します。",
            **await _no_blank_state()}


# --- 設定: 空のパスワードキーリング作成 ---
# 参考: hirogura.com/post/80137#hg-toc-3
# 空パスワードの Default keyring を作成してデフォルトに指定する。
# 既存のキーリングは上書きせず、既存の default 指定は default.bak へ退避する。
def _empty_keyring_state() -> dict:
    username, home, _shell = get_primary_user()
    keyrings_dir = os.path.join(home, ".local", "share", "keyrings")
    keyring_path = os.path.join(keyrings_dir, "Default_keyring.keyring")
    default_path = os.path.join(keyrings_dir, "default")
    default_value = ""
    try:
        with open(default_path, encoding="utf-8", errors="replace") as fp:
            default_value = fp.read().strip()
    except OSError:
        pass
    exists = os.path.isfile(keyring_path)
    created = exists and default_value == "Default_keyring"
    if created:
        detail = "作成済み (Default keyring がデフォルトに指定されています)"
    elif exists:
        detail = f"キーリングはありますが、デフォルト指定は {default_value or '未設定'} です"
    else:
        detail = "未作成 (自動ログイン環境でキーリングのパスワード入力を求められる場合があります)"
    return {
        "created": created,
        "keyring_exists": exists,
        "default": default_value,
        "detail": detail,
        "keyrings_dir": keyrings_dir,
    }


@app.get("/api/system/empty-keyring")
async def empty_keyring_status():
    """空のパスワードキーリングの作成状態を返す。"""
    return _empty_keyring_state()


@app.post("/api/system/empty-keyring")
async def empty_keyring_create():
    """空パスワードの Default keyring を作成してデフォルトに指定する。"""
    import shutil as _shutil
    import time as _time
    username, home, _shell = get_primary_user()
    keyrings_dir = os.path.join(home, ".local", "share", "keyrings")
    keyring_path = os.path.join(keyrings_dir, "Default_keyring.keyring")
    default_path = os.path.join(keyrings_dir, "default")
    try:
        os.makedirs(keyrings_dir, exist_ok=True)
        os.chmod(keyrings_dir, 0o700)
        _chown_user(keyrings_dir, username)
        created_file = False
        if not os.path.isfile(keyring_path):
            content = (
                "[keyring]\n"
                "display-name=Default keyring\n"
                f"ctime={int(_time.time())}\n"
                "mtime=0\n"
                "lock-on-idle=false\n"
                "lock-after=false\n"
            )
            with open(keyring_path, "w", encoding="utf-8") as fp:
                fp.write(content)
            os.chmod(keyring_path, 0o600)
            _chown_user(keyring_path, username)
            created_file = True
        # 既存の default 指定を退避してから Default_keyring を指定する
        # (既存の default.bak は上書きしない)
        if os.path.isfile(default_path) and not os.path.isfile(default_path + ".bak"):
            _shutil.copyfile(default_path, default_path + ".bak")
            os.chmod(default_path + ".bak", 0o600)
            _chown_user(default_path + ".bak", username)
        with open(default_path, "w", encoding="utf-8") as fp:
            fp.write("Default_keyring")
        os.chmod(default_path, 0o600)
        _chown_user(default_path, username)
    except OSError as e:
        return {"success": False, "message": f"キーリング作成に失敗しました: {e}",
                **_empty_keyring_state()}
    message = (
        "空のパスワードキーリングを作成してデフォルトに指定しました。再起動してください。"
        if created_file else
        "既存のキーリングは上書きせず、デフォルト指定だけ行いました。再起動してください。"
    )
    return {"success": True, "message": message, **_empty_keyring_state()}


# --- 設定: 起動ログを表示する (GRUB quiet splash の着脱) ---
# GRUB_CMDLINE_LINUX_DEFAULT から quiet / splash を外すと、起動時に
# カーネルと systemd のログがそのまま表示される (Esc 不要)。
# resume=UUID=... など他のパラメータは保持する。
GRUB_DEFAULT_FILE = "/etc/default/grub"
_BOOT_LOG_TOKENS = ("quiet", "splash")


def _grub_cmdline_default(text: str):
    """GRUB_CMDLINE_LINUX_DEFAULT の (値, クォート文字) を返す。無ければ (None, "'")。"""
    val = None
    quote = "'"
    for line in (text or "").splitlines():
        s = line.strip()
        if s.startswith("#"):
            continue
        m = re.match(r"^GRUB_CMDLINE_LINUX_DEFAULT\s*=\s*(['\"])(.*)\1\s*$", s)
        if m:
            quote, val = m.group(1), m.group(2)
    return val, quote


def _boot_log_state() -> dict:
    try:
        with open(GRUB_DEFAULT_FILE, encoding="utf-8", errors="replace") as f:
            text = f.read()
    except OSError:
        text = ""
    val, _quote = _grub_cmdline_default(text)
    tokens = (val or "").split()
    enabled = val is not None and not any(t in tokens for t in _BOOT_LOG_TOKENS)
    if val is None:
        detail = "GRUB_CMDLINE_LINUX_DEFAULT が見つかりません"
    elif enabled:
        detail = f"表示する (GRUB_CMDLINE_LINUX_DEFAULT={val!r})"
    else:
        detail = f"表示しない (quiet/splash あり: {val!r})"
    return {"enabled": enabled, "cmdline": val, "detail": detail}


@app.get("/api/system/boot-log")
async def boot_log_status():
    """起動ログ表示の状態を返す。"""
    return _boot_log_state()


@app.post("/api/system/boot-log")
async def boot_log_set(req: Request):
    """起動ログ表示の有効/無効を切り替える (update-grub まで実行)。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    if isinstance(enable, str):
        enable = enable.strip().lower() not in ("false", "0", "no", "off", "disable")
    enable = bool(enable)
    try:
        with open(GRUB_DEFAULT_FILE, encoding="utf-8", errors="replace") as f:
            text = f.read()
    except OSError as e:
        return {"success": False, "message": f"{GRUB_DEFAULT_FILE} を読めません: {e}",
                **_boot_log_state()}
    val, quote = _grub_cmdline_default(text)
    if val is None:
        return {"success": False,
                "message": "GRUB_CMDLINE_LINUX_DEFAULT が見つかりません",
                **_boot_log_state()}
    tokens = [t for t in val.split() if t not in _BOOT_LOG_TOKENS]
    if not enable:
        tokens = list(_BOOT_LOG_TOKENS) + tokens
    new_val = " ".join(tokens)
    new_line = f"GRUB_CMDLINE_LINUX_DEFAULT={quote}{new_val}{quote}"
    new_text = re.sub(
        r"^GRUB_CMDLINE_LINUX_DEFAULT\s*=\s*(['\"]).*\1\s*$",
        lambda _m: new_line, text, flags=re.M)
    # 書き換え前にバックアップし、update-grub まで行う
    cmd = (
        f"{_sudo('cp -a ' + shlex.quote(GRUB_DEFAULT_FILE) + ' ' + shlex.quote(GRUB_DEFAULT_FILE + '.bak-debianui'))}"
        f" && printf %s {shlex.quote(new_text)} | {_sudo('tee ' + shlex.quote(GRUB_DEFAULT_FILE))} >/dev/null"
        f" && {_sudo('update-grub')}"
    )
    r = await run_cmd(cmd, timeout=120)
    if r["returncode"] != 0:
        return {"success": False,
                "message": f"設定に失敗しました: {(r['stderr'] or r['stdout']).strip()[:500]}",
                **_boot_log_state()}
    message = ("起動ログを表示するようにしました。次回起動から反映されます。"
               if enable else
               "起動ログを表示しないようにしました (quiet splash)。次回起動から反映されます。")
    return {"success": True, "message": message, **_boot_log_state()}


# --- 設定: スタンバイ復帰時にロックしない (light-locker) ---
# light-locker は既定でサスペンド時にロックする。ユーザー側 autostart の
# Exec に --no-lock-on-suspend を付けると復帰時にロック画面へ戻らない。
LIGHT_LOCKER_SYSTEM = "/etc/xdg/autostart/light-locker.desktop"


def _suspend_lock_paths(home: str) -> str:
    return os.path.join(home, ".config", "autostart", "light-locker.desktop")


def _suspend_lock_state() -> dict:
    username, home, _shell = get_primary_user()
    user_file = _suspend_lock_paths(home)
    text = ""
    for path in (user_file, LIGHT_LOCKER_SYSTEM):
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                text = f.read()
            break
        except OSError:
            continue
    installed = os.path.isfile(LIGHT_LOCKER_SYSTEM) or bool(text)
    enabled = "--no-lock-on-suspend" in text
    if not installed:
        detail = "light-locker が見つかりません"
    elif enabled:
        detail = "有効 (スタンバイ復帰時にロック画面へ戻りません)"
    else:
        detail = "無効 (スタンバイ復帰時にロック画面が表示されます)"
    return {"enabled": enabled, "installed": installed, "detail": detail}


@app.get("/api/system/suspend-lock")
async def suspend_lock_status():
    """スタンバイ復帰時ロック抑止の状態を返す。"""
    return _suspend_lock_state()


@app.post("/api/system/suspend-lock")
async def suspend_lock_set(req: Request):
    """スタンバイ復帰時ロック抑止の有効/無効を切り替える。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    if isinstance(enable, str):
        enable = enable.strip().lower() not in ("false", "0", "no", "off", "disable")
    enable = bool(enable)
    username, home, _shell = get_primary_user()
    user_file = _suspend_lock_paths(home)
    text = ""
    for path in (user_file, LIGHT_LOCKER_SYSTEM):
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                text = f.read()
            break
        except OSError:
            continue
    if not text:
        return {"success": False, "message": "light-locker が見つかりません",
                **_suspend_lock_state()}
    lines = []
    for line in text.splitlines():
        if line.startswith("Exec=") and "light-locker" in line:
            line = line.replace(" --no-lock-on-suspend", "")
            if enable:
                line = line.rstrip() + " --no-lock-on-suspend"
        lines.append(line)
    if not await _no_blank_write_file(username, user_file, "\n".join(lines) + "\n"):
        return {"success": False, "message": "autostart の書き込みに失敗しました",
                **_suspend_lock_state()}
    message = ("有効にしました。次回ログインからスタンバイ復帰時にロック画面へ戻りません。"
               if enable else
               "無効にしました。次回ログインからスタンバイ復帰時にロック画面が表示されます。")
    return {"success": True, "message": message, **_suspend_lock_state()}


# --- 設定: 画面を閉じたらサスペンド (Xfce電源管理 + systemd-logind) ---
# xfce4-power-manager の lid-action (1=サスペンド) を AC/バッテリー両方に設定し、
# logind 側にも drop-in で明示する。「蓋閉じでもスリープしない」(ignore) とは
# 排他なので、有効化時はそちらの drop-in を取り除く。
LID_SUSPEND_DROPIN = "/etc/systemd/logind.conf.d/lid-suspend.conf"
LID_SUSPEND_CONTENT = (
    "[Login]\n"
    "HandleLidSwitch=suspend\n"
    "HandleLidSwitchExternalPower=suspend\n"
)
_LID_SUSPEND_PROPS = ("lid-action-on-ac", "lid-action-on-battery")


async def _lid_suspend_state() -> dict:
    username, home, _shell = get_primary_user()
    values: dict = {}
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        uid = -1
    if uid >= 0 and os.path.isdir(f"/run/user/{uid}"):
        for prop in _LID_SUSPEND_PROPS:
            r = await run_cmd(_no_blank_session_cmd(
                username, uid,
                f"xfconf-query -c xfce4-power-manager -p /xfce4-power-manager/{prop} 2>/dev/null"),
                timeout=10)
            values[prop] = (r["stdout"] or "").strip()
    enabled = all(values.get(p) == "1" for p in _LID_SUSPEND_PROPS)
    detail = ("有効 (画面を閉じるとサスペンドに入ります。AC/バッテリー両方)"
              if enabled else
              "無効 (画面を閉じてもサスペンドに入らない場合があります)")
    return {"enabled": enabled, "values": values, "detail": detail}


@app.get("/api/system/lid-suspend")
async def lid_suspend_status():
    """蓋閉じサスペンドの状態を返す。"""
    return await _lid_suspend_state()


@app.post("/api/system/lid-suspend")
async def lid_suspend_set(req: Request):
    """蓋閉じサスペンドの有効/無効を切り替える。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    if isinstance(enable, str):
        enable = enable.strip().lower() not in ("false", "0", "no", "off", "disable")
    enable = bool(enable)
    username, home, _shell = get_primary_user()
    try:
        uid = pwd.getpwnam(username).pw_uid
    except KeyError:
        return {"success": False, "message": f"ユーザー {username} が見つかりません。",
                **await _lid_suspend_state()}
    if enable:
        sets = "; ".join(
            f"xfconf-query -c xfce4-power-manager -p /xfce4-power-manager/{p} -n -t uint -s 1"
            for p in _LID_SUSPEND_PROPS)
        r = await run_cmd(_no_blank_session_cmd(username, uid, sets), timeout=30)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"xfconf の設定に失敗しました: {(r['stderr'] or r['stdout']).strip()[:300]}",
                    **await _lid_suspend_state()}
        cmd = (
            f"{_sudo('mkdir -p ' + shlex.quote(os.path.dirname(LID_SUSPEND_DROPIN)))}"
            f" && printf %s {shlex.quote(LID_SUSPEND_CONTENT)} | {_sudo('tee ' + shlex.quote(LID_SUSPEND_DROPIN))} >/dev/null"
            f" && {_sudo('rm -f ' + shlex.quote(LID_SWITCH_DROPIN))}"
            f" && {_sudo('systemctl restart systemd-logind')}"
        )
        r = await run_cmd(cmd, timeout=60)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": f"logind の設定に失敗しました: {(r['stderr'] or r['stdout']).strip()[:300]}",
                    **await _lid_suspend_state()}
        return {"success": True,
                "message": "有効にしました。画面を閉じるとサスペンドに入ります。",
                **await _lid_suspend_state()}
    removes = "; ".join(
        f"xfconf-query -c xfce4-power-manager -p /xfce4-power-manager/{p} -r 2>/dev/null; true"
        for p in _LID_SUSPEND_PROPS)
    await run_cmd(_no_blank_session_cmd(username, uid, removes), timeout=30)
    cmd = (
        f"{_sudo('rm -f ' + shlex.quote(LID_SUSPEND_DROPIN))}"
        f" && {_sudo('systemctl restart systemd-logind')}"
    )
    r = await run_cmd(cmd, timeout=60)
    if r["returncode"] != 0:
        return {"success": False,
                "message": f"無効化に失敗しました: {(r['stderr'] or r['stdout']).strip()[:300]}",
                **await _lid_suspend_state()}
    return {"success": True,
            "message": "無効にしました。蓋閉じ動作は既定に戻ります。",
            **await _lid_suspend_state()}


# --- 8.7 セキュリティ設定 (SSH) ---
# SSH の 22 番ポートは Tailscale のアドレス範囲からのみ許可するか、
# サービスごと無効化する。
SSH_TAILNET_V4 = "100.64.0.0/10"
SSH_TAILNET_V6 = "fd7a:115c:a1e0::/48"


async def _security_status() -> dict:
    """SSH のサービス／ソケット状態と UFW 許可状態を返す。"""
    # Debian/Ubuntu は ssh.socket による socket activation が使われる場合がある。
    # ssh.service が停止していても ssh.socket が 22 番を待受し続けるため、
    # どちらかが有効なら SSH は有効とみなす。
    (svc_active, svc_enabled, sock_active, sock_enabled) = await asyncio.gather(*[
        run_cmd("systemctl is-active ssh 2>/dev/null", timeout=10),
        run_cmd("systemctl is-enabled ssh 2>/dev/null", timeout=10),
        run_cmd("systemctl is-active ssh.socket 2>/dev/null", timeout=10),
        run_cmd("systemctl is-enabled ssh.socket 2>/dev/null", timeout=10),
    ])
    ssh_socket_active = sock_active["stdout"].strip() == "active"
    ssh_socket_enabled = sock_enabled["stdout"].strip() in ("enabled", "static", "indirect")
    ssh_active = svc_active["stdout"].strip() == "active" or ssh_socket_active
    ssh_enabled = svc_enabled["stdout"].strip() == "enabled" or ssh_socket_enabled

    # 日本語ロケールでは "状態: アクティブ" と出るため LC_ALL=C で統一する
    ufw_r = await run_cmd(_sudo("ufw status verbose"), timeout=15,
                          extra_env={"LC_ALL": "C", "LANG": "C"})
    ufw_ok = ufw_r["returncode"] == 0
    ufw_active = ("Status: active" in ufw_r["stdout"] or "状態: アクティブ" in ufw_r["stdout"]) if ufw_ok else False
    lines = ufw_r["stdout"].splitlines() if ufw_ok else []
    ssh_anywhere = any(re.match(r"^\s*22(?:\s+\(v6\))?\s+ALLOW IN\s+Anywhere", line) for line in lines)
    ssh_tailnet = any(
        "ALLOW IN" in line and "22" in line
        and (SSH_TAILNET_V4 in line or SSH_TAILNET_V6 in line)
        for line in lines
    )
    return {
        "ufw_ok": ufw_ok,
        "ufw_active": ufw_active,
        "ssh": {
            "active": ssh_active,
            "enabled": ssh_enabled,
            "socket_active": ssh_socket_active,
            "socket_enabled": ssh_socket_enabled,
            "firewall_anywhere": ssh_anywhere,
            "firewall_tailnet": ssh_tailnet,
            "firewall": "anywhere" if ssh_anywhere else ("tailnet" if ssh_tailnet else "none"),
        },
    }


@app.get("/api/system/security")
async def security_status():
    """セキュリティ関連設定の現在状態を返す。"""
    return await _security_status()


@app.post("/api/system/security/ssh-tailnet")
async def security_ssh_tailnet():
    """SSH (22) の UFW 許可を Tailnet 内限定に変更する。"""
    before = await _security_status()
    if not before["ufw_ok"]:
        return {"success": False,
                "message": "UFW が導入されていないため実行できません。先に ufw をインストールしてください (sudo apt-get install -y ufw)。",
                **before}
    if before["ssh"]["firewall"] == "tailnet":
        return {"success": True,
                "message": "SSH は既に Tailnet 内限定です。", **before}

    # ufw delete allow 22 は IPv4 / IPv6 の両方のルールを削除する。
    await run_cmd(_sudo("ufw delete allow 22"), timeout=30)
    added = []
    for network in (SSH_TAILNET_V4, SSH_TAILNET_V6):
        added.append(await run_cmd(
            _sudo(f"ufw allow from {network} to any port 22 proto tcp comment 'debian-ui SSH tailnet only'"),
            timeout=30,
        ))
    failed = [r for r in added if r["returncode"] != 0]
    if failed:
        err = (failed[0]["stderr"] or failed[0]["stdout"]).strip()[:500]
        return {"success": False, "message": f"UFW ルールの変更に失敗しました: {err}",
                **await _security_status()}

    # ルールを追加しても UFW が無効では意味がないため有効化する。
    # --force で確認プロンプトを回避する。
    ufw_note = ""
    if not (await _security_status())["ufw_active"]:
        enabled = await run_cmd(_sudo("ufw --force enable"), timeout=30)
        if enabled["returncode"] != 0:
            err = (enabled["stderr"] or enabled["stdout"]).strip()[:500]
            return {"success": False, "message": f"UFW の有効化に失敗しました: {err}",
                    **await _security_status()}
        ufw_note = " UFW も有効化しました。"

    return {"success": True,
            "message": f"SSH を Tailnet 内 ({SSH_TAILNET_V4} / {SSH_TAILNET_V6}) 限定に変更しました。{ufw_note}",
            **await _security_status()}


@app.post("/api/system/security/ssh-disable")
async def security_ssh_disable():
    """ssh.service と ssh.socket を停止・無効化し、UFW の SSH 許可も削除する。"""
    # ssh.socket (socket activation) を止めないと、
    # ssh.service が停止していても 22 番を待受し続ける。
    # Debian は ssh.service 常駐が既定 (ssh.socket は無効) だが、
    # socket activation が有効化されている環境でも待受が残らないよう両方止める。
    # service もマスクしないと手動起動や依存関係で立ち上がる余地が残る。
    steps = [
        _sudo("systemctl stop ssh.socket ssh"),
        _sudo("systemctl disable ssh.socket ssh"),
        _sudo("systemctl mask ssh.socket ssh"),
    ]
    for cmd in steps:
        r = await run_cmd(cmd, timeout=30)
        if r["returncode"] != 0:
            err = (r["stderr"] or r["stdout"]).strip()[:500]
            return {"success": False, "message": f"SSH の無効化に失敗しました: {err}",
                    **await _security_status()}

    # Debian では UFW が入っていないことが多いため、無ければ許可削除をスキップする
    ufw_note = "UFW 許可削除"
    if (await _security_status())["ufw_ok"]:
        await run_cmd(_sudo("ufw delete allow 22"), timeout=30)
        for network in (SSH_TAILNET_V4, SSH_TAILNET_V6):
            await run_cmd(
                _sudo(f"ufw delete allow from {network} to any port 22 proto tcp"),
                timeout=30,
            )
    else:
        ufw_note = "UFW 未導入のため許可削除はスキップ"
    return {"success": True,
            "message": f"SSH を無効化しました (ssh.service / ssh.socket 停止・自動起動無効・マスク、{ufw_note})。",
            **await _security_status()}


# --- 8.8 Bing壁紙 (1日1回 Bing の今日の画像でデスクトップ壁紙を更新) ---
# Snap 版 BingWall は動作が重いため、cron + シェルスクリプトで軽量に実現する。
# リポジトリ同梱の bing-wallpaper.sh を /usr/local/bin へ置き、
# /etc/cron.d/bing-wallpaper で毎日 07:30 と PC 起動時 (@reboot) に root として実行する。
# あわせてログイン時の autostart (~/.config/autostart/bing-wallpaper.desktop) から
# 本人としても実行される。壁紙の適用は Xfce (xfconf-query) を優先し、
# 画像は ~/Pictures/bing-wallpaper.jpg に保存する。
# スクリプト側で本日分の取得済みを判定するため、1日1回取得は維持される。
BING_WP_REPO_SCRIPT = str(BASE_DIR / "bing-wallpaper.sh")
BING_WP_SCRIPT = "/usr/local/bin/bing-wallpaper"
BING_WP_CRON = "/etc/cron.d/bing-wallpaper"
BING_WP_CRON_CONTENT = (
    "# /etc/cron.d/bing-wallpaper -- debian-UI が管理しています (v1.1.4)\n"
    "# 毎日 07:30 と PC 起動時に Bing の今日の画像を取得しデスクトップ壁紙に設定します\n"
    "# (その日の画像を取得済みの場合はスクリプト側でダウンロードをスキップします)\n"
    "SHELL=/bin/bash\n"
    "PATH=/usr/local/sbin:/usr/local/bin:/sbin:/bin:/usr/sbin:/usr/bin\n"
    "30 7 * * * root /usr/local/bin/bing-wallpaper\n"
    "@reboot root /usr/local/bin/bing-wallpaper\n"
)
BING_WP_AUTOSTART_NAME = "bing-wallpaper.desktop"


def _bing_wp_autostart_path(home: str) -> str:
    return os.path.join(home, ".config", "autostart", BING_WP_AUTOSTART_NAME)


def _bing_wp_autostart_content(username: str) -> str:
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        "Name=Bing Wallpaper\n"
        f"Exec=sh -c 'sleep 5; {BING_WP_SCRIPT} {username}'\n"
        "Terminal=false\n"
        "X-GNOME-Autostart-enabled=true\n"
    )


async def _bing_wp_write_autostart(username: str, home: str) -> bool:
    """ログイン時自動実行の autostart ファイルを対象ユーザーとして書き込む。"""
    if not re.fullmatch(r"[A-Za-z0-9._-]+", username or ""):
        return False
    path = _bing_wp_autostart_path(home)
    content = _bing_wp_autostart_content(username)
    try:
        with open(path, encoding="utf-8") as f:
            if f.read() == content:
                return True
    except OSError:
        pass
    autostart_dir = os.path.dirname(path)
    cmd = (
        f"{_as_user_cmd(username, 'mkdir -p ' + shlex.quote(autostart_dir))}"
        f" && printf %s {shlex.quote(content)} | "
        f"{_as_user_cmd(username, 'tee ' + shlex.quote(path))} >/dev/null"
    )
    r = await run_cmd(cmd, timeout=30)
    return r["returncode"] == 0


async def _bing_wp_remove_autostart(username: str, home: str) -> bool:
    """ログイン時自動実行の autostart ファイルを削除する。"""
    path = _bing_wp_autostart_path(home)
    r = await run_cmd(_as_user_cmd(username, f"rm -f {shlex.quote(path)}"), timeout=30)
    return r["returncode"] == 0


async def _bing_wp_status() -> dict:
    """Bing壁紙の現在状態を返す。enabled は cron 登録の有無。"""
    username, home, _shell = get_primary_user()
    cron_text = ""
    try:
        with open(BING_WP_CRON, encoding="utf-8", errors="replace") as f:
            cron_text = f.read()
    except OSError:
        pass
    enabled = BING_WP_SCRIPT in cron_text
    script_installed = os.path.isfile(BING_WP_SCRIPT) and os.access(BING_WP_SCRIPT, os.X_OK)

    # 同梱スクリプトが未導入、または更新されている場合は最新版を導入する
    needs_script_install = not script_installed
    if not needs_script_install and os.path.isfile(BING_WP_REPO_SCRIPT):
        try:
            with open(BING_WP_REPO_SCRIPT, "rb") as f_repo, open(BING_WP_SCRIPT, "rb") as f_inst:
                needs_script_install = f_repo.read() != f_inst.read()
        except OSError:
            needs_script_install = True
    if needs_script_install and os.path.isfile(BING_WP_REPO_SCRIPT):
        r = await run_cmd(_sudo(f"install -m 0755 '{BING_WP_REPO_SCRIPT}' '{BING_WP_SCRIPT}'"), timeout=30)
        script_installed = r["returncode"] == 0 and os.path.isfile(BING_WP_SCRIPT)

    # 旧バージョンで登録された cron 定義 (起動時取得なし) を最新へ更新する
    if enabled and cron_text != BING_WP_CRON_CONTENT:
        r = await run_cmd(
            f"{_sudo('mkdir -p /etc/cron.d')}"
            f" && printf %s {shlex.quote(BING_WP_CRON_CONTENT)} | {_sudo('tee ' + shlex.quote(BING_WP_CRON))} >/dev/null",
            timeout=30,
        )
        if r["returncode"] == 0:
            cron_text = BING_WP_CRON_CONTENT

    # 有効時はログイン時自動実行 (autostart) も最新状態に揃える
    autostart_file = _bing_wp_autostart_path(home)
    if enabled:
        await _bing_wp_write_autostart(username, home)
    autostart_installed = os.path.isfile(autostart_file)

    img_file = os.path.join(home, "Pictures", "bing-wallpaper.jpg")
    info_file = os.path.join(home, ".cache/bing-wallpaper/info.txt")
    img_exists = os.path.isfile(img_file)
    img_mtime = ""
    if img_exists:
        try:
            img_mtime = datetime.fromtimestamp(os.path.getmtime(img_file)).strftime("%Y-%m-%d %H:%M")
        except OSError:
            pass
    img_title = ""
    img_copyright = ""
    if os.path.isfile(info_file):
        try:
            with open(info_file, encoding="utf-8", errors="replace") as f:
                for line in f:
                    if line.startswith("title: "):
                        img_title = line[7:].strip()
                    elif line.startswith("copyright: "):
                        img_copyright = line[11:].strip()
        except OSError:
            pass

    current_uri = ""
    pw = None
    try:
        pw = pwd.getpwnam(username)
    except KeyError:
        pw = None
    if pw and os.path.isdir(f"/run/user/{pw.pw_uid}"):
        env = (
            f"XDG_RUNTIME_DIR=/run/user/{pw.pw_uid} "
            f"DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{pw.pw_uid}/bus"
        )
        # Xfce: xfconf に設定されている last-image を優先する
        r = await run_cmd(
            _as_user_cmd(username,
                         f"env {env} xfconf-query -c xfce4-desktop -lv 2>/dev/null"),
            timeout=10,
        )
        for line in (r["stdout"] or "").splitlines():
            if "/last-image" not in line:
                continue
            candidate = line.rsplit(None, 1)[-1].strip().strip("'\"") if line.split() else ""
            if candidate and os.path.isfile(candidate):
                current_uri = candidate
                break
        if not current_uri:
            r = await run_cmd(
                _as_user_cmd(username,
                             f"env {env} gsettings get org.gnome.desktop.background picture-uri 2>/dev/null"),
                timeout=10,
            )
            if r["returncode"] == 0:
                current_uri = r["stdout"].strip().strip("'\"")
    if not current_uri and img_exists and enabled:
        current_uri = f"file://{img_file}"

    detail = "有効 (ログイン時・毎日 07:30 と PC 起動時に、その日の画像を未取得なら取得して壁紙に設定)" if enabled else "無効 (cron 未登録)"
    return {
        "enabled": enabled,
        "script_installed": script_installed,
        "user": username,
        "target": img_file,
        "img_exists": img_exists,
        "img_mtime": img_mtime,
        "img_title": img_title,
        "img_copyright": img_copyright,
        "current_uri": current_uri,
        "detail": detail,
        "cron_file": BING_WP_CRON,
        "script": BING_WP_SCRIPT,
        "autostart_file": autostart_file,
        "autostart_installed": autostart_installed,
    }


@app.get("/api/apps/bing-wallpaper")
async def bing_wallpaper_status():
    """Bing壁紙の状態 (cron 登録・画像ファイル・現行壁紙) を返す。"""
    return await _bing_wp_status()


@app.post("/api/apps/bing-wallpaper")
async def bing_wallpaper_set(req: Request):
    """Bing壁紙 cron の有効/無効を切り替える。"""
    data = await _get_json(req)
    enable = data.get("enable", True)
    if not os.path.isfile(BING_WP_REPO_SCRIPT):
        return {"success": False, "message": "bing-wallpaper.sh がリポジトリに見つかりません", **await _bing_wp_status()}
    r = await run_cmd(_sudo(f"install -m 0755 '{BING_WP_REPO_SCRIPT}' '{BING_WP_SCRIPT}'"), timeout=30)
    if r["returncode"] != 0:
        return {"success": False, "message": "スクリプトの導入に失敗しました: " + (r["stderr"] or r["stdout"]).strip()[:300],
                **await _bing_wp_status()}
    username, home, _shell = get_primary_user()
    if enable:
        cmd = (f"{_sudo('mkdir -p /etc/cron.d')}"
               f" && printf %s {shlex.quote(BING_WP_CRON_CONTENT)} | {_sudo('tee ' + shlex.quote(BING_WP_CRON))} >/dev/null")
        r = await run_cmd(cmd, timeout=30)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": "cron 登録に失敗しました: " + (r["stderr"] or r["stdout"]).strip()[:300],
                    **await _bing_wp_status()}
        # ログイン時自動実行も入れる (失敗しても cron 側で毎日取得される)
        await _bing_wp_write_autostart(username, home)
        msg = "有効にしました。ログイン時・毎日 07:30 と PC 起動時に、その日の画像を未取得なら取得して壁紙に設定します。"
    else:
        r = await run_cmd(_sudo(f"rm -f {shlex.quote(BING_WP_CRON)}"), timeout=30)
        if r["returncode"] != 0:
            return {"success": False,
                    "message": "cron 削除に失敗しました: " + (r["stderr"] or r["stdout"]).strip()[:300],
                    **await _bing_wp_status()}
        await _bing_wp_remove_autostart(username, home)
        msg = "無効にしました。cron とログイン時の自動実行を削除しました (追加された壁紙画像はそのまま残ります)。"
    return {"success": True, "message": msg, **await _bing_wp_status()}


@app.post("/api/apps/bing-wallpaper/run")
async def bing_wallpaper_run():
    """Bing壁紙スクリプトを今すぐ 1 回実行する。"""
    username, _home, _shell = get_primary_user()
    if not username:
        return {"success": False, "message": "対象ユーザーを特定できませんでした"}
    # 手動実行では本日分を取得済みでも強制的に再取得する
    r = await run_cmd(f"{BING_WP_SCRIPT} --force", timeout=420)
    out = (r["stdout"] or "").strip()
    ok = r["returncode"] == 0 and (out.startswith("ok:") or out.startswith("warn:"))
    if r["returncode"] != 0 and not out:
        out = r["stderr"] or "スクリプトの実行に失敗しました"
    return {"success": ok, "message": out.splitlines()[0] if out else "実行完了",
            "output": out[-2000:], **await _bing_wp_status()}


@app.post("/api/debianui/restart")
async def restart_debianui():
    """Restart debian-UI service."""
    async def do_restart():
        await asyncio.sleep(0.5)
        await run_cmd(_sudo("systemctl restart debianui"), timeout=15)
    asyncio.create_task(do_restart())
    return {"success": True, "stdout": "Restarting...", "errors": ""}


# --- debian-UI self-update ---
if os.getuid() == 0:
    SERVUI_UPDATE_LOG = "/var/log/debianui-update.log"
    SERVUI_UPDATE_PID = "/run/debianui-update.pid"
else:
    SERVUI_UPDATE_LOG = f"/tmp/debianui-update-{os.getuid()}.log"
    SERVUI_UPDATE_PID = f"/tmp/debianui-update-{os.getuid()}.pid"

# 本体アップデート後に自動更新する同梱アプリ。
# インストール済み判定 (インストール先のどちらかが存在) は各 sync
# スクリプト自身の判定に合わせる。未インストールはスキップし、sync に
# 失敗しても本体アップデートは失敗扱いにしない (結果はログと
# /api/system/selfupdate/status の apps に残す)。
SERVUI_BUNDLED_APPS = (
    # (key, label, sync スクリプト, インストール先 (プライマリユーザーホーム相対), 旧インストール先)
    ("selfcode", "selfcode", "sync-selfcode.sh",
     "workspace/selfcode/selfcode-main", "/opt/lxd-data/selfcode"),
    ("easyincus", "Easy Incus", "sync-easyincus.sh",
     "workspace/easyincus/easyincus-main", "/opt/easy-incus"),
    ("selfex", "selfEx", "sync-selfex.sh",
     "workspace/selfex/selfex-main", "/opt/selfex"),
    ("vmmanager", "VMmanager", "sync-vmmanager.sh",
     "workspace/vmmanager/vmmanager-main", "/opt/vm-manage"),
)

_SERVUI_APP_SYNC_RE = re.compile(
    r"^__SERVUI_APP_SYNC__ (\S+) (success|skipped|failed) ?(.*)$", re.MULTILINE
)


def _bundled_app_sync_bash() -> str:
    """本体更新成功後に同梱4アプリを順に sync する bash スニペット。

    debianui.service は User=root のため通常は root で実行され、unit
    書き換え・サービス再起動を含む sync スクリプトを直接呼べる。非 root
    で起動している場合のみ sudo -n 経由にする (対話プロンプトで
    止まらないよう -n)。未インストールはスキップし、各アプリの失敗は
    ここで吸収するため、このスニペット自体は常に成功で終わる。
    本体 (debianui) の再起動はフロントエンドが完了後に行うため、sync は
    本体再起動より前に完了し、競合しない。
    """
    prefix = "" if IS_ROOT else "sudo -n "
    lines = [
        'echo "[debian-UI update] bundled apps sync start $(date)"',
        # sync スクリプトと同じ解決方法でプライマリユーザーのホームを
        # 求める (root 実行時は $HOME が /root になるため)。
        "_du_primary_user=$(getent passwd 1000 | cut -d: -f1 2>/dev/null || true)",
        'if [ -z "$_du_primary_user" ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then _du_primary_user="$SUDO_USER"; fi',
        'if [ -n "$_du_primary_user" ]; then _du_target_home=$(getent passwd "$_du_primary_user" | cut -d: -f6); else _du_target_home="$HOME"; fi',
        '_du_app_dir="$_du_target_home/workspace/debianui/debianui-main"',
        "sync_bundled_app() {",
        '  _du_key="$1"; _du_label="$2"; _du_script="$3"; _du_dest1="$4"; _du_dest2="$5"',
        '  if [ ! -d "$_du_dest1" ] && [ ! -d "$_du_dest2" ]; then',
        '    echo "[bundled-app] $_du_label: skipped (未インストール)"',
        '    echo "__SERVUI_APP_SYNC__ $_du_key skipped 未インストールのためスキップ"',
        "    return 0",
        "  fi",
        '  echo "[bundled-app] $_du_label: sync start"',
        f'  if {prefix}bash "$_du_script"; then',
        '    echo "[bundled-app] $_du_label: success"',
        '    echo "__SERVUI_APP_SYNC__ $_du_key success 更新しました"',
        "  else",
        "    _du_rc=$?",
        '    echo "[bundled-app] $_du_label: failed (exit $_du_rc) 本体アップデートは継続します"',
        '    echo "__SERVUI_APP_SYNC__ $_du_key failed sync失敗 (exit $_du_rc)"',
        "  fi",
        "  return 0",
        "}",
    ]
    for key, label, script, dest_rel, legacy_dest in SERVUI_BUNDLED_APPS:
        lines.append(
            "sync_bundled_app "
            + " ".join(shlex.quote(a) for a in (key, label))
            + f' "$_du_app_dir/{script}" "$_du_target_home/{dest_rel}"'
            + f" {shlex.quote(legacy_dest)}"
        )
    lines.append('echo "[debian-UI update] bundled apps sync done $(date)"')
    return "\n".join(lines)


@app.post("/api/system/selfupdate")
async def system_selfupdate():
    """Start debian-UI self-update as a detached process.

    The updater runs independently of this server, so it always finishes
    even though the files being replaced belong to the running service.
    本体更新 (setup.sh) 成功後に、インストール済みの同梱4アプリ
    (selfcode / Easy Incus / selfEx / VMmanager) も順に sync 更新する。未インストール
    はスキップし、sync 失敗でも本体アップデートは失敗扱いにしない。
    完了後はフロントエンドが自動で再起動→リフレッシュを実行する
    (同梱アプリの sync はその前に完了する)。
    """
    try:
        with open(SERVUI_UPDATE_PID, encoding="utf-8") as f:
            pid = int(f.read().strip())
        os.kill(pid, 0)
        return {"success": False, "message": "アップデートが既に実行中です"}
    except FileNotFoundError:
        pass
    except (ValueError, ProcessLookupError):
        pass
    except PermissionError:
        return {"success": False, "message": "アップデートが既に実行中です"}

    # setup.sh 側の同梱 sync ループでは4アプリを除き (二重実行防止)、
    # 本体更新成功後にここで順に実行する。setup.sh 単体実行時や旧版
    # main.py からの更新時は、setup.sh 側で4アプリも sync される。
    skip_apps = " ".join(key for key, *_ in SERVUI_BUNDLED_APPS)
    if IS_ROOT:
        setup_cmd = (f"DEBIANUI_SKIP_BUNDLED_SYNC_APPS='{skip_apps}' "
                     "bash /tmp/debianui-update/setup.sh --no-restart")
    else:
        setup_cmd = (f"sudo -n env DEBIANUI_SKIP_BUNDLED_SYNC_APPS='{skip_apps}' "
                     "bash /tmp/debianui-update/setup.sh --no-restart")

    script = "\n".join([
        "set -e",
        f"echo $$ > {SERVUI_UPDATE_PID}",
        f"trap 'rm -f {SERVUI_UPDATE_PID}' EXIT",
        f"exec > {SERVUI_UPDATE_LOG} 2>&1",
        'echo "[debian-UI update] start $(date)"',
        "rm -rf /tmp/debianui-update",
        "git clone --depth 1 https://github.com/hirogura/debianui.git /tmp/debianui-update",
        setup_cmd,
        _bundled_app_sync_bash(),
        'echo "[debian-UI update] done $(date)"',
        "echo __SERVUI_UPDATE_DONE__",
    ]) + "\n"

    await asyncio.create_subprocess_exec(
        "/bin/bash", "-c", script,
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.DEVNULL,
        stderr=asyncio.subprocess.DEVNULL,
        start_new_session=True,
    )
    return {"success": True, "message": "アップデートを開始しました"}


@app.get("/api/system/selfupdate/status")
async def system_selfupdate_status():
    """Return current self-update progress (running flag + log tail).

    apps には同梱4アプリの sync 結果 (success / skipped / failed) を
    ログのマーカーから拾って返す。マーカーが無い旧ログでは空になる。
    """
    running = False
    try:
        with open(SERVUI_UPDATE_PID, encoding="utf-8") as f:
            pid = int(f.read().strip())
        os.kill(pid, 0)
        running = True
    except Exception:
        running = False

    log_tail = ""
    done = False
    content = ""
    try:
        with open(SERVUI_UPDATE_LOG, encoding="utf-8", errors="replace") as f:
            content = f.read()
        done = "__SERVUI_UPDATE_DONE__" in content
        log_tail = content[-3000:]
    except OSError:
        pass

    apps_by_key = {}
    for m in _SERVUI_APP_SYNC_RE.finditer(content):
        apps_by_key[m.group(1)] = {
            "status": m.group(2),
            "message": m.group(3).strip(),
        }
    apps = [
        {"key": key, "label": label, **apps_by_key[key]}
        for key, label, *_ in SERVUI_BUNDLED_APPS
        if key in apps_by_key
    ]

    return {"running": running, "done": done, "log": log_tail, "apps": apps}


@app.post("/api/system/reboot")
async def reboot_system():
    """Reboot the host system."""
    async def do_reboot():
        await asyncio.sleep(1.0)
        await run_cmd(f"{_sudo('/usr/bin/systemctl reboot')} || {_sudo('/usr/sbin/reboot')} || {_sudo('/sbin/reboot')} || {_sudo('reboot')}", timeout=15)
    asyncio.create_task(do_reboot())
    return {"success": True, "message": "システムを再起動しています..."}


@app.post("/api/system/shutdown")
async def shutdown_system():
    """Shut down the host system."""
    async def do_shutdown():
        await asyncio.sleep(1.0)
        await run_cmd(f"{_sudo('/usr/bin/systemctl poweroff')} || {_sudo('/usr/sbin/poweroff')} || {_sudo('/sbin/poweroff')} || {_sudo('poweroff')}", timeout=15)
    asyncio.create_task(do_shutdown())
    return {"success": True, "message": "システムをシャットダウンしています..."}


# ============================================================
# 8. GRUB Management (based on /iso/grub-manage.sh)
# ============================================================
GRUB_CUSTOM_FILE = "/etc/grub.d/40_custom"
GRUB_BACKUP_DIR = "/root/grub-backups"
GRUB_ONCE_BAK = "/var/tmp/grub-once-default-grub.bak"
GRUB_ONCE_RESTORE = "/usr/local/sbin/grub-menu-once-restore.sh"
GRUB_ONCE_UNIT = "/etc/systemd/system/grub-menu-once-restore.service"
_GRUB_ENTRY_RE = re.compile(r"""^\s*(?:menuentry|submenu)\s+['"]([^'"]*)['"]""")
_ISO_BOOT_CANDIDATES = [
    ("casper/vmlinuz", "casper/initrd", "casper"),
    ("casper/vmlinuz.efi", "casper/initrd.lz", "casper"),
    ("live/vmlinuz", "live/initrd.img", "live"),
    ("live/vmlinuz.efi", "live/initrd.img", "live"),
    # Debian インストーラは gtk 用 initrd がグラフィカル版。テキスト版 initrd.gz だけだと
    # クラシカル (テキスト) 画面になり、途中で CD を見失うため gtk を優先する
    # (ISO 同梱の grub.cfg の "Graphical install" も gtk/initrd.gz を使う)。
    ("install.amd/vmlinuz", "install.amd/gtk/initrd.gz", "debian-installer"),
    ("install.amd/gtk/vmlinuz", "install.amd/gtk/initrd.gz", "debian-installer"),
    ("install.amd/vmlinuz", "install.amd/initrd.gz", "debian-installer"),
]


def _find_grub_cfg() -> str:
    for f in ("/boot/grub/grub.cfg", "/boot/grub2/grub.cfg", "/boot/efi/EFI/debian/grub.cfg", "/boot/efi/EFI/ubuntu/grub.cfg"):
        if os.path.isfile(f):
            return f
    return ""


async def _read_text(path: str) -> str | None:
    """Read a file, falling back to sudo cat when permission denied."""
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read()
    except PermissionError:
        res = await run_cmd(_sudo(f"cat {shlex.quote(path)}"))
        return res["stdout"] if res["returncode"] == 0 else None
    except OSError:
        return None


def _parse_grub_cfg(content: str) -> list[dict]:
    """Parse grub.cfg into entry list (mirrors grub-manage.sh parse_grub_cfg)."""
    lines = content.split("\n")

    custom_names: set[str] = set()
    in_cs = False
    begin_re = re.compile(r"^###\ BEGIN\ (.+)\ ###$")
    end_re = re.compile(r"^###\ END\ (.+)\ ###$")
    for line in lines:
        m = begin_re.match(line.strip())
        if m:
            in_cs = m.group(1).strip() == GRUB_CUSTOM_FILE
            continue
        m = end_re.match(line.strip())
        if m:
            in_cs = False
            continue
        if in_cs:
            em = _GRUB_ENTRY_RE.match(line)
            if em:
                custom_names.add(em.group(1))

    def src_of(name: str) -> str:
        return "custom" if name in custom_names else "auto"

    entries: list[dict] = []
    top_index = -1
    in_submenu = False
    sub_index = -1
    sub_top_index = -1

    for line in lines:
        if not in_submenu and re.match(r"^submenu\s", line):
            top_index += 1
            sub_top_index = top_index
            in_submenu = True
            sub_index = -1
            m = _GRUB_ENTRY_RE.match(line)
            name = m.group(1) if m else ""
            entries.append({"name": name, "class": "submenu_header",
                            "grub_id": str(top_index), "source": src_of(name)})
            continue
        if in_submenu and re.match(r"^}\s*$", line):
            in_submenu = False
            sub_top_index = -1
            continue
        if in_submenu and re.match(r"^\s+menuentry\s", line):
            sub_index += 1
            m = _GRUB_ENTRY_RE.match(line)
            name = m.group(1) if m else ""
            entries.append({"name": name, "class": "sub_entry",
                            "grub_id": f"{sub_top_index}>{sub_index}", "source": src_of(name)})
            continue
        if not in_submenu and re.match(r"^menuentry\s", line):
            top_index += 1
            m = _GRUB_ENTRY_RE.match(line)
            name = m.group(1) if m else ""
            entries.append({"name": name, "class": "toplevel",
                            "grub_id": str(top_index), "source": src_of(name)})
            continue

    return entries


async def _grub_settings() -> dict:
    result = {"default": None, "timeout": None,
              "saved_entry": None, "next_entry": None, "recordfail": None}
    txt = await _read_text("/etc/default/grub")
    if txt:
        for line in txt.splitlines():
            line = line.strip()
            if line.startswith("GRUB_DEFAULT="):
                result["default"] = line.split("=", 1)[1].strip().strip('"')
            elif line.startswith("GRUB_TIMEOUT="):
                result["timeout"] = line.split("=", 1)[1].strip().strip('"')

    for env_file in ("/boot/grub/grubenv", "/boot/grub2/grubenv"):
        if not os.path.isfile(env_file):
            continue
        res = await run_cmd(f"grub-editenv {shlex.quote(env_file)} list 2>/dev/null")
        for line in res["stdout"].splitlines():
            if "=" not in line:
                continue
            k, v = line.split("=", 1)
            if k == "saved_entry":
                result["saved_entry"] = v
            elif k == "next_entry":
                result["next_entry"] = v
            elif k == "recordfail":
                result["recordfail"] = v
        break
    return result


async def _efi_entries() -> list[dict]:
    which = await run_cmd("which efibootmgr")
    if which["returncode"] != 0:
        return []
    res = await run_cmd(_sudo("efibootmgr"), timeout=10)
    out = []
    for line in res["stdout"].splitlines():
        line = line.rstrip()
        if not line:
            continue
        out.append({"text": line, "active": line.startswith("*")})
    return out


async def _stale_grub_backups() -> list[str]:
    res = await run_cmd("find /etc/grub.d -maxdepth 1 -name '40_custom.bak.*' 2>/dev/null")
    return [l.strip() for l in res["stdout"].splitlines() if l.strip()]


@app.get("/api/grub/info")
async def grub_info():
    """Get GRUB config path, parsed entries, current settings, EFI entries."""
    cfg = _find_grub_cfg()
    content = await _read_text(cfg) if cfg else None
    entries = _parse_grub_cfg(content) if content else []
    return {
        "cfg_path": cfg,
        "custom_file": GRUB_CUSTOM_FILE,
        "entries": entries,
        "settings": await _grub_settings(),
        "efi": await _efi_entries(),
        "stale_backups": await _stale_grub_backups(),
        "next_menu_armed": os.path.isfile(GRUB_ONCE_BAK),
    }



# --- /iso 状態 (GRUB編集タブ / debian-resize 連携カード用) ---
# 状態表示のみを行い、/iso パーティションの作成予約は同梱スクリプト
# (iso-tools/debian-resize) をターミナルから実行する (破壊的操作を API 直行にしないため)。
def _iso_file_kind(name: str) -> str:
    low = name.lower()
    if low.startswith("clonezilla-live-"):
        return "clonezilla"
    if low.startswith("debian"):
        return "debian"
    if low.startswith("ubuntu"):
        return "ubuntu"
    return "iso"


async def _root_is_last_partition() -> tuple[bool | None, str, str]:
    """(ルートがディスク最後尾か, ルートのfstype, ディスクのPTTYPE)。判定不能時は None。"""
    try:
        src_res = await run_cmd("findmnt -n -o SOURCE /", timeout=5)
        root_src = _plain_block_dev(src_res["stdout"].splitlines()[0] if src_res["stdout"].splitlines() else "")
        fst_res = await run_cmd("findmnt -n -o FSTYPE /", timeout=5)
        root_fstype = fst_res["stdout"].strip()
        if not root_src.startswith("/dev/"):
            return None, root_fstype, ""
        # LVM ルートの場合は単一 PV パーティションを形状判定の対象にする
        lv_res = await run_cmd(
            f"lvs --noheadings --separator ' ' -o vg_name {shlex.quote(root_src)} 2>/dev/null", timeout=5)
        if lv_res["returncode"] == 0:
            vg_lines = [l.strip() for l in lv_res["stdout"].splitlines() if l.strip()]
            if vg_lines:
                vg_name = vg_lines[0].split()[0]
                pv_res = await run_cmd(
                    f"pvs --noheadings --select vgname={shlex.quote(vg_name)} -o pv_name 2>/dev/null",
                    timeout=5)
                pv_nodes = [l.strip() for l in pv_res["stdout"].splitlines() if l.strip()]
                if len(pv_nodes) != 1:
                    return None, root_fstype, ""
                root_src = pv_nodes[0]
        pk_res = await run_cmd(f"lsblk -ndo PKNAME {shlex.quote(root_src)}", timeout=5)
        disk_name = pk_res["stdout"].strip().splitlines()[0].strip() if pk_res["stdout"].strip() else ""
        if not disk_name:
            return None, root_fstype, ""
        pt_res = await run_cmd(f"lsblk -ndo PTTYPE /dev/{shlex.quote(disk_name)}", timeout=5)
        pttype = pt_res["stdout"].strip()
        part_name = os.path.basename(root_src)
        disk_dir = Path(f"/sys/block/{disk_name}")
        root_start = int((disk_dir / part_name / "start").read_text().strip())
        root_sectors = int((disk_dir / part_name / "size").read_text().strip())
        root_end = root_start + root_sectors - 1
        is_last = True
        for pdir in disk_dir.iterdir():
            if not (pdir / "size").is_file() or not (pdir / "start").is_file():
                continue
            pname = pdir.name
            if not (pname.startswith(f"{disk_name}p") or re.fullmatch(re.escape(disk_name) + r"[0-9]+", pname)):
                continue
            pend = int((pdir / "start").read_text().strip()) + int((pdir / "size").read_text().strip()) - 1
            if pend > root_end:
                is_last = False
                break
        return is_last, root_fstype, pttype
    except Exception:
        return None, "", ""


@app.get("/api/iso/status")
async def iso_status():
    """/iso パーティション状態・ISO ファイル・Clonezilla 登録状態・作成予約状態を返す。"""
    mnt = await run_cmd("findmnt -n -o SOURCE,FSTYPE,SIZE,TARGET --target /iso", timeout=5)
    iso_mounted = mnt["returncode"] == 0
    iso_info = mnt["stdout"].strip()
    parts = iso_info.split() if iso_info else []
    iso_device = _plain_block_dev(parts[0]) if parts else ""
    iso_fstype = parts[1] if len(parts) > 1 else ""
    iso_size = parts[2] if len(parts) > 2 else ""

    # 未マウント時は fstab から /iso の定義を探す
    iso_in_fstab = False
    fstab_spec = ""
    try:
        for line in Path("/etc/fstab").read_text(encoding="utf-8", errors="replace").splitlines():
            fields = line.split()
            if len(fields) >= 2 and fields[1] == "/iso" and not line.lstrip().startswith("#"):
                iso_in_fstab = True
                fstab_spec = fields[0]
                break
    except OSError:
        pass
    if not iso_device and fstab_spec.startswith("/dev/"):
        iso_device = fstab_spec

    iso_uuid = ""
    if iso_device:
        r = await run_cmd(f"blkid -s UUID -o value {shlex.quote(iso_device)} 2>/dev/null", timeout=5)
        iso_uuid = r["stdout"].strip()

    iso_df: dict = {}
    if iso_mounted:
        r = await run_cmd("df -P /iso", timeout=5)
        lines = r["stdout"].strip().splitlines()
        if len(lines) >= 2:
            f = lines[1].split()
            if len(f) >= 6:
                def _kb(v):
                    try:
                        return _disk_fmt_bytes(int(v) * 1024)
                    except (TypeError, ValueError):
                        return v
                iso_df = {"size": _kb(f[1]), "used": _kb(f[2]), "avail": _kb(f[3]), "use_percent": f[4]}

    iso_files: list[dict] = []
    if iso_mounted:
        try:
            entries = []
            for entry in Path("/iso").iterdir():
                if entry.is_file() and entry.name.lower().endswith(".iso"):
                    st = entry.stat()
                    entries.append({
                        "name": entry.name,
                        "path": str(entry),
                        "size_bytes": st.st_size,
                        "size": _disk_fmt_bytes(st.st_size),
                        "mtime": datetime.fromtimestamp(st.st_mtime).strftime("%Y-%m-%d %H:%M"),
                        "kind": _iso_file_kind(entry.name),
                    })
            entries.sort(key=lambda e: e["mtime"], reverse=True)
            iso_files = entries
        except OSError:
            iso_files = []
    clonezilla_isos = [f for f in iso_files if f["kind"] == "clonezilla"]

    # 自動バックアップ用 GRUB エントリの登録状態 (40_custom のマーカーで判定)
    custom_text = await _read_text(GRUB_CUSTOM_FILE) or ""
    if not custom_text and os.path.isfile(GRUB_CUSTOM_FILE):
        r = await run_cmd(_sudo(f"cat {shlex.quote(GRUB_CUSTOM_FILE)}"), timeout=10)
        custom_text = r["stdout"] if r["returncode"] == 0 else ""
    backup_entry = BACKUP_ENTRY_BEGIN in custom_text

    grub_settings = await _grub_settings()
    root_is_last, root_fstype, disk_pttype = await _root_is_last_partition()

    return {
        "iso_mounted": iso_mounted,
        "iso_info": iso_info,
        "iso_device": iso_device,
        "iso_fstype": iso_fstype,
        "iso_size": iso_size,
        "iso_uuid": iso_uuid,
        "iso_in_fstab": iso_in_fstab,
        "iso_df": iso_df,
        "iso_files": iso_files,
        "clonezilla_isos": clonezilla_isos,
        "clonezilla_present": len(clonezilla_isos) > 0,
        "backup_entry_registered": backup_entry,
        "grub_default": grub_settings.get("default"),
        "reserve_job_pending": os.path.isfile("/etc/debian-isopart/job"),
        "root_fstype": root_fstype,
        "root_is_last_partition": root_is_last,
        "disk_pttype": disk_pttype,
        "bundled": {
            "reserve": (BASE_DIR / "iso-tools" / "debian-resize" / "reserve.sh").is_file(),
        },
    }


@app.get("/api/grub/partitions")
async def grub_partitions():
    """List partitions / LVM logical volumes usable as ISO storage."""
    res = await run_cmd(
        "lsblk -J -o NAME,SIZE,FSTYPE,TYPE,LABEL,MOUNTPOINTS 2>/dev/null", timeout=10
    )
    parts: list[dict] = []
    try:
        data = json.loads(res["stdout"])

        def walk(dev):
            name = dev.get("name", "")
            dtype = dev.get("type", "")
            fstype = dev.get("fstype") or ""
            if not name.startswith("loop") and dtype in ("part", "lvm") and fstype != "LVM2_member":
                mps = dev.get("mountpoints")
                if isinstance(mps, list):
                    mp = next((m for m in mps if m), "")
                elif isinstance(mps, str):
                    mp = mps
                else:
                    mp = ""
                parts.append({
                    "name": name,
                    "size": dev.get("size", ""),
                    "fstype": fstype,
                    "label": (dev.get("label") or "").strip(),
                    "mountpoint": mp,
                    "is_lvm": dtype == "lvm",
                    "supported": fstype in ("ext2", "ext3", "ext4", "xfs"),
                })
            for c in dev.get("children") or []:
                walk(c)

        for d in data.get("blockdevices", []):
            walk(d)
    except (json.JSONDecodeError, KeyError, TypeError):
        pass
    return {"partitions": parts}


async def _resolve_part_device(name: str) -> tuple[str, bool] | None:
    """Resolve partition/LV name to device path. Returns (path, is_lvm) or None."""
    if not re.fullmatch(r"[A-Za-z0-9._-]+", name):
        return None
    mapper = f"/dev/mapper/{name}"
    r1 = await run_cmd(f"test -b {shlex.quote(mapper)}")
    if r1["returncode"] == 0:
        return mapper, True
    dev = f"/dev/{name}"
    r2 = await run_cmd(f"test -b {shlex.quote(dev)}")
    if r2["returncode"] == 0:
        return dev, False
    return None


async def _detect_boot_paths(iso_path: str) -> tuple[str, str, str]:
    """Loop-mount an ISO read-only and detect vmlinuz/initrd paths (like _detect_boot_paths in the script).

    Returns (vmlinuz, initrd, boot_type) where boot_type is one of:
    'casper', 'live', 'clonezilla', or 'custom'.
    """
    tmp = f"/mnt/_debianui_isoinspect_{os.getpid()}"
    await run_cmd(_sudo(f"mkdir -p {shlex.quote(tmp)}"))
    vmlinuz, initrd, boot_type = "UNKNOWN", "UNKNOWN", "custom"
    mounted = False
    try:
        mres = await run_cmd(
            _sudo(f"mount -o loop,ro {shlex.quote(iso_path)} {shlex.quote(tmp)}"), timeout=30
        )
        if mres["returncode"] == 0:
            mounted = True
            tests = " ; ".join(
                f"test -f {shlex.quote(tmp + '/' + c[0])} && echo {shlex.quote(c[0])}"
                for c in _ISO_BOOT_CANDIDATES
            )
            tres = await run_cmd(_sudo(tests), timeout=10)
            found = [l.strip() for l in tres["stdout"].splitlines() if l.strip()]
            if found:
                for c in _ISO_BOOT_CANDIDATES:
                    if c[0] == found[0]:
                        vmlinuz, initrd, boot_type = f"/{c[0]}", f"/{c[1]}", c[2]
                        break
                # Detect Clonezilla: ルートの Clonezilla-Live-Version で判定する。
                # live/filesystem.squashfs は Debian live にもあるため使えない
                # (Debian live を Clonezilla と誤判定して ocs_* パラメータが付く)。
                if boot_type == "live":
                    cz_check = await run_cmd(
                        _sudo(f"test -f {shlex.quote(tmp + '/Clonezilla-Live-Version')}"),
                        timeout=5,
                    )
                    if cz_check["returncode"] == 0:
                        boot_type = "clonezilla"
            else:
                fres = await run_cmd(
                    _sudo(f"find {shlex.quote(tmp)} -name 'vmlinuz*' 2>/dev/null | head -1"),
                    timeout=15,
                )
                vfound = fres["stdout"].strip()
                if vfound:
                    vmlinuz = vfound[len(tmp):] if vfound.startswith(tmp) else f"/{os.path.basename(vfound)}"
                    vdir = os.path.dirname(vfound)
                    ires = await run_cmd(
                        _sudo(f"find {shlex.quote(vdir)} -name 'initrd*' 2>/dev/null | head -1"),
                        timeout=15,
                    )
                    ifound = ires["stdout"].strip()
                    initrd = (ifound[len(tmp):] if ifound.startswith(tmp) else "") or "UNKNOWN"
                    boot_type = "custom"
    finally:
        if mounted:
            await run_cmd(_sudo(f"umount {shlex.quote(tmp)}"), timeout=15)
        await run_cmd(_sudo(f"rmdir {shlex.quote(tmp)} 2>/dev/null"))
    return vmlinuz, initrd, boot_type


@app.post("/api/grub/isos")
async def grub_scan_isos(req: Request):
    """Mount a partition temporarily, list ISO files with auto-detected boot paths."""
    data = await _get_json(req)
    name = (data.get("device") or "").strip()

    resolved = await _resolve_part_device(name)
    if not resolved:
        return {"success": False, "error": f"デバイス {name} が見つかりません"}
    part_dev, is_lvm = resolved

    cur_mp_res = await run_cmd(f"lsblk -no MOUNTPOINTS {shlex.quote(part_dev)} 2>/dev/null | head -1")
    cur_mp = cur_mp_res["stdout"].strip()
    tmp_mp = f"/mnt/_debianui_isoboot_{os.getpid()}"
    mount_point = cur_mp
    mounted_here = False
    if not mount_point:
        mk = await run_cmd(_sudo(f"mkdir -p {shlex.quote(tmp_mp)}"))
        if mk["returncode"] != 0:
            return {"success": False, "error": "一時マウントポイントを作成できませんでした"}
        mres = await run_cmd(
            _sudo(f"mount {shlex.quote(part_dev)} {shlex.quote(tmp_mp)}"), timeout=30
        )
        if mres["returncode"] != 0:
            await run_cmd(_sudo(f"rmdir {shlex.quote(tmp_mp)} 2>/dev/null"))
            return {"success": False, "error": f"マウントに失敗しました: {mres['stderr'].strip()}"}
        mount_point = tmp_mp
        mounted_here = True

    try:
        fres = await run_cmd(
            f"find {shlex.quote(mount_point)} -maxdepth 2 -name '*.iso' 2>/dev/null", timeout=20
        )
        iso_full_paths = [l.strip() for l in fres["stdout"].splitlines() if l.strip()]
        isos = []
        for full in iso_full_paths:
            sz_res = await run_cmd(f"du -sh {shlex.quote(full)} 2>/dev/null | cut -f1")
            vmin, ird, btype = await _detect_boot_paths(full)
            isos.append({
                "path": full[len(mount_point):] or f"/{os.path.basename(full)}",
                "size": sz_res["stdout"].strip(),
                "vmlinuz": vmin,
                "initrd": ird,
                "boot_type": btype,
            })
        uuid_res = await run_cmd(f"blkid -s UUID -o value {shlex.quote(part_dev)} 2>/dev/null")
        return {
            "success": True,
            "device": part_dev,
            "is_lvm": is_lvm,
            "uuid": uuid_res["stdout"].strip(),
            "isos": isos,
        }
    finally:
        if mounted_here:
            await run_cmd(_sudo(f"umount {shlex.quote(mount_point)}"), timeout=20)
            await run_cmd(_sudo(f"rmdir {shlex.quote(mount_point)} 2>/dev/null"))


def _validate_grub_path(p: str) -> bool:
    if not p.startswith("/"):
        return False
    if ".." in p.split("/"):
        return False
    return not any(ch in p for ch in ('"', "'", "`", "\\", "\n", "\r", "$", ";", "&", "|", "<", ">"))


HD_MEDIA_BASE_URL = (
    "https://deb.debian.org/debian/dists/stable/main/installer-amd64/current/images/hd-media/gtk"
)


def _build_iso_grub_entry(menu_label: str, iso_rel: str, vmlinuz: str, initrd: str,
                          boot_type: str, *, is_lvm: bool, lvm_name: str, part_uuid: str,
                          hdmedia_vmlinuz: str = "", hdmedia_initrd: str = "",
                          extracted_vmlinuz: str = "", extracted_initrd: str = "") -> str:
    """Generate a menuentry block (same format as grub-manage.sh).

    For Clonezilla ISOs (boot_type='clonezilla'), adds toram and ocs_* parameters
    so the live system loads into RAM and the ISO partition is freed for read-write
    access by Clonezilla.

    For Debian installer ISOs (boot_type='debian-installer') with hdmedia paths,
    loads the hd-media kernel/initrd from the partition itself instead of the
    ISO: the installer image's own initrd does not support loopback-from-disk
    (it lacks the loop/iso-scan machinery needed after the first boot stage,
    so it loses the installation media partway through).
    """
    if boot_type == "debian-installer" and hdmedia_vmlinuz and hdmedia_initrd:
        params = "iso-scan/filename=$isofile iso-scan/ask_second_pass=true vga=788 --- quiet"
        if is_lvm:
            return (
                f'\nmenuentry "{menu_label} (ISO Loop Boot)" {{\n'
                "    insmod part_gpt\n"
                "    insmod lvm\n"
                "    insmod ext2\n"
                f"    set root='(lvm/{lvm_name})'\n"
                f'    set isofile="{iso_rel}"\n'
                f"    linux  {hdmedia_vmlinuz} {params}\n"
                f"    initrd {hdmedia_initrd}\n"
                "}\n"
            )
        return (
            f'\nmenuentry "{menu_label} (ISO Loop Boot)" {{\n'
            "    insmod part_gpt\n"
            "    insmod ext2\n"
            f"    search --no-floppy --fs-uuid --set=isodev {part_uuid}\n"
            f'    set isofile="{iso_rel}"\n'
            f"    linux  ($isodev){hdmedia_vmlinuz} {params}\n"
            f"    initrd ($isodev){hdmedia_initrd}\n"
            "}\n"
        )
    if extracted_vmlinuz and extracted_initrd:
        # 取り出し方式: カーネル/initrd を ISO の外へ取り出して直接読ませる。
        # loopback 経由の読み込みで GRUB が「メモリ不足」になる PC 向け。
        # ISO 本体は findiso / iso-scan で後段が見つける。
        if boot_type == "clonezilla":
            params = (
                "boot=live union=overlay username=user config components quiet noswap noeject "
                "nofastboot ip=frommedia locales=en_US.UTF-8 keyboard-layouts=NONE toram "
                "ocs_lang=en_US.UTF-8 ocs_live_batch=\"yes\" ocs_final_action=reboot "
                "findiso=$isofile"
            )
        elif boot_type == "casper":
            params = "boot=casper iso-scan/filename=$isofile quiet splash ---"
        elif boot_type == "live":
            params = "boot=live components quiet splash findiso=$isofile"
        else:
            params = "iso-scan/filename=$isofile quiet splash"
        if is_lvm:
            return (
                f'\nmenuentry "{menu_label} (ISO Boot)" {{\n'
                "    insmod part_gpt\n"
                "    insmod lvm\n"
                "    insmod ext2\n"
                f"    set root='(lvm/{lvm_name})'\n"
                f'    set isofile="{iso_rel}"\n'
                f"    linux  {extracted_vmlinuz} {params}\n"
                f"    initrd {extracted_initrd}\n"
                "}\n"
            )
        return (
            f'\nmenuentry "{menu_label} (ISO Boot)" {{\n'
            "    insmod part_gpt\n"
            "    insmod ext2\n"
            f"    search --no-floppy --fs-uuid --set=isodev {part_uuid}\n"
            f'    set isofile="{iso_rel}"\n'
            f"    linux  ($isodev){extracted_vmlinuz} {params}\n"
            f"    initrd ($isodev){extracted_initrd}\n"
            "}\n"
        )
    if boot_type == "clonezilla":
        params = (
            "boot=live union=overlay username=user config components quiet noswap noeject "
            "nofastboot ip=frommedia locales=en_US.UTF-8 keyboard-layouts=NONE toram "
            "ocs_lang=en_US.UTF-8 ocs_live_batch=\"yes\" ocs_final_action=reboot "
            "findiso=$isofile"
        )
    elif boot_type == "casper":
        params = "boot=casper iso-scan/filename=$isofile quiet splash ---"
    elif boot_type == "debian-installer":
        # ask_second_pass: インストーラが後工程で ISO を再検索できるようにする
        # (無いと途中でループバック先の ISO を見失うことがある)。
        # vga=788 / --- は ISO 同梱 grub.cfg の Graphical install と同じ指定。
        params = "iso-scan/filename=$isofile iso-scan/ask_second_pass=true vga=788 --- quiet"
    elif boot_type == "live":
        # live-boot は iso-scan ではなく findiso で ISO を見つける
        # (ISO 同梱 grub.cfg も boot=live components ... findiso= を使う)
        params = "boot=live components quiet splash findiso=$isofile"
    else:
        params = "iso-scan/filename=$isofile quiet splash"

    if is_lvm:
        return (
            f'\nmenuentry "{menu_label} (ISO Loop Boot)" {{\n'
            "    insmod part_gpt\n"
            "    insmod lvm\n"
            "    insmod ext2\n"
            "    insmod loopback\n"
            "    insmod iso9660\n"
            f"    set root='(lvm/{lvm_name})'\n"
            f'    set isofile="{iso_rel}"\n'
            "    loopback loop $isofile\n"
            f"    linux  (loop){vmlinuz} {params}\n"
            f"    initrd (loop){initrd}\n"
            "}\n"
        )
    return (
        f'\nmenuentry "{menu_label} (ISO Loop Boot)" {{\n'
        "    insmod part_gpt\n"
        "    insmod ext2\n"
        "    insmod loopback\n"
        "    insmod iso9660\n"
        f"    search --no-floppy --fs-uuid --set=isodev {part_uuid}\n"
        f'    set isofile="{iso_rel}"\n'
        "    loopback loop ($isodev)$isofile\n"
        f"    linux  (loop){vmlinuz} {params}\n"
        f"    initrd (loop){initrd}\n"
        "}\n"
    )


async def _backup_grub_custom() -> str | None:
    ts = datetime.now().strftime("%Y%m%d_%H%M%S")
    dst = f"{GRUB_BACKUP_DIR}/40_custom.bak.{ts}"
    await run_cmd(_sudo(f"mkdir -p {shlex.quote(GRUB_BACKUP_DIR)}"))
    res = await run_cmd(_sudo(f"cp {shlex.quote(GRUB_CUSTOM_FILE)} {shlex.quote(dst)}"))
    return dst if res["returncode"] == 0 else None


async def _append_to_custom(block: str) -> tuple[bool, str]:
    try:
        with open(GRUB_CUSTOM_FILE, "a", encoding="utf-8") as f:
            f.write(block)
        return True, ""
    except PermissionError:
        fd, tmp = tempfile.mkstemp(prefix="debianui_grub_", dir="/tmp")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(block)
        try:
            res = await run_cmd(
                _sudo(f"sh -c 'cat {shlex.quote(tmp)} >> {shlex.quote(GRUB_CUSTOM_FILE)}'")
            )
            return res["returncode"] == 0, res["stderr"]
        finally:
            os.unlink(tmp)


async def _write_root_file(path: str, content: str) -> tuple[bool, str]:
    try:
        with open(path, "w", encoding="utf-8") as f:
            f.write(content)
        return True, ""
    except PermissionError:
        fd, tmp = tempfile.mkstemp(prefix="debianui_grub_", dir="/tmp")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(content)
        try:
            res = await run_cmd(_sudo(f"cp {shlex.quote(tmp)} {shlex.quote(path)}"))
            return res["returncode"] == 0, res["stderr"]
        finally:
            os.unlink(tmp)


async def _mount_partition_tmp(part_dev: str) -> tuple[str | None, bool]:
    """パーティションのマウント先を返す (既にマウント済みならそちらを優先)。

    戻り値: (mount_point, mounted_here)。mounted_here が True の場合は
    呼び出し側でアンマウントすること。失敗時は (None, False)。
    """
    cur_mp_res = await run_cmd(f"lsblk -no MOUNTPOINTS {shlex.quote(part_dev)} 2>/dev/null | head -1")
    cur_mp = cur_mp_res["stdout"].strip()
    if cur_mp:
        return cur_mp, False
    tmp_mp = f"/mnt/_debianui_isoboot_{os.getpid()}"
    mk = await run_cmd(_sudo(f"mkdir -p {shlex.quote(tmp_mp)}"))
    if mk["returncode"] != 0:
        return None, False
    mres = await run_cmd(_sudo(f"mount {shlex.quote(part_dev)} {shlex.quote(tmp_mp)}"), timeout=30)
    if mres["returncode"] != 0:
        await run_cmd(_sudo(f"rmdir {shlex.quote(tmp_mp)} 2>/dev/null"))
        return None, False
    return tmp_mp, True


async def _ensure_hdmedia_files(mount_point: str, iso_rel: str) -> tuple[str, str] | None:
    """Debian インストーラ用 hd-media (gtk) カーネル/initrd を ISO と同じ場所へ配置する。

    ISO 同梱の install.amd 用 initrd はループバック起動後のメディア再マウントに
    対応していないため、公式 hd-media のファイルを使う (配置先:
    <ISO のあるディレクトリ>/.debianui-hdmedia/)。既にある場合は再取得しない。
    戻り値はパーティション内パス (vmlinuz, initrd)。失敗時は None。
    """
    import posixpath
    iso_dir = posixpath.dirname(iso_rel) or "/"
    rel_dir = posixpath.join(iso_dir, ".debianui-hdmedia")
    dest_dir = mount_point.rstrip("/") + rel_dir
    mk = await run_cmd(_sudo(f"mkdir -p {shlex.quote(dest_dir)}"))
    if mk["returncode"] != 0:
        return None
    for remote_name in ("vmlinuz", "initrd.gz"):
        dest = f"{dest_dir}/{remote_name}"
        if os.path.isfile(dest) and os.path.getsize(dest) > 0:
            continue
        tmp = dest + ".tmp"
        r = await run_cmd(
            _sudo(f"curl -fsSL --max-time 300 -o {shlex.quote(tmp)} {shlex.quote(HD_MEDIA_BASE_URL + '/' + remote_name)}"),
            timeout=330,
        )
        if r["returncode"] != 0:
            await run_cmd(_sudo(f"rm -f {shlex.quote(tmp)}"))
            return None
        mv = await run_cmd(_sudo(f"mv -f {shlex.quote(tmp)} {shlex.quote(dest)}"))
        if mv["returncode"] != 0:
            return None
    return f"{rel_dir}/vmlinuz", f"{rel_dir}/initrd.gz"



async def _extract_iso_boot_files(mount_point: str, iso_rel: str, vmlinuz: str,
                                  initrd: str, menu_label: str) -> tuple[str, str] | None:
    """ISO 内のカーネル/initrd を ISO と同じパーティションへ取り出す。

    配置先: <ISO のあるディレクトリ>/.debianui-boot/<ラベル>/。
    戻り値はパーティション内パス (vmlinuz, initrd)。失敗時は None。
    """
    import posixpath
    iso_dir = posixpath.dirname(iso_rel) or "/"
    safe_label = re.sub(r"[^A-Za-z0-9._-]", "_", menu_label) or "iso"
    rel_dir = posixpath.join(iso_dir, ".debianui-boot", safe_label)
    dest_dir = mount_point.rstrip("/") + rel_dir
    iso_full = mount_point.rstrip("/") + iso_rel
    tmp = f"/mnt/_debianui_isoextract_{os.getpid()}"
    await run_cmd(_sudo(f"mkdir -p {shlex.quote(tmp)} {shlex.quote(dest_dir)}"))
    mounted = False
    try:
        mres = await run_cmd(
            _sudo(f"mount -o loop,ro {shlex.quote(iso_full)} {shlex.quote(tmp)}"), timeout=30
        )
        if mres["returncode"] != 0:
            return None
        mounted = True
        out = []
        for src_rel in (vmlinuz, initrd):
            name = posixpath.basename(src_rel)
            src = tmp + src_rel
            dest = f"{dest_dir}/{name}"
            r = await run_cmd(_sudo(f"cp -f {shlex.quote(src)} {shlex.quote(dest)}"), timeout=120)
            if r["returncode"] != 0:
                return None
            out.append(f"{rel_dir}/{name}")
        return out[0], out[1]
    finally:
        if mounted:
            await run_cmd(_sudo(f"umount {shlex.quote(tmp)}"), timeout=15)
        await run_cmd(_sudo(f"rmdir {shlex.quote(tmp)} 2>/dev/null"))


@app.post("/api/grub/entries/add")
async def grub_entries_add(req: Request):
    """Append ISO loop boot entries to 40_custom, backup first, then update-grub."""
    data = await _get_json(req)
    name = (data.get("device") or "").strip()
    extract = bool(data.get("extract"))
    isos = data.get("isos") or []
    if not isinstance(isos, list) or not isos:
        raise HTTPException(status_code=400, detail="isos are required")

    resolved = await _resolve_part_device(name)
    if not resolved:
        return {"success": False, "message": f"デバイス {name} が見つかりません"}
    part_dev, is_lvm = resolved
    lvm_name = os.path.basename(part_dev) if is_lvm else ""

    part_uuid = ""
    if not is_lvm:
        ures = await run_cmd(f"blkid -s UUID -o value {shlex.quote(part_dev)} 2>/dev/null")
        part_uuid = ures["stdout"].strip()
        if not part_uuid:
            return {"success": False, "message": "パーティションのUUIDを取得できませんでした"}

    cleaned: list[tuple[str, str, str, str]] = []
    for iso in isos:
        iso_rel = str(iso.get("path", "")).strip()
        vmin = str(iso.get("vmlinuz", "")).strip()
        ird = str(iso.get("initrd", "")).strip()
        btype = str(iso.get("boot_type", "custom")).strip() or "custom"
        if not _validate_grub_path(iso_rel) or not _validate_grub_path(vmin) or not _validate_grub_path(ird):
            return {"success": False, "message": f"無効なパスが含まれています: {iso_rel}"}
        cleaned.append((iso_rel, vmin, ird, btype))

    t = await run_cmd(f"test -f {shlex.quote(GRUB_CUSTOM_FILE)}")
    if t["returncode"] != 0:
        return {"success": False, "message": f"{GRUB_CUSTOM_FILE} が見つかりません"}

    mount_point, mounted_here = await _mount_partition_tmp(part_dev)
    if not mount_point:
        return {"success": False, "message": "パーティションをマウントできませんでした (hd-media 配置先を確保できません)"}
    try:
        bak = await _backup_grub_custom()
        if not bak:
            return {"success": False, "message": "バックアップの作成に失敗しました"}

        blocks = []
        added_labels = []
        for iso_rel, vmin, ird, btype in cleaned:
            hd_vmin = hd_ird = ""
            ex_vmin = ex_ird = ""
            menu_label = re.sub(r"[\"\'`\\$;&|<>\n\r]", "", os.path.basename(iso_rel))
            if menu_label.endswith(".iso"):
                menu_label = menu_label[:-4]
            if extract and btype != "debian-installer":
                got_ex = await _extract_iso_boot_files(mount_point, iso_rel, vmin, ird, menu_label)
                if not got_ex:
                    return {"success": False,
                            "message": f"{iso_rel} からカーネル/initrd を取り出せませんでした。"
                                       "パーティションの空き容量を確認してください。"}
                ex_vmin, ex_ird = got_ex
            if btype == "debian-installer":
                got = await _ensure_hdmedia_files(mount_point, iso_rel)
                if not got:
                    return {"success": False,
                            "message": "hd-media カーネル/initrd の取得に失敗しました。"
                                       "ネットワーク接続とパーティションの空き容量を確認してください。"}
                hd_vmin, hd_ird = got
            blocks.append(_build_iso_grub_entry(
                menu_label, iso_rel, vmin, ird, btype,
                is_lvm=is_lvm, lvm_name=lvm_name, part_uuid=part_uuid,
                hdmedia_vmlinuz=hd_vmin, hdmedia_initrd=hd_ird,
                extracted_vmlinuz=ex_vmin, extracted_initrd=ex_ird,
            ))
            added_labels.append(menu_label)

        ok, err = await _append_to_custom("\n".join(blocks))
        if not ok:
            return {"success": False, "message": f"{GRUB_CUSTOM_FILE}への追記に失敗しました: {err}"}

        upd = await run_cmd(_sudo("update-grub"), timeout=180)
        tail_lines = [l for l in upd["stdout"].splitlines() if l.strip()][-8:]
        kind = "取り出し方式の" if extract else ""
        msg = f"{len(added_labels)}件の{kind}ISOブートエントリーを追加しました ({', '.join(added_labels)})\nバックアップ: {bak}"
        if upd["returncode"] == 0:
            msg += "\nupdate-grub 完了"
        else:
            msg += "\n警告: update-grubでエラーが発生しました。ターミナルで sudo update-grub を確認してください。"
        return {"success": True, "message": msg, "output": "\n".join(tail_lines)}
    finally:
        if mounted_here:
            await run_cmd(_sudo(f"umount {shlex.quote(mount_point)}"), timeout=20)
            await run_cmd(_sudo(f"rmdir {shlex.quote(mount_point)} 2>/dev/null"))


def _remove_menuentry_block(content: str, name: str, occurrence: int) -> str:
    """Remove the Nth occurrence of a menuentry block by brace depth tracking."""
    out = []
    skip = False
    depth = 0
    match_count = 0
    for line in content.split("\n"):
        if not skip and "menuentry" in line and name in line:
            match_count += 1
            if match_count == occurrence:
                skip = True
                depth = 0
                continue
        if skip:
            for ch in line:
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth <= 0:
                        skip = False
                        break
            continue
        out.append(line)
    return "\n".join(out)


@app.post("/api/grub/entries/delete")
async def grub_entries_delete(req: Request):
    """Delete custom (40_custom-derived) entries by index, backup first, then update-grub."""
    data = await _get_json(req)
    indices = data.get("indices")
    if not isinstance(indices, list) or not indices:
        raise HTTPException(status_code=400, detail="indices are required")

    cfg = _find_grub_cfg()
    if not cfg:
        return {"success": False, "message": "grub.cfgが見つかりません"}
    content_cfg = await _read_text(cfg)
    if content_cfg is None:
        return {"success": False, "message": "grub.cfgを読み取れませんでした"}
    entries = _parse_grub_cfg(content_cfg)

    deletable = {i for i, e in enumerate(entries)
                 if e["source"] == "custom" and e["class"] != "submenu_header"}
    try:
        req_idx = [int(i) for i in indices]
    except (TypeError, ValueError):
        raise HTTPException(status_code=400, detail="invalid indices")
    if any(i < 0 or i >= len(entries) or i not in deletable for i in req_idx):
        return {"success": False, "message": "削除できないエントリーが含まれています（40_custom由来のみ削除可能）"}

    occ_map: dict[str, list[int]] = {}
    for num in req_idx:
        tname = entries[num]["name"]
        occ = 0
        for i, e in enumerate(entries):
            if e["source"] != "custom" or e["class"] == "submenu_header":
                continue
            if e["name"] == tname:
                occ += 1
            if i == num:
                break
        occ_map.setdefault(tname, []).append(occ)

    content = await _read_text(GRUB_CUSTOM_FILE)
    if content is None:
        return {"success": False, "message": f"{GRUB_CUSTOM_FILE} を読み取れませんでした"}

    bak = await _backup_grub_custom()
    if not bak:
        return {"success": False, "message": "バックアップの作成に失敗しました"}

    removed = []
    for tname, occs in occ_map.items():
        for occ in sorted(set(occs), reverse=True):
            content = _remove_menuentry_block(content, tname, occ)
            removed.append(f"{tname}（{occ}番目）")

    ok, err = await _write_root_file(GRUB_CUSTOM_FILE, content)
    if not ok:
        return {"success": False, "message": f"{GRUB_CUSTOM_FILE}の更新に失敗しました: {err}"}

    upd = await run_cmd(_sudo("update-grub"), timeout=180)
    tail_lines = [l for l in upd["stdout"].splitlines() if l.strip()][-8:]
    msg = "削除しました: " + ", ".join(removed) + f"\nバックアップ: {bak}"
    msg += "\nupdate-grub 完了" if upd["returncode"] == 0 else "\n警告: update-grubでエラーが発生しました"
    return {"success": True, "message": msg, "output": "\n".join(tail_lines)}


@app.post("/api/grub/cleanup-backups")
async def grub_cleanup_backups():
    """Remove stale 40_custom.bak.* files from /etc/grub.d (they resurrect deleted entries)."""
    stales = await _stale_grub_backups()
    if not stales:
        return {"success": True, "message": "削除すべき古いバックアップはありません"}
    files = " ".join(shlex.quote(f) for f in stales)
    res = await run_cmd(_sudo(f"rm -f {files}"))
    if res["returncode"] != 0:
        return {"success": False, "message": f"削除に失敗しました: {res['stderr']}"}
    return {"success": True, "message": f"{len(stales)}件の古いバックアップを削除しました"}


_GRUB_ONCE_RESTORE_SCRIPT = """#!/bin/bash
set -euo pipefail
BAK="/var/tmp/grub-once-default-grub.bak"
if [ -f "$BAK" ]; then
  cp "$BAK" /etc/default/grub
  if update-grub >/dev/null 2>&1; then
    rm -f "$BAK"
  fi
fi
if [ ! -f "$BAK" ]; then
  systemctl disable grub-menu-once-restore.service >/dev/null 2>&1 || true
  rm -f /etc/systemd/system/grub-menu-once-restore.service
  systemctl daemon-reload >/dev/null 2>&1 || true
fi
"""


def _grub_once_unit_content() -> str:
    return (
        "[Unit]\n"
        "Description=Restore GRUB default settings after one-time menu display\n"
        "After=local-fs.target\n"
        f"ConditionPathExists={GRUB_ONCE_BAK}\n"
        "\n"
        "[Service]\n"
        "Type=oneshot\n"
        f"ExecStart={GRUB_ONCE_RESTORE}\n"
        "\n"
        "[Install]\n"
        "WantedBy=multi-user.target\n"
    )


@app.post("/api/grub/timeout")
async def grub_set_timeout(request: Request):
    """GRUB_TIMEOUT を変更して update-grub を実行する。"""
    try:
        data = await request.json()
    except Exception:
        data = {}
    try:
        timeout = int(data.get("timeout"))
    except (TypeError, ValueError):
        return {"success": False, "message": "timeout は整数で指定してください"}
    if not 0 <= timeout <= 30:
        return {"success": False, "message": "timeout は 0〜30 秒の範囲で指定してください"}

    w = await run_cmd("which update-grub")
    if w["returncode"] != 0:
        return {"success": False, "message": "update-grub が見つかりません。この環境では利用できません。"}

    txt = await _read_text("/etc/default/grub")
    if txt is None:
        return {"success": False, "message": "/etc/default/grub を読み取れませんでした"}
    new_lines = []
    has_timeout = False
    for line in txt.split("\n"):
        if line.startswith("GRUB_TIMEOUT="):
            new_lines.append(f"GRUB_TIMEOUT={timeout}")
            has_timeout = True
        else:
            new_lines.append(line)
    if not has_timeout:
        new_lines.append(f"GRUB_TIMEOUT={timeout}")
    content = "\n".join(new_lines)
    if not content.endswith("\n"):
        content += "\n"
    ok, err = await _write_root_file("/etc/default/grub", content)
    if not ok:
        return {"success": False, "message": f"/etc/default/grub の変更に失敗しました: {err}"}

    upd = await run_cmd(_sudo("update-grub"), timeout=180)
    if upd["returncode"] != 0:
        # 失敗したら元の内容に戻して再生成する
        await _write_root_file("/etc/default/grub", txt)
        await run_cmd(_sudo("update-grub"), timeout=180)
        return {"success": False,
                "message": "update-grubに失敗したため、/etc/default/grub を元に戻しました"}
    return {"success": True, "timeout": timeout,
            "message": f"GRUB_TIMEOUT を {timeout} 秒に変更しました"}


@app.post("/api/grub/next-boot-menu")
async def grub_next_boot_menu():
    """Show the GRUB menu only at next boot (ports next-grubmenu.sh).

    Backs up /etc/default/grub, sets GRUB_TIMEOUT_STYLE=menu / GRUB_TIMEOUT=5,
    runs update-grub, and installs a oneshot systemd unit that restores the
    original settings after the next boot.
    """
    w = await run_cmd("which update-grub")
    if w["returncode"] != 0:
        return {"success": False, "message": "update-grub が見つかりません。この環境では利用できません。"}

    # Backup current settings (keep the first backup so original settings are preserved)
    if not os.path.isfile(GRUB_ONCE_BAK):
        bres = await run_cmd(
            _sudo(f"cp {shlex.quote('/etc/default/grub')} {shlex.quote(GRUB_ONCE_BAK)}")
        )
        if bres["returncode"] != 0:
            return {"success": False, "message": f"/etc/default/grubのバックアップに失敗しました: {bres['stderr']}"}

    # Rewrite GRUB_TIMEOUT_STYLE / GRUB_TIMEOUT
    txt = await _read_text("/etc/default/grub")
    if txt is None:
        return {"success": False, "message": "/etc/default/grub を読み取れませんでした"}
    new_lines = []
    has_style = False
    has_timeout = False
    for line in txt.split("\n"):
        if line.startswith("GRUB_TIMEOUT_STYLE="):
            new_lines.append("GRUB_TIMEOUT_STYLE=menu")
            has_style = True
        elif line.startswith("GRUB_TIMEOUT="):
            new_lines.append("GRUB_TIMEOUT=5")
            has_timeout = True
        else:
            new_lines.append(line)
    if not has_style:
        new_lines.append("GRUB_TIMEOUT_STYLE=menu")
    if not has_timeout:
        new_lines.append("GRUB_TIMEOUT=5")
    content = "\n".join(new_lines)
    if not content.endswith("\n"):
        content += "\n"
    ok, err = await _write_root_file("/etc/default/grub", content)
    if not ok:
        return {"success": False, "message": f"/etc/default/grub の変更に失敗しました: {err}"}

    upd = await run_cmd(_sudo("update-grub"), timeout=180)
    if upd["returncode"] != 0:
        await run_cmd(_sudo(f"cp {shlex.quote(GRUB_ONCE_BAK)} {shlex.quote('/etc/default/grub')}"))
        await run_cmd(_sudo(f"rm -f {shlex.quote(GRUB_ONCE_BAK)}"))
        return {
            "success": False,
            "message": "update-grubに失敗したため、/etc/default/grub を元に戻しました",
        }

    # Install restore script and systemd unit
    ok1, err1 = await _write_root_file(GRUB_ONCE_RESTORE, _GRUB_ONCE_RESTORE_SCRIPT)
    ok2, err2 = await _write_root_file(GRUB_ONCE_UNIT, _grub_once_unit_content())
    if not (ok1 and ok2):
        return {"success": False, "message": f"復元スクリプト/unitの作成に失敗しました: {err1} {err2}"}
    await run_cmd(_sudo(f"chmod 700 {shlex.quote(GRUB_ONCE_RESTORE)}"))
    await run_cmd(_sudo("systemctl daemon-reload"))
    en = await run_cmd(_sudo("systemctl enable grub-menu-once-restore.service"))

    msg = (
        "設定完了。次回の起動時のみ GRUB メニューが 5 秒間表示されます。\n"
        "その次の起動からは元の設定（メニュー非表示）に自動で戻ります。"
    )
    if en["returncode"] != 0:
        msg += "\n警告: systemdユニットの有効化に失敗しました: " + en["stderr"].strip()
    return {"success": True, "message": msg}


_iso_dl_state: dict = {
    "running": False, "success": None, "cancelled": False,
    "log": "", "filename": "", "path": "", "total": None,
}
_iso_dl_lock = asyncio.Lock()
_iso_dl_proc: asyncio.subprocess.Process | None = None


def _reset_iso_dl_state(**kw) -> None:
    _iso_dl_state.clear()
    _iso_dl_state.update({
        "running": False, "success": None, "cancelled": False,
        "log": "", "filename": "", "path": "", "total": None,
    }, **kw)


def _probe_content_length(url: str) -> int | None:
    """Best-effort Content-Length lookup for progress display (None if unknown)."""
    try:
        req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": "debianui"})
        with urllib.request.urlopen(req, timeout=5, context=_SSL_UNVERIFIED) as resp:
            cl = resp.headers.get("Content-Length")
            return int(cl) if cl else None
    except Exception:
        return None


async def _iso_download_worker(proc: asyncio.subprocess.Process, part: str, dest: str) -> None:
    global _iso_dl_proc
    try:
        _, stderr = await proc.communicate()
        rc = proc.returncode
        async with _iso_dl_lock:
            if rc == 0:
                # ダウンロード完了後に .part を正式なファイル名へ変更する
                mv = await run_cmd(_sudo(f"mv -f {shlex.quote(part)} {shlex.quote(dest)}"))
                if mv["returncode"] == 0:
                    _iso_dl_state["success"] = True
                    _iso_dl_state["log"] = ""
                else:
                    _iso_dl_state["success"] = False
                    _iso_dl_state["log"] = mv["stderr"].strip() or "保存先への移動に失敗しました"
            else:
                _iso_dl_state["success"] = False
                err_lines = [l.strip() for l in stderr.decode("utf-8", errors="replace").splitlines() if l.strip()]
                if _iso_dl_state["cancelled"]:
                    _iso_dl_state["log"] = "キャンセルしました"
                elif rc == 4 and not err_lines:
                    _iso_dl_state["log"] = "ネットワークエラー (wget exit code 4)。接続を確認して再度ダウンロードしてください (途中から再開します)"
                else:
                    _iso_dl_state["log"] = err_lines[-1] if err_lines else f"wget exit code {rc}"
                # 失敗しても .part を残し、再試行時に --continue で再開できるようにする
                if _iso_dl_state["cancelled"] or not os.path.exists(part) or os.path.getsize(part) == 0:
                    await run_cmd(_sudo(f"rm -f {shlex.quote(part)}"))
            _iso_dl_state["running"] = False
    except Exception as e:
        async with _iso_dl_lock:
            _iso_dl_state["success"] = False
            _iso_dl_state["log"] = str(e)
            _iso_dl_state["running"] = False
    finally:
        _iso_dl_proc = None


_DEBIAN_ISO_BASE = "https://cdimage.debian.org/debian-cd/current/amd64/iso-cd"
_DEBIAN_ISO_DVD_BASE = "https://cdimage.debian.org/debian-cd/current/amd64/iso-dvd"
_DEBIAN_ISO_LIVE_BASE = "https://cdimage.debian.org/debian-cd/current-live/amd64/iso-hybrid"


async def _fetch_dir_listing(base: str) -> str:
    req = urllib.request.Request(base + "/", headers={"User-Agent": "debianui"})
    resp = await asyncio.to_thread(
        lambda: urllib.request.urlopen(req, timeout=15, context=_SSL_UNVERIFIED)
    )
    return resp.read().decode("utf-8", errors="replace")


@app.get("/api/grub/debian-versions")
@app.get("/api/grub/ubuntu-versions")  # 旧キャッシュ向け互換エイリアス
async def debian_versions():
    """List available Debian release versions from cdimage.debian.org (current)."""
    try:
        html = await _fetch_dir_listing(_DEBIAN_ISO_BASE)
    except Exception as e:
        raise HTTPException(status_code=502, detail=f"cdimage.debian.orgへの接続に失敗しました: {e}")
    versions = []
    seen = set()
    for m in re.finditer(r'href="debian-(\d+(?:\.\d+)+)-amd64-[^"]+\.iso"', html):
        ver = m.group(1)
        if ver not in seen:
            seen.add(ver)
            versions.append({"name": ver, "display": f"Debian {ver}"})

    def _ver_key(v):
        return [int(p) for p in v["name"].split(".") if p.isdigit()]

    versions.sort(key=_ver_key, reverse=True)
    versions.insert(0, {"name": "current", "display": "Debian current (最新版)"})
    return {"versions": versions}


@app.get("/api/grub/debian-files")
@app.get("/api/grub/ubuntu-files")  # 旧キャッシュ向け互換エイリアス
async def debian_files(version: str):
    """List ISO files (netinst / DVD / live) for a given Debian release version."""
    if version != "current" and not re.match(r"^\d+(?:\.\d+)+$", version):
        raise HTTPException(status_code=400, detail="不正なバージョン指定です")
    if version == "current":
        bases = [_DEBIAN_ISO_BASE, _DEBIAN_ISO_DVD_BASE, _DEBIAN_ISO_LIVE_BASE]
    else:
        bases = [f"https://cdimage.debian.org/debian-cd/{version}/amd64/iso-cd",
                 f"https://cdimage.debian.org/debian-cd/{version}/amd64/iso-dvd",
                 f"https://cdimage.debian.org/debian-cd/{version}-live/amd64/iso-hybrid"]
    files = []
    seen = set()
    last_err = None
    for base in bases:
        try:
            html = await _fetch_dir_listing(base)
        except Exception as e:  # 片方のミラーが無くてももう一方を試す
            last_err = e
            continue
        for m in re.finditer(r'href="((?:debian|debian-edu|debian-mac)-[^"]+\.iso)"', html):
            name = m.group(1)
            if version != "current" and f"-{version}-" not in name:
                continue
            if name in seen:
                continue
            seen.add(name)
            files.append({"name": name, "download_url": f"{base}/{name}"})
    if not files and last_err is not None:
        raise HTTPException(status_code=502, detail=f"cdimage.debian.orgへの接続に失敗しました: {last_err}")
    files.sort(key=lambda f: f["name"])
    return {"files": files}


@app.post("/api/grub/iso-download")
async def grub_iso_download(req: Request):
    """Start downloading an ISO image from a direct URL into /iso using wget (background)."""
    global _iso_dl_proc
    data = await _get_json(req)
    url = (data.get("url") or "").strip()
    if not url:
        return {"success": False, "message": "ISOイメージのURLを入力してください"}
    if not re.match(r"^https?://", url):
        return {"success": False, "message": "http:// または https:// で始まるURLを入力してください"}
    if any(ch in url for ch in ('"', "'", "`", "\\", "\n", "\r", "$", ";", "&", "|", "<", ">")):
        return {"success": False, "message": "URLに使用できない文字が含まれています"}

    w = await run_cmd("which wget")
    if w["returncode"] != 0:
        return {"success": False, "message": "wget が見つかりません"}

    fname = os.path.basename(urllib.parse.urlparse(url).path)
    if not fname.lower().endswith(".iso"):
        return {"success": False, "message": "URLの末尾が.isoとなっている直接リンクを指定してください"}
    if any(ch in fname for ch in ('"', "'", "`", "\\", "$", ";", "&", "|", "<", ">")):
        return {"success": False, "message": "ファイル名に使用できない文字が含まれています"}

    mnt = await run_cmd("findmnt -n --target /iso", timeout=5)
    if mnt["returncode"] != 0:
        return {"success": False, "message": "/iso に保存用パーティションがマウントされていません"}

    dest = f"/iso/{fname}"
    if os.path.exists(dest):
        return {"success": False, "message": f"同名のファイルが既に存在します: {fname}"}

    total = await asyncio.to_thread(_probe_content_length, url)

    async with _iso_dl_lock:
        if _iso_dl_state["running"]:
            return {"success": False, "message": "ダウンロードが既に実行中です"}
        # 失敗時に残した .part があれば --continue で途中から再開する
        part = dest + ".part"
        cmd = _sudo(
            f"wget --no-verbose --continue --tries=3 --timeout=60 "
            f"-O {shlex.quote(part)} {shlex.quote(url)}"
        )
        proc = await asyncio.create_subprocess_shell(
            cmd,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
            start_new_session=True,
        )
        _iso_dl_proc = proc
        _reset_iso_dl_state(running=True, filename=fname, path=part, total=total)
        asyncio.create_task(_iso_download_worker(proc, part, dest))
    return {"success": True, "filename": fname}


@app.get("/api/grub/iso-download/status")
async def grub_iso_download_status():
    """Current state of the background ISO download."""
    st = dict(_iso_dl_state)
    size = 0
    try:
        if st["path"] and os.path.isfile(st["path"]):
            size = os.path.getsize(st["path"])
    except OSError:
        size = 0
    st["size"] = size
    st.pop("path", None)
    return st


@app.post("/api/grub/iso-download/cancel")
async def grub_iso_download_cancel():
    """Abort the running ISO download (kills the wget process group)."""
    async with _iso_dl_lock:
        if not _iso_dl_state["running"]:
            return {"success": False, "message": "実行中のダウンロードはありません"}
        _iso_dl_state["cancelled"] = True
        proc = _iso_dl_proc
    if proc is not None and proc.returncode is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            try:
                proc.kill()
            except ProcessLookupError:
                pass
    return {"success": True, "message": "ダウンロードをキャンセルしています..."}


# ============================================================
# 9. debian-UI Fleet Management (Tailnet-wide bulk management)
# ============================================================
FLEET_PINS_FILE = Path(__file__).parent / "fleet_pins.json"
SERVUI_SERVE_PORT = 3355
_SSL_UNVERIFIED = ssl._create_unverified_context()
_FQDN_RE = re.compile(
    r"^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)+$"
)
_TS_IP_RE = re.compile(r"^\d{1,3}(\.\d{1,3}){3}$")


def _load_fleet_pins() -> list[dict]:
    """Load pinned debian-UI hosts from fleet_pins.json."""
    try:
        with open(FLEET_PINS_FILE, encoding="utf-8") as f:
            data = json.load(f)
        if isinstance(data, list):
            return [p for p in data if isinstance(p, dict) and p.get("key")]
    except (OSError, json.JSONDecodeError):
        pass
    return []


def _save_fleet_pins(pins: list[dict]) -> None:
    tmp = FLEET_PINS_FILE.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(pins, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(FLEET_PINS_FILE)


def _fleet_pin_key(fqdn: str, ips: list[str]) -> str | None:
    """Stable key for a node: FQDN when available, otherwise Tailscale IP."""
    fqdn = (fqdn or "").strip().rstrip(".").lower()
    if fqdn:
        return fqdn
    for ip in ips or []:
        if _TS_IP_RE.match(str(ip)):
            return str(ip)
    return None


def _fetch_remote_system_info_sync(candidates: list[tuple[str, ssl.SSLContext | None]],
                                   timeout: float = 3.0) -> dict | None:
    """Try candidate URLs in order; return parsed /api/system/info JSON of first success."""
    for url, ctx in candidates:
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "debianui-fleet"})
            with urllib.request.urlopen(req, timeout=timeout, context=ctx) as resp:
                if resp.status != 200:
                    continue
                return json.loads(resp.read().decode("utf-8", errors="replace"))
        except Exception:
            continue
    return None


async def _fetch_remote_system_info(fqdn: str, ips: list[str] | None = None,
                                    port: int = SERVUI_SERVE_PORT) -> dict | None:
    candidates = []
    if fqdn:
        # LE cert issued for <host>.<tailnet>.ts.net is publicly trusted
        candidates.append((f"https://{fqdn}:{port}/api/system/info", None))
    for ip in (ips or []):
        if not _TS_IP_RE.match(str(ip)):
            continue
        # Fallback: direct Tailscale IP (cert is issued for the FQDN -> skip verify)
        candidates.append((f"https://{ip}:{port}/api/system/info", _SSL_UNVERIFIED))
    if not candidates:
        return None
    loop = asyncio.get_running_loop()
    return await loop.run_in_executor(None, _fetch_remote_system_info_sync, candidates)


def _extract_fleet_info(info: dict | None) -> dict | None:
    """Pick the fields shown on the bulk-management page from /api/system/info."""
    if not isinstance(info, dict):
        return None
    cpu = info.get("cpu") or {}
    mem = info.get("memory") or {}
    disk = info.get("disk") or {}
    return {
        "cpu_percent": cpu.get("percent"),
        "cpu_temp": cpu.get("temp"),
        "mem_percent": mem.get("percent"),
        "mem_used": mem.get("used"),
        "mem_total": mem.get("total"),
        "disk_percent": disk.get("percent"),
        "disk_used": disk.get("used"),
        "disk_total": disk.get("total"),
        "os": info.get("os"),
        "uptime_seconds": info.get("uptime_seconds"),
        "reported_hostname": info.get("hostname"),
    }


def _fleet_node_from_ts_entry(entry: dict) -> dict | None:
    """Convert a tailscale status Self/Peer entry into a fleet node dict."""
    if not isinstance(entry, dict):
        return None
    dns = (entry.get("DNSName") or "").strip().rstrip(".")
    ips = [str(i) for i in (entry.get("TailscaleIPs") or [])]
    short = (entry.get("HostName") or "").strip() or (dns.split(".")[0] if dns else "")
    key = _fleet_pin_key(dns, ips)
    if not key:
        return None
    online = entry.get("Online")
    if entry.get("Self") is True:
        online = True
    return {
        "key": key,
        "hostname": short or key,
        "fqdn": dns,
        "ips": ips,
        "online": bool(online),
    }


async def _probe_fleet_node(node: dict, semaphore: asyncio.Semaphore) -> dict:
    """Probe one node's debian-UI and collect its system info."""
    display_host = node["fqdn"] or (node["ips"][0] if node["ips"] else node["key"])
    out = {
        **node,
        "port": SERVUI_SERVE_PORT,
        "url": f"https://{display_host}:{SERVUI_SERVE_PORT}/",
        "reachable": False,
        "info": None,
    }
    raw = None
    async with semaphore:
        try:
            raw = await _fetch_remote_system_info(node.get("fqdn", ""), node.get("ips"))
        except Exception:
            raw = None
    if raw is not None:
        out["reachable"] = True
        out["info"] = _extract_fleet_info(raw)
    return out


async def _probe_pinned_nodes(pins: list[dict]) -> list[dict]:
    sem = asyncio.Semaphore(8)

    async def probe(pin: dict) -> dict:
        node = {
            "key": pin["key"],
            "hostname": pin.get("hostname") or pin["key"].split(".")[0],
            "fqdn": pin.get("fqdn", ""),
            "ips": pin.get("ips") or [],
            "online": True,
            "is_self": False,
        }
        return await _probe_fleet_node(node, sem)

    return list(await asyncio.gather(*[probe(p) for p in pins]))


@app.get("/api/fleet/detect")
async def fleet_detect():
    """Detect debian-UI instances running in the Tailnet.

    Lists all online peers (plus this host), probes their debian-UI
    (https://<node>:3355) and collects live stats from reachable ones.
    """
    ts = await run_cmd("tailscale status --json", timeout=10)
    if ts["returncode"] != 0:
        return {"success": False,
                "error": f"tailscale status の取得に失敗しました: {ts['stderr'].strip() or 'Tailscaleが利用できません'}"}
    try:
        data = json.loads(ts["stdout"])
    except json.JSONDecodeError:
        return {"success": False, "error": "tailscale status の解析に失敗しました"}

    nodes = []
    self_node = _fleet_node_from_ts_entry(data.get("Self") or {})
    if self_node:
        self_node["is_self"] = True
        nodes.append(self_node)
    for peer in (data.get("Peer") or {}).values():
        n = _fleet_node_from_ts_entry(peer)
        if n and n["online"]:
            nodes.append(n)

    pinned_keys = {p["key"] for p in _load_fleet_pins()}
    for n in nodes:
        n["pinned"] = n["key"] in pinned_keys

    sem = asyncio.Semaphore(8)
    results = list(await asyncio.gather(*[_probe_fleet_node(n, sem) for n in nodes]))
    results.sort(key=lambda r: (not r["reachable"], r["hostname"].lower()))
    running = sum(1 for r in results if r["reachable"])
    return {"success": True, "nodes": results, "count": running}


@app.get("/api/fleet/pins")
async def fleet_pins_list():
    """Return pinned debian-UI hosts with live stats."""
    pins = _load_fleet_pins()
    results = await _probe_pinned_nodes(pins)
    order = {p["key"]: i for i, p in enumerate(pins)}
    results.sort(key=lambda r: order.get(r["key"], len(order)))
    return {"pins": results}


@app.post("/api/fleet/pin")
async def fleet_pins_add(req: Request):
    """Pin a detected debian-UI host (persisted in fleet_pins.json)."""
    data = await _get_json(req)
    fqdn = (data.get("fqdn") or "").strip().rstrip(".").lower()
    ips = [str(i) for i in (data.get("ips") or [])]
    key = _fleet_pin_key(fqdn, ips)
    if not key or (not fqdn and not any(_TS_IP_RE.match(i) for i in ips)):
        raise HTTPException(status_code=400, detail="fqdn or tailscale IP is required")

    hostname = (data.get("hostname") or "").strip() or key.split(".")[0]
    pins = _load_fleet_pins()
    if any(p["key"] == key for p in pins):
        return {"success": True, "message": "既にピン留めされています"}
    pins.append({"key": key, "fqdn": fqdn, "hostname": hostname,
                 "ips": [i for i in ips if _TS_IP_RE.match(i)]})
    _save_fleet_pins(pins)
    return {"success": True, "message": f"{hostname} をピン留めしました"}


@app.post("/api/fleet/unpin")
async def fleet_pins_remove(req: Request):
    """Unpin a debian-UI host."""
    data = await _get_json(req)
    key = (data.get("key") or "").strip().rstrip(".").lower()
    if not key:
        raise HTTPException(status_code=400, detail="key is required")
    pins = _load_fleet_pins()
    remaining = [p for p in pins if p["key"] != key]
    if len(remaining) == len(pins):
        return {"success": True, "message": "ピン留めされていません"}
    _save_fleet_pins(remaining)
    return {"success": True, "message": "ピン留めを解除しました"}


# ============================================================
# Main HTML page
# ============================================================
@app.get("/", response_class=HTMLResponse)
async def index(request: Request):
    return templates.TemplateResponse("index.html", {"request": request})


if __name__ == "__main__":
    import uvicorn
    uvicorn.run(
        "main:app",
        host="127.0.0.1",
        port=3355,
        log_level="info",
    )
