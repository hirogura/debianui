//! コンソール関連 (noVNC / websockify / SSH端末 / サーバ再起動・更新)。
//! 移植元: vmmanager/app.py 行719〜760、3228〜3334、3872〜4264。
//! SSH の IP 解決で使う _vm_interfaces 系 (行3628〜3787) もここに含める。

use crate::common::{detect_distro, json_err, json_ok, render, run_timeout, virsh, AppState, Config};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

// 統合インストールスクリプト (apt/pacman を実行時に判別)。サーバ更新機能が参照する。
const INSTALL_SCRIPT_URL: &str =
    "https://raw.githubusercontent.com/hirogura/vmmanager/main/install-vmmanager.sh";

const WEBSOCKIFY_PORT: u16 = 6080;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/vm/{name}/console-proxy",
            post(console_proxy_post).delete(console_proxy_delete),
        )
        .route("/vm/{name}/console", get(vm_console))
        .route("/novnc/{*filename}", get(novnc_static))
        .route("/ws/ssh/{name}", get(ws_ssh))
        .route("/api/ssh/sessions", get(api_ssh_sessions))
        .route("/api/ssh/session/{session_id}", delete(api_ssh_session_delete))
        .route("/api/server/restart", post(server_restart))
        .route("/api/server/update", post(server_update))
        .route("/api/server/update/status", get(server_update_status))
}

// ============================================================
// noVNC / websockify 探索 (app.py 行719〜760)
// ============================================================

/// noVNC の配置先。探索順は app.py の _novnc_dir と同一
/// (/usr/share/novnc → /usr/share/webapps/novnc → APP_DIR/novnc)。
/// Rust版では配置先 (base_dir) が APP_DIR と異なる場合があるため、
/// 最後に base_dir/novnc も候補に加える (common::Config の注記どおり
/// base_dir は templates/static/novnc のある配置先)。
fn novnc_dir(cfg: &Config) -> PathBuf {
    let candidates = [
        PathBuf::from("/usr/share/novnc"),
        PathBuf::from("/usr/share/webapps/novnc"),
        cfg.app_dir.join("novnc"),
        cfg.base_dir.join("novnc"),
    ];
    for d in candidates {
        if d.is_dir() {
            return d;
        }
    }
    PathBuf::from("/usr/share/novnc")
}

fn is_executable(p: &FsPath) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if !p.is_file() {
        return false;
    }
    match std::fs::metadata(p) {
        Ok(m) => m.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// PATH 上に実行ファイルがあるか (shutil.which 相当)。
fn which(cmd: &str) -> bool {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path_var).any(|dir| is_executable(&dir.join(cmd)))
}

/// websockify コマンドの探索。候補順は app.py の _websockify_cmd と同一
/// (PATH → /usr/local/bin → 配置先 venv)。APP_DIR 側の venv も最後に見る。
fn websockify_cmd(cfg: &Config) -> PathBuf {
    if which("websockify") {
        return PathBuf::from("websockify");
    }
    let candidates = [
        PathBuf::from("/usr/local/bin/websockify"),
        cfg.base_dir.join("venv").join("bin").join("websockify"),
        cfg.app_dir.join("venv").join("bin").join("websockify"),
    ];
    for cmd in candidates {
        if is_executable(&cmd) {
            return cmd;
        }
    }
    PathBuf::from("websockify")
}

// ============================================================
// websockify 管理 (app.py 行3228〜3334)
// ============================================================

/// websockify 子プロセス (app.py の _websockify_procs["_main"] 相当)。
fn websockify_proc() -> &'static Mutex<Option<tokio::process::Child>> {
    static PROC: OnceLock<Mutex<Option<tokio::process::Child>>> = OnceLock::new();
    PROC.get_or_init(|| Mutex::new(None))
}

/// targets cfg は base_dir/websockify-targets.cfg
/// (app.py では app.py と同じディレクトリ)。
fn websockify_targets(cfg: &Config) -> PathBuf {
    cfg.base_dir.join("websockify-targets.cfg")
}

/// トークンとして URL に埋める VM 名のエンコード。
/// app.py は生の名前を埋めるが、空白等でリクエスト行が壊れるため
/// 非予約文字以外を %XX にする (websockify の TokenFile は
/// クエリを parse_qs で復号するのでトークン照合は一致する)。
fn token_encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn ws_url(host: &str, vm_name: Option<&str>) -> String {
    let mut url = format!("wss://{}/websockify", host);
    if let Some(name) = vm_name {
        url.push_str(&format!("?token={}", token_encode(name)));
    }
    url
}

/// virsh dumpxml の graphics から VNC ポートを取得する (_vm_vnc_port)。
/// 最初の type="vnc" の graphics のみ見て、port が数字でなければ None。
fn vnc_port_from_xml(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    for node in doc.descendants() {
        if node.has_tag_name("graphics") && node.attribute("type") == Some("vnc") {
            let port = node.attribute("port").unwrap_or("");
            if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                return Some(port.to_string());
            }
            return None;
        }
    }
    None
}

async fn vm_vnc_port(name: &str) -> Option<String> {
    let xml = virsh(&["dumpxml", name]).await.ok()?;
    vnc_port_from_xml(&xml)
}

/// 稼働中 VM 全ての VNC ポートを targets ファイルへ書く (_write_targets)。
/// 一時ファイルへ書いて rename する原子的な置換も同じ。
async fn write_targets(cfg: &Config) -> std::io::Result<()> {
    let mut lines: Vec<String> = Vec::new();
    if let Ok(out) = virsh(&["list", "--name"]).await {
        for name in out.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
            if let Some(port) = vm_vnc_port(name).await {
                lines.push(format!("{}: 127.0.0.1:{}", name, port));
            }
        }
    }
    let targets = websockify_targets(cfg);
    let tmp = targets.with_extension("cfg.tmp");
    let body = if lines.is_empty() {
        String::new()
    } else {
        lines.join("\n") + "\n"
    };
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &targets)?;
    Ok(())
}

/// websockify が起動していなければ起動する (_ensure_websockify)。
/// 起動できなければ false。既に外部で起動済みの場合、ここで起動した
/// 子はポート競合で即終了するが、warmup は既存プロセスに対して成功する
/// (app.py でも同じ挙動)。
fn ensure_websockify(cfg: &Config) -> bool {
    let mut guard = match websockify_proc().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(child) = guard.as_mut() {
        match child.try_wait() {
            Ok(None) => return true, // 生存中
            _ => *guard = None,      // 終了済み・不明なら起動し直す
        }
    }
    let cmd = websockify_cmd(cfg);
    let spawned = tokio::process::Command::new(&cmd)
        .arg("--web")
        .arg(novnc_dir(cfg))
        .arg("--token-plugin")
        .arg("TokenFile")
        .arg("--token-source")
        .arg(websockify_targets(cfg))
        .arg(format!("127.0.0.1:{}", WEBSOCKIFY_PORT))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(child) => {
            *guard = Some(child);
            true
        }
        Err(_) => false,
    }
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    // /dev/urandom が読めない場合のフォールバック (時刻+pid の xorshift)。
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15)
        ^ ((std::process::id() as u64) << 32)
        | 1;
    for b in buf.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *b = (state >> 32) as u8;
    }
    buf
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w == needle)
}

/// websockify 経由で VM の VNC ポートまで WebSocket アップグレードし、
/// RFB グリーティングが中継されるまで待つ (_ws_warmup)。
/// websockify の forkserver を起動させ、初回接続の競合を吸収して
/// ブラウザの初回接続を安定させる。
async fn ws_warmup(vm_name: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let connect = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::net::TcpStream::connect(("127.0.0.1", WEBSOCKIFY_PORT)),
        )
        .await;
        let mut sock = match connect {
            Ok(Ok(s)) => s,
            _ => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if warmup_once(&mut sock, vm_name, deadline).await {
            return true;
        }
        let _ = sock.shutdown().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

async fn warmup_once(
    sock: &mut tokio::net::TcpStream,
    vm_name: &str,
    deadline: tokio::time::Instant,
) -> bool {
    let key = BASE64.encode(random_bytes(16));
    let req = format!(
        "GET /?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        token_encode(vm_name),
        WEBSOCKIFY_PORT,
        key
    );
    if sock.write_all(req.as_bytes()).await.is_err() {
        return false;
    }
    // ヘッダ終端まで読む (recv ごとのタイムアウトは app.py と同じ2秒)。
    let mut resp: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while !contains_bytes(&resp, b"\r\n\r\n") {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => resp.extend_from_slice(&chunk[..n]),
        }
    }
    if !contains_bytes(&resp, b"101") {
        return false;
    }
    // ヘッダ以降に RFB グリーティング (WSフレーム内) が来るまで読む。
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(resp.len());
    let mut rest: Vec<u8> = resp[header_end..].to_vec();
    while !contains_bytes(&rest, b"RFB") {
        if rest.len() >= 8192 || tokio::time::Instant::now() >= deadline {
            return false;
        }
        match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => rest.extend_from_slice(&chunk[..n]),
        }
    }
    contains_bytes(&rest, b"RFB")
}

// ============================================================
// console-proxy / vm_console / novnc_static (app.py 行3872〜3913)
// ============================================================

async fn console_proxy_delete() -> Response {
    json_ok(json!({ "success": true }))
}

async fn console_proxy_post(
    State(st): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    // VM の存在確認と VNC ポート取得 (lookupByName + _vm_vnc_port 相当)。
    let xml = match virsh(&["dumpxml", &name]).await {
        Ok(x) => x,
        Err(_) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("VM '{}' が見つかりません", name),
            )
        }
    };
    if vnc_port_from_xml(&xml).is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "VNCポートが未割り当てです（VMが起動していない可能性があります）",
        );
    }
    if !ensure_websockify(&st.cfg) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "websockify/noVNCが見つかりません。インストールスクリプトを再実行してください",
        );
    }
    if let Err(e) = write_targets(&st.cfg).await {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("websockify targets の書き込みに失敗しました: {}", e),
        );
    }
    if !ws_warmup(&name, Duration::from_secs(10)).await {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "コンソールの準備に失敗しました。もう一度お試しください",
        );
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("127.0.0.1:{}", st.cfg.port));
    json_ok(json!({
        "ws_port": WEBSOCKIFY_PORT,
        "ws_url": ws_url(&host, Some(&name)),
    }))
}

async fn vm_console(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    render(&st.cfg, "vm_console.html", json!({ "vm_name": name })).await
}

/// noVNC の静的配信 (Flask send_from_directory 相当)。
/// ディレクトリ外への脱出は 404 にする。
async fn novnc_static(State(st): State<AppState>, Path(filename): Path<String>) -> Response {
    let dir = novnc_dir(&st.cfg);
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Not Found",
        )
            .into_response()
    };
    let (Ok(dir_canon), Ok(file_canon)) = (
        std::fs::canonicalize(&dir),
        std::fs::canonicalize(dir.join(&filename)),
    ) else {
        return not_found();
    };
    if !file_canon.starts_with(&dir_canon) || !file_canon.is_file() {
        return not_found();
    }
    let bytes = match tokio::fs::read(&file_canon).await {
        Ok(b) => b,
        Err(_) => return not_found(),
    };
    let ext = file_canon
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    // Flask (mimetypes) と同じ Content-Type に寄せる。
    let content_type = match ext.as_str() {
        "js" | "mjs" => "text/javascript; charset=utf-8".to_string(),
        "html" | "htm" => "text/html; charset=utf-8".to_string(),
        "css" => "text/css; charset=utf-8".to_string(),
        "json" => "application/json".to_string(),
        "svg" => "image/svg+xml".to_string(),
        "wasm" => "application/wasm".to_string(),
        _ => mime_guess::from_path(&file_canon)
            .first_or_octet_stream()
            .to_string(),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| not_found())
}

// ============================================================
// SSH 接続先 IP の解決 (app.py 行3628〜3787、4050〜4056)
// 表示用と同じ解決 (古いDHCPリースの除外) を使う。
// ============================================================

#[derive(Clone)]
struct VmInterface {
    mac: String,
    ip: String,
}

/// `virsh domifaddr --full` の出力を [{mac, ip}] に変換する (_parse_domifaddr)。
fn parse_domifaddr(output: &str) -> Vec<VmInterface> {
    let mut interfaces = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let ip = parts[3].split('/').next().unwrap_or("");
        if ip.parse::<std::net::IpAddr>().is_err() {
            continue; // ヘッダー行・区切り行など
        }
        interfaces.push(VmInterface {
            mac: parts[1].to_lowercase(),
            ip: ip.to_string(),
        });
    }
    interfaces
}

/// sudo virsh domifaddr (app.py の _run_domifaddr と同じく sudo 経由、10秒)。
async fn run_domifaddr(name: &str, source: Option<&str>) -> Vec<VmInterface> {
    let mut args: Vec<&str> = vec![
        "virsh", "-c", "qemu:///system", "domifaddr", name, "--full",
    ];
    if let Some(s) = source {
        args.push("--source");
        args.push(s);
    }
    let out = run_timeout("sudo", &args, 10_000).await;
    if out.code != 0 {
        return Vec::new();
    }
    parse_domifaddr(&out.stdout)
}

fn ips_by_mac(interfaces: &[VmInterface]) -> HashMap<String, HashSet<String>> {
    let mut by_mac: HashMap<String, HashSet<String>> = HashMap::new();
    for iface in interfaces {
        if !iface.mac.is_empty() && iface.mac != "-" && !iface.ip.is_empty() {
            by_mac
                .entry(iface.mac.clone())
                .or_default()
                .insert(iface.ip.clone());
        }
    }
    by_mac
}

/// VM が接続するネットワークの DHCP リース {ip: expirytime} (_vm_lease_expiries)。
/// libvirt の DHCPLeases の代わりに virsh net-dhcp-leases を解析する。
/// 期限は大小比較にしか使わないため、naive 日時の epoch 秒でよい。
async fn vm_lease_expiries(name: &str) -> HashMap<String, i64> {
    let mut expiries: HashMap<String, i64> = HashMap::new();
    let Ok(xml) = virsh(&["dumpxml", name]).await else {
        return expiries;
    };
    let mut networks: HashSet<String> = HashSet::new();
    if let Ok(doc) = roxmltree::Document::parse(&xml) {
        for node in doc.descendants() {
            // interface/source の network 属性
            if node.has_tag_name("source")
                && node.parent().map(|p| p.has_tag_name("interface")) == Some(true)
            {
                if let Some(net) = node.attribute("network") {
                    if !net.is_empty() {
                        networks.insert(net.to_string());
                    }
                }
            }
        }
    }
    for net_name in networks {
        let Ok(out) = virsh(&["net-dhcp-leases", &net_name]).await else {
            continue;
        };
        for line in out.lines() {
            // 列: Expiry Time / MAC / Protocol / IP/prefix / Hostname / Client ID
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }
            let ip = parts[4].split('/').next().unwrap_or("");
            if ip.parse::<std::net::IpAddr>().is_err() {
                continue;
            }
            let Some(expiry) = parse_naive_datetime(parts[0], parts[1]) else {
                continue;
            };
            let entry = expiries.entry(ip.to_string()).or_insert(expiry);
            *entry = (*entry).max(expiry);
        }
    }
    expiries
}

/// "YYYY-MM-DD" と "HH:MM:SS" を epoch 秒相当の単調な値へ変換する
/// (リース期限の大小比較専用なのでタイムゾーンは考慮しない)。
fn parse_naive_datetime(date: &str, time: &str) -> Option<i64> {
    let d: Vec<i64> = date.split('-').map(|s| s.parse().ok()).collect::<Option<_>>()?;
    let t: Vec<i64> = time.split(':').map(|s| s.parse().ok()).collect::<Option<_>>()?;
    if d.len() != 3 || t.len() != 3 {
        return None;
    }
    // days_from_civil (Howard Hinnant のアルゴリズム)
    let (y, m, day) = (d[0], d[1], d[2]);
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + t[0] * 3600 + t[1] * 60 + t[2])
}

/// 同一MACに複数のIPがある場合は、実際に使われているIPだけに絞る
/// (_dedupe_vm_interfaces)。裏付けは ゲストエージェント報告 →
/// ホストARP実績 → 最新リース の順。裏付けが無い場合は従来どおり残す。
fn dedupe_vm_interfaces(
    interfaces: Vec<VmInterface>,
    agent_by_mac: Option<&HashMap<String, HashSet<String>>>,
    arp_by_mac: Option<&HashMap<String, HashSet<String>>>,
    lease_expiries: Option<&HashMap<String, i64>>,
) -> Vec<VmInterface> {
    let mut rows: Vec<VmInterface> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for iface in interfaces {
        let key = (iface.mac.clone(), iface.ip.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.insert(key);
        rows.push(iface);
    }

    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, iface) in rows.iter().enumerate() {
        let mac = iface.mac.to_lowercase();
        let key = if mac.is_empty() || mac == "-" {
            format!("-{}", idx)
        } else {
            mac
        };
        groups.entry(key).or_default().push(idx);
    }

    let mut keep: HashSet<usize> = (0..rows.len()).collect();
    for (mac, idxs) in &groups {
        let distinct_ips: HashSet<&str> = idxs.iter().map(|&i| rows[i].ip.as_str()).collect();
        if distinct_ips.len() <= 1 {
            continue;
        }
        let mut resolved: Option<Vec<usize>> = None;
        for confirmed in [agent_by_mac, arp_by_mac].into_iter().flatten() {
            if let Some(ips) = confirmed.get(mac) {
                let hits: Vec<usize> = idxs
                    .iter()
                    .copied()
                    .filter(|&i| ips.contains(&rows[i].ip))
                    .collect();
                if !hits.is_empty() {
                    resolved = Some(hits);
                    break;
                }
            }
        }
        if resolved.is_none() {
            if let Some(expiries) = lease_expiries {
                if !expiries.is_empty() {
                    let known: Vec<(i64, usize)> = idxs
                        .iter()
                        .copied()
                        .filter_map(|i| expiries.get(&rows[i].ip).map(|&e| (e, i)))
                        .collect();
                    if !known.is_empty() {
                        let best = known.iter().map(|&(e, _)| e).max().unwrap();
                        let winners: Vec<usize> = known
                            .iter()
                            .filter(|&&(e, _)| e == best)
                            .map(|&(_, i)| i)
                            .collect();
                        let winner_ips: HashSet<&str> =
                            winners.iter().map(|&i| rows[i].ip.as_str()).collect();
                        if winner_ips.len() == 1 {
                            resolved = Some(winners);
                        }
                    }
                }
            }
        }
        if let Some(resolved) = resolved {
            let resolved_set: HashSet<usize> = resolved.into_iter().collect();
            for &i in idxs {
                if !resolved_set.contains(&i) {
                    keep.remove(&i);
                }
            }
        }
    }
    rows.into_iter()
        .enumerate()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, iface)| iface)
        .collect()
}

/// ゲストのIP一覧を返す (同一MACの古いDHCPリースは実IPに絞り込む)。
async fn vm_interfaces(name: &str) -> Vec<VmInterface> {
    let mut interfaces = run_domifaddr(name, Some("lease")).await;
    if interfaces.is_empty() {
        interfaces = run_domifaddr(name, Some("arp")).await;
        if interfaces.is_empty() {
            interfaces = run_domifaddr(name, None).await;
        }
    }
    if interfaces.is_empty() {
        return Vec::new();
    }
    let by_mac = ips_by_mac(&interfaces);
    let has_duplicate = by_mac.values().any(|ips| ips.len() > 1);
    if !has_duplicate {
        return dedupe_vm_interfaces(interfaces, None, None, None);
    }
    let agent = ips_by_mac(&run_domifaddr(name, Some("agent")).await);
    let arp = ips_by_mac(&run_domifaddr(name, Some("arp")).await);
    let expiries = vm_lease_expiries(name).await;
    dedupe_vm_interfaces(interfaces, Some(&agent), Some(&arp), Some(&expiries))
}

/// SSH 接続先のIPv4を返す (_vm_ssh_ip)。
async fn vm_ssh_ip(name: &str) -> Option<String> {
    for iface in vm_interfaces(name).await {
        let ip = iface.ip;
        if ip.contains(':') || ip.starts_with("127.") || ip.starts_with("169.254.") {
            continue;
        }
        return if ip.is_empty() { None } else { Some(ip) };
    }
    None
}

// ============================================================
// SSH Terminal (WebSocket + PTY) (app.py 行3915〜4194)
// SSHセッションをWebSocketの寿命から切り離して永続化する。
// ブラウザ/タブを閉じてWSが切れても ssh プロセスと PTY は生かし続け、
// 同じセッションIDで再接続すればスクロールバックごと復元される。
// 終了は「切断」ボタン(DELETE /api/ssh/session/<id>)の明示操作、
// または ssh プロセス自身の終了時のみ。
// ============================================================

const SSH_BUFFER_LIMIT: usize = 256 * 1024; // スクロールバック保持上限(バイト)

/// 1セッション = PTY + sshプロセス + 出力バッファ + 購読中のWebSocket群。
struct SshSession {
    id: String,
    name: String,
    user: String,
    created_at: f64,
    alive: AtomicBool,
    buffer: Mutex<Vec<u8>>,
    subscribers: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    /// 再接続時の初期送信 (セッションID + スクロールバック) と
    /// reader の配信の順序が入れ替わらないようにするロック。
    /// reader スレッドは blocking_lock、WS ハンドラは lock().await で取る。
    order: tokio::sync::Mutex<()>,
}

impl SshSession {
    fn append_output(&self, data: &[u8]) {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.extend_from_slice(data);
            if buf.len() > SSH_BUFFER_LIMIT {
                let overflow = buf.len() - SSH_BUFFER_LIMIT;
                buf.drain(..overflow);
            }
        }
    }

    fn buffer_text(&self) -> String {
        match self.buffer.lock() {
            Ok(buf) => String::from_utf8_lossy(&buf).to_string(),
            Err(poisoned) => String::from_utf8_lossy(&poisoned.into_inner()).to_string(),
        }
    }

    /// 全購読WSへ送信。失敗した購読者は取り除く。
    fn broadcast(&self, message: &str) {
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.retain(|tx| tx.send(message.to_string()).is_ok());
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "user": self.user,
            "created_at": self.created_at,
        })
    }
}

fn ssh_sessions() -> &'static Mutex<HashMap<String, Arc<SshSession>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<SshSession>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get_ssh_session(session_id: &str) -> Option<Arc<SshSession>> {
    let session = ssh_sessions()
        .lock()
        .ok()
        .and_then(|map| map.get(session_id).cloned());
    match session {
        Some(s) if s.alive.load(Ordering::SeqCst) => Some(s),
        _ => None,
    }
}

/// セッションを終了させ、ssh プロセスを確実に停止・回収する
/// (_terminate_ssh_session)。ブロッキング処理を含むため、
/// async 側からは spawn_blocking 経由で呼ぶ。
fn terminate_ssh_session(session_id: &str, notify: bool) -> bool {
    let session = match ssh_sessions().lock() {
        Ok(mut map) => map.remove(session_id),
        Err(_) => None,
    };
    let Some(session) = session else {
        return false;
    };
    session.alive.store(false, Ordering::SeqCst);
    if notify {
        session.broadcast(
            &json!({ "type": "closed", "reason": "セッションが終了しました" }).to_string(),
        );
    }
    if let Ok(mut subs) = session.subscribers.lock() {
        subs.clear();
    }
    // 子(ssh)を終了させると PTY マスターの read が EOF/EIO で抜ける。
    if let Ok(mut child) = session.child.lock() {
        if let Some(pid) = child.process_id() {
            for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGKILL] {
                let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
                if rc != 0 {
                    break; // 既に居ない (app.py の OSError で break と同じ)
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = child.try_wait(); // waitpid(WNOHANG) 相当の回収
    }
    // PTY マスターへの書き込み側を閉じる (os.close(master_fd) 相当)。
    // 以後の input は sink へ捨てられ、app.py で OSError を握り潰すのと同じ。
    if let Ok(mut writer) = session.writer.lock() {
        *writer = Box::new(std::io::sink());
    }
    true
}

/// ssh 出力を読み続け、バッファへ蓄積しつつ購読WSへ配信する
/// (_ssh_reader_loop)。購読者が0でも動作し続けるため、
/// ブラウザを閉じても接続が維持される。
fn ssh_reader_loop(session: Arc<SshSession>, mut reader: Box<dyn Read + Send>) {
    let mut chunk = [0u8; 4096];
    while session.alive.load(Ordering::SeqCst) {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let data = &chunk[..n];
                // 初期送信との順序保証のため order ロック下で蓄積+配信する。
                let _guard = session.order.blocking_lock();
                session.append_output(data);
                session.broadcast(
                    &json!({
                        "type": "output",
                        "data": String::from_utf8_lossy(data).to_string(),
                    })
                    .to_string(),
                );
            }
        }
    }
    // ssh が自ら終了した場合もセッションを片付ける。
    terminate_ssh_session(&session.id, true);
}

fn new_session_id() -> String {
    // uuid.uuid4().hex 相当 (32桁16進)。
    random_bytes(16)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// ユーザー名の検証: [A-Za-z_][A-Za-z0-9._-]*\$? の fullmatch。
fn valid_ssh_user(user: &str) -> bool {
    let body = user.strip_suffix('$').unwrap_or(user);
    let mut chars = body.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// VM の存在と稼働状態。見つからなければ None (lookupByName 失敗相当)、
/// 見つかれば isActive 相当の bool。
async fn vm_active(name: &str) -> Option<bool> {
    let out = virsh(&["dominfo", name]).await.ok()?;
    for line in out.lines() {
        if let Some(state) = line.strip_prefix("State:") {
            // libvirt の isActive は shut off 以外 (paused / shutdown 中含む)。
            return Some(state.trim().to_lowercase() != "shut off");
        }
    }
    Some(false)
}

#[derive(Deserialize)]
struct SshQuery {
    user: Option<String>,
    session: Option<String>,
}

async fn ws_ssh(
    ws: WebSocketUpgrade,
    Path(name): Path<String>,
    Query(q): Query<SshQuery>,
) -> Response {
    ws.on_upgrade(move |socket| handle_ws_ssh(socket, name, q))
}

async fn send_ws_error(socket: &mut WebSocket, data: String) {
    let msg = json!({ "type": "error", "data": data }).to_string();
    let _ = socket.send(Message::Text(msg.into())).await;
}

async fn handle_ws_ssh(mut socket: WebSocket, name: String, q: SshQuery) {
    let active = vm_active(&name).await;
    let Some(active) = active else {
        send_ws_error(
            &mut socket,
            format!("\x1b[31mVM '{}' が見つかりません\x1b[0m", name),
        )
        .await;
        return;
    };

    let user = q.user.unwrap_or_else(|| "root".to_string());
    if !valid_ssh_user(&user) {
        send_ws_error(&mut socket, "\x1b[31m不正なユーザー名です\x1b[0m".to_string()).await;
        return;
    }

    // 再接続: 生存中のセッションIDが指定されれば再アタッチし、sshを起動し直さない。
    let requested = q.session.unwrap_or_default();
    let requested = requested.trim();
    let mut session = if requested.is_empty() {
        None
    } else {
        get_ssh_session(requested)
    };
    if let Some(s) = &session {
        if s.name != name || s.user != user {
            session = None;
        }
    }

    let session = match session {
        Some(s) => s,
        None => {
            let ip = if active { vm_ssh_ip(&name).await } else { None };
            let Some(ip) = ip else {
                send_ws_error(
                    &mut socket,
                    "\x1b[31mIPアドレスを取得できません（VMが稼働していないか、ネットワーク未接続です）\x1b[0m"
                        .to_string(),
                )
                .await;
                return;
            };
            match spawn_ssh_session(&name, &user, &ip) {
                Ok(s) => s,
                Err(e) => {
                    // app.py では exec 失敗時に子が 127 で終了し closed が届く。
                    // PTY/ssh 起動自体の失敗はここで error として返す。
                    send_ws_error(
                        &mut socket,
                        format!("\x1b[31mSSHセッションを開始できません: {}\x1b[0m", e),
                    )
                    .await;
                    return;
                }
            }
        }
    };

    // このWSを購読者に登録し、セッションIDと過去出力を最初に送る。
    // order ロックを保持したまま送ることで reader の配信と順序が入れ替わらない。
    let (mut sender, mut receiver) = socket.split();
    let send_task = {
        let _guard = session.order.lock().await;
        if !session.alive.load(Ordering::SeqCst) {
            let msg =
                json!({ "type": "closed", "reason": "セッションが終了しました" }).to_string();
            let _ = sender.send(Message::Text(msg.into())).await;
            return;
        }
        let snapshot = session.buffer_text();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        if let Ok(mut subs) = session.subscribers.lock() {
            subs.push(tx);
        }
        let session_msg = json!({ "type": "session", "id": session.id }).to_string();
        if sender
            .send(Message::Text(session_msg.into()))
            .await
            .is_err()
        {
            return; // 購読者は次回 broadcast 時に取り除かれる
        }
        if !snapshot.is_empty() {
            let msg = json!({ "type": "output", "data": snapshot }).to_string();
            if sender.send(Message::Text(msg.into())).await.is_err() {
                return;
            }
        }
        // 購読キューへ溜まった配信は初期送信の後に流れる。
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if sender.send(Message::Text(message.into())).await.is_err() {
                    break;
                }
            }
        })
    };

    // 入力・リサイズの受信ループ。ブラウザを閉じただけでは終了しない。
    while let Some(Ok(msg)) = receiver.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(data) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !data.is_object() {
            continue;
        }
        match data.get("type").and_then(|t| t.as_str()) {
            Some("input") => {
                // app.py: str(data.get("data", "")).encode("utf-8")
                let text = match data.get("data") {
                    None => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) => "None".to_string(),
                    Some(Value::Bool(b)) => {
                        if *b { "True" } else { "False" }.to_string()
                    }
                    Some(other) => other.to_string(),
                };
                if let Ok(mut writer) = session.writer.lock() {
                    let _ = writer.write_all(text.as_bytes());
                    let _ = writer.flush();
                }
            }
            Some("resize") => {
                // app.py: int(rows=24) / int(cols=80) を struct "HHHH" に詰める。
                // 変換できない・範囲外の値は例外として握り潰される。
                let rows = parse_winsize(data.get("rows"), 24);
                let cols = parse_winsize(data.get("cols"), 80);
                if let (Some(rows), Some(cols)) = (rows, cols) {
                    if let Ok(master) = session.master.lock() {
                        let _ = master.resize(PtySize {
                            rows: rows.max(1),
                            cols: cols.max(1),
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    // 購読を外すだけに留める (セッションは生かし続ける)。
    send_task.abort();
    {
        let mut subs = session.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|tx| !tx.is_closed());
    }
}

/// resize の rows/cols を u16 に変換する。欠落時は既定値、
/// 変換不能・範囲外 (struct pack の例外相当) は None。
fn parse_winsize(v: Option<&Value>, default: i64) -> Option<u16> {
    let n: i64 = match v {
        None => default,
        Some(Value::Number(num)) => {
            if let Some(i) = num.as_i64() {
                i
            } else if let Some(u) = num.as_u64() {
                i64::try_from(u).ok()?
            } else {
                num.as_f64()? as i64 // int(24.9) == 24 と同じ切り捨て
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().ok()?,
        Some(_) => return None,
    };
    u16::try_from(n).ok()
}

/// PTY 上で ssh を起動し、セッションを登録して reader スレッドを始める。
fn spawn_ssh_session(name: &str, user: &str, ip: &str) -> Result<Arc<SshSession>, String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new("ssh");
    cmd.args([
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "ConnectTimeout=10",
        &format!("{}@{}", user, ip),
    ]);
    cmd.env("TERM", "xterm-256color");
    cmd.env_remove("SSH_AUTH_SOCK");
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| e.to_string())?;
    drop(pair.slave);
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

    let session = Arc::new(SshSession {
        id: new_session_id(),
        name: name.to_string(),
        user: user.to_string(),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        alive: AtomicBool::new(true),
        buffer: Mutex::new(Vec::new()),
        subscribers: Mutex::new(Vec::new()),
        writer: Mutex::new(writer),
        master: Mutex::new(pair.master),
        child: Mutex::new(child),
        order: tokio::sync::Mutex::new(()),
    });
    if let Ok(mut map) = ssh_sessions().lock() {
        map.insert(session.id.clone(), session.clone());
    }
    let reader_session = session.clone();
    std::thread::spawn(move || ssh_reader_loop(reader_session, reader));
    Ok(session)
}

#[derive(Deserialize)]
struct SessionsQuery {
    name: Option<String>,
}

/// 稼働中のSSHセッション一覧 (ブラウザ再開時の自動再接続用)。
async fn api_ssh_sessions(Query(q): Query<SessionsQuery>) -> Response {
    let mut sessions: Vec<Value> = match ssh_sessions().lock() {
        Ok(map) => map
            .values()
            .filter(|s| s.alive.load(Ordering::SeqCst))
            .map(|s| s.to_json())
            .collect(),
        Err(_) => Vec::new(),
    };
    if let Some(name) = &q.name {
        sessions.retain(|s| s.get("name").and_then(|n| n.as_str()) == Some(name.as_str()));
    }
    sessions.sort_by(|a, b| {
        let ca = a.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cb = b.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal)
    });
    json_ok(Value::Array(sessions))
}

/// 「切断」ボタン用。SSHセッションを明示的に終了する。
async fn api_ssh_session_delete(Path(session_id): Path<String>) -> Response {
    let ok = tokio::task::spawn_blocking(move || terminate_ssh_session(&session_id, true))
        .await
        .unwrap_or(false);
    json_ok(json!({ "success": ok }))
}

// ============================================================
// サーバ再起動・更新 (app.py 行4196〜4264)
// 更新は app.py と同じく INSTALL_SCRIPT_URL の統合インストール
// スクリプトをダウンロードして sudo bash で実行する方式を維持する。
// sync-*.sh は開発用チェックアウトからの同期用で、インストール先
// ホストには存在しないため、更新経路としては使わない。
// ============================================================

async fn server_restart() -> Response {
    tokio::spawn(async {
        let _ = tokio::process::Command::new("sudo")
            .args(["systemctl", "restart", "vm-manage"])
            .status()
            .await;
    });
    json_ok(json!({ "success": true }))
}

struct UpdateState {
    running: bool,
    success: Option<bool>,
    log: String,
}

fn update_state() -> &'static Mutex<UpdateState> {
    static STATE: OnceLock<Mutex<UpdateState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(UpdateState {
            running: false,
            success: None,
            log: String::new(),
        })
    })
}

async fn server_update() -> Response {
    {
        let mut state = match update_state().lock() {
            Ok(s) => s,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.running {
            return json_err(StatusCode::CONFLICT, "アップデートが既に実行中です");
        }
        state.running = true;
        state.success = None;
        state.log = String::new();
    }
    tokio::spawn(run_update());
    json_ok(json!({ "success": true }))
}

async fn server_update_status() -> Response {
    let state = match update_state().lock() {
        Ok(s) => s,
        Err(poisoned) => poisoned.into_inner(),
    };
    json_ok(json!({
        "running": state.running,
        "success": state.success,
        "log": state.log,
    }))
}

fn set_update_result(success: bool, log: String) {
    if let Ok(mut state) = update_state().lock() {
        state.success = Some(success);
        state.log = log;
    }
}

/// タイムアウト付きでコマンドを実行し (終了コード, stdout, stderr) を返す。
/// タイムアウト時は子を kill する (subprocess.run(timeout=...) 相当)。
async fn run_with_timeout(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let child = tokio::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "Command '{} {}' timed out after {} seconds",
            cmd,
            args.join(" "),
            timeout.as_secs()
        )),
    }
}

async fn run_update() {
    // tempfile.mkstemp(prefix="install-vmmanager-", suffix=".sh") 相当。
    let script_path = std::env::temp_dir().join(format!(
        "install-vmmanager-{}-{}.sh",
        std::process::id(),
        new_session_id()
    ));
    let result = run_update_inner(&script_path).await;
    if let Err(e) = result {
        set_update_result(false, e);
    }
    let _ = std::fs::remove_file(&script_path);
    if let Ok(mut state) = update_state().lock() {
        state.running = false;
    }
}

async fn run_update_inner(script_path: &FsPath) -> Result<(), String> {
    std::fs::write(script_path, "").map_err(|e| e.to_string())?;
    let script_str = script_path.to_string_lossy().to_string();

    let (code, _stdout, stderr) = run_with_timeout(
        "curl",
        &["-fsSL", "-o", &script_str, INSTALL_SCRIPT_URL],
        Duration::from_secs(120),
    )
    .await?;
    if code != 0 {
        set_update_result(
            false,
            format!(
                "スクリプトのダウンロードに失敗しました\n{}",
                stderr.trim()
            ),
        );
        return Ok(());
    }

    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(script_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    let (code, stdout, stderr) =
        run_with_timeout("sudo", &["bash", &script_str], Duration::from_secs(3600)).await?;
    let log = format!("{}\n{}", stdout, stderr).trim().to_string();
    // どのディストロとして実行されたか分かるよう先頭に付記する。
    // log[-5000:] と同じく末尾5000文字を保持する。
    let tail: String = {
        let chars: Vec<char> = log.chars().collect();
        let start = chars.len().saturating_sub(5000);
        chars[start..].iter().collect()
    };
    set_update_result(
        code == 0,
        format!("[distro: {}]\n{}", detect_distro(), tail),
    );
    Ok(())
}
