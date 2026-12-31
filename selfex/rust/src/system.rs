//! selfEx system 部: OnlyOffice ブリッジ/連携・フォント・version/update/restart・
//! config・favorites・Web サーバ公開機能。
//! 原本 server.js.template 行 1127〜2262（＋共通ヘルパー行 85〜269 の該当分）の移植。

use crate::common::{
    os_is_arch, pkg_install, safe_resolve, send_err, sh, to_rel, AppState, Config, ShError,
};
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::stream;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{mpsc, oneshot};

const OO_DIR: &str = "/opt/onlyoffice";
const OO_COMPOSE_FILE: &str = "/opt/onlyoffice/docker-compose.yml";
const OO_SERVICE_NAME: &str = "selfex";
const OO_NET_NAME: &str = "onlyoffice_default";
const FAV_FILE: &str = "/var/lib/selfex/favorites.json";
const WEB_STATE_FILE: &str = "/var/lib/selfex/webserver.json";

/* ── モジュール内状態 ── */

#[derive(Default)]
struct Inner {
    oo_installing: bool,
    ff_installing: bool,
    up_updating: bool,
    web_folder: String,
    web_starting: bool,
    web_listening: bool,
    web_shutdown: Option<oneshot::Sender<()>>,
    web_handle: Option<tokio::task::JoinHandle<()>>,
    bridge_ips: HashSet<String>,
    bridge_router: Option<Router>,
}

static STATE: OnceLock<Mutex<Inner>> = OnceLock::new();
static FAV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock_state() -> MutexGuard<'static, Inner> {
    STATE
        .get_or_init(|| Mutex::new(Inner::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

type FlagFn = fn(&mut Inner) -> &mut bool;

fn flag_try_set(f: FlagFn) -> bool {
    let mut st = lock_state();
    let v = f(&mut st);
    if *v {
        false
    } else {
        *v = true;
        true
    }
}

fn flag_set(f: FlagFn, val: bool) {
    *f(&mut lock_state()) = val;
}

fn flag_get(f: FlagFn) -> bool {
    *f(&mut lock_state())
}

/* ── 小物ヘルパー ── */

fn json_resp(v: Value) -> Response {
    Json(v).into_response()
}

fn text_html_resp(status: u16, body: &str) -> Response {
    // Express res.send(string) 相当
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len().to_string())
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn body_json(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}))
}

/// JS の String(v || '') 相当（文字列・数値・真偽値のみ）
fn js_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "true".to_string(),
        _ => String::new(),
    }
}

fn parse_query(uri: &Uri) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            let dec = |s: &str| {
                percent_encoding::percent_decode_str(&s.replace('+', " "))
                    .decode_utf8_lossy()
                    .into_owned()
            };
            out.insert(dec(k), dec(v));
        }
    }
    out
}

/// JS encodeURIComponent 相当
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~'
            | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// JS encodeURI 相当
fn encode_uri(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')'
            | b';'
            | b'/'
            | b'?'
            | b':'
            | b'@'
            | b'&'
            | b'='
            | b'+'
            | b'$'
            | b','
            | b'#' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn random_hex_32() -> String {
    let mut buf = [0u8; 32];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        if f.read_exact(&mut buf).is_ok() {
            return hex_encode(&buf);
        }
    }
    // フォールバック（通常到達しない）
    let t = crate::common::now_ms();
    hex_encode(&Sha256::digest(format!("{}-{}", t, std::process::id()).as_bytes()))
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// cwd 付き sh（common::sh には cwd が無いため自前実装。エラー形式は common と同型）
async fn sh_cwd(
    cmd: &str,
    args: &[&str],
    timeout_ms: u64,
    cwd: &Path,
) -> Result<(String, String), ShError> {
    let mut c = tokio::process::Command::new(cmd);
    c.args(args)
        .current_dir(cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = c.spawn().map_err(|e| ShError {
        stdout: String::new(),
        stderr: String::new(),
        message: format!("{}: {}", cmd, e),
    })?;
    let out = tokio::time::timeout(Duration::from_millis(timeout_ms.max(1)), child.wait_with_output())
        .await
        .map_err(|_| ShError {
            stdout: String::new(),
            stderr: String::new(),
            message: format!("Command timed out: {} {}", cmd, args.join(" ")),
        })?
        .map_err(|e| ShError {
            stdout: String::new(),
            stderr: String::new(),
            message: e.to_string(),
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if out.status.success() {
        Ok((stdout, stderr))
    } else {
        Err(ShError {
            message: format!("Command failed: {} {} ({})", cmd, args.join(" "), out.status),
            stdout,
            stderr,
        })
    }
}

/// 子プロセスを実行し、stdout/stderr の行（\r 区切り含む）を逐次コールバックへ渡す。
/// 原本の pump と同様、末尾の改行なし残りは捨てる。
async fn stream_child(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    on_line: &mut (dyn FnMut(&str) + Send),
) -> Result<Option<i32>, String> {
    let mut c = tokio::process::Command::new(cmd);
    c.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let mut child = c.spawn().map_err(|e| format!("spawn {} {}", cmd, e))?;
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(pump_lines(out, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(pump_lines(err, tx.clone()));
    }
    drop(tx);
    while let Some(line) = rx.recv().await {
        on_line(&line);
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    Ok(status.code())
}

async fn pump_lines<R: tokio::io::AsyncRead + Unpin>(mut r: R, tx: mpsc::UnboundedSender<String>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        loop {
            let pos = buf.iter().position(|&b| b == b'\n' || b == b'\r');
            match pos {
                Some(i) => {
                    let line: Vec<u8> = buf.drain(..i).collect();
                    // 区切り文字（\r\n はまとめて）を消費
                    if buf.first() == Some(&b'\r') && buf.get(1) == Some(&b'\n') {
                        buf.drain(..2);
                    } else if !buf.is_empty() {
                        buf.drain(..1);
                    }
                    let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
                }
                None => break,
            }
        }
    }
}

/* ── SSE ── */

type SseTx = mpsc::UnboundedSender<(String, Value)>;

fn sse_send(tx: &SseTx, event: &str, data: Value) {
    let _ = tx.send((event.to_string(), data));
}

fn sse_log(tx: &SseTx, msg: &str) {
    sse_send(tx, "log", json!({ "message": msg }));
}

fn sse_response(rx: mpsc::UnboundedReceiver<(String, Value)>) -> Response {
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|(event, data)| {
            (
                Ok::<Event, Infallible>(Event::default().event(event).data(data.to_string())),
                rx,
            )
        })
    });
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    resp.headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    resp.headers_mut()
        .insert(header::CONNECTION, "keep-alive".parse().unwrap());
    resp
}

/* ── MD5（document key 用。md5 クレートが使えないため自前実装） ── */

fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6,
        10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0): (u32, u32, u32, u32) =
        (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476);
    for block in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let k = (((i as f64 + 1.0).sin().abs()) * 4294967296.0).floor() as u32;
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(k)
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = Vec::with_capacity(16);
    for v in [a0, b0, c0, d0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    hex_encode(&out)
}

/* ── OnlyOffice シークレット解決 ──
   解決順: 環境変数 > docker-compose.yml > server/selfex-rust.json > 既定値(cfg)。
   旧 server.js への書き戻し（ooSetServerSecret）は selfex-rust.json (0600) 保存に置換。
   既存 server.js からの読み取りは互換のため残す。シークレット値はログに出さない。 */

fn rust_secret_file(cfg: &Config) -> PathBuf {
    cfg.server_dir.join("selfex-rust.json")
}

fn read_rust_secret(cfg: &Config) -> String {
    if let Ok(txt) = fs::read_to_string(rust_secret_file(cfg)) {
        if let Ok(j) = serde_json::from_str::<Value>(&txt) {
            if let Some(s) = j.get("onlyoffice_secret").and_then(|v| v.as_str()) {
                return s.to_string();
            }
        }
    }
    String::new()
}

fn write_rust_secret(cfg: &Config, secret: &str) -> Result<(), String> {
    let file = rust_secret_file(cfg);
    let mut obj = fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|j| j.as_object().cloned())
        .unwrap_or_default();
    obj.insert(
        "onlyoffice_secret".to_string(),
        Value::String(secret.to_string()),
    );
    let _ = fs::create_dir_all(&cfg.server_dir);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true).mode(0o600);
    let mut f = opts.open(&file).map_err(|e| e.to_string())?;
    f.write_all(serde_json::to_string_pretty(&Value::Object(obj)).unwrap().as_bytes())
        .map_err(|e| e.to_string())?;
    f.write_all(b"\n").map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn oo_read_compose_secret() -> String {
    let txt = match fs::read_to_string(OO_COMPOSE_FILE) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    // /JWT_SECRET:\s*"([^"]+)"/ 相当
    if let Some(pos) = txt.find("JWT_SECRET:") {
        let rest = txt[pos + "JWT_SECRET:".len()..].trim_start();
        if let Some(rest) = rest.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                if end > 0 {
                    return rest[..end].to_string();
                }
            }
        }
    }
    String::new()
}

/// 既存 server.js からシークレットを読む（互換用）。見つからなければ None。
fn oo_read_server_js_secret(cfg: &Config) -> Option<String> {
    let txt = fs::read_to_string(cfg.server_dir.join("server.js")).ok()?;
    let marker = "const ONLYOFFICE_SECRET = process.env.ONLYOFFICE_SECRET || '";
    let pos = txt.find(marker)?;
    let rest = &txt[pos + marker.len()..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// ooCurrentServerSecret 相当（書き戻し先が selfex-rust.json のためそちらを優先）
fn oo_current_server_secret(cfg: &Config) -> String {
    let s = read_rust_secret(cfg);
    if !s.is_empty() {
        return s;
    }
    if let Some(s) = oo_read_server_js_secret(cfg) {
        return s;
    }
    cfg.onlyoffice_secret.clone()
}

/// 実行時に有効なシークレット: 環境変数 > docker-compose.yml > selfex-rust.json > 既定値
fn oo_active_secret(cfg: &Config) -> String {
    if let Ok(v) = std::env::var("ONLYOFFICE_SECRET") {
        if !v.is_empty() {
            return v;
        }
    }
    let s = oo_read_compose_secret();
    if !s.is_empty() {
        return s;
    }
    let s = read_rust_secret(cfg);
    if !s.is_empty() {
        return s;
    }
    cfg.onlyoffice_secret.clone()
}

/* ── JWT (HS256) ── */

fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn sign_jwt(cfg: &Config, payload: &Value) -> String {
    let head = b64url(br#"{"alg":"HS256","typ":"JWT"}"#);
    let body = b64url(payload.to_string().as_bytes());
    let mut mac =
        Hmac::<Sha256>::new_from_slice(oo_active_secret(cfg).as_bytes()).expect("HMAC key");
    mac.update(format!("{}.{}", head, body).as_bytes());
    format!("{}.{}.{}", head, body, b64url(&mac.finalize().into_bytes()))
}

fn verify_jwt(cfg: &Config, token: &str) -> Option<Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(oo_active_secret(cfg).as_bytes()).expect("HMAC key");
    mac.update(format!("{}.{}", parts[0], parts[1]).as_bytes());
    let expected = mac.finalize().into_bytes();
    let sig = URL_SAFE_NO_PAD.decode(parts[2].trim_end_matches('=')).ok()?;
    if expected.len() != sig.len() {
        return None;
    }
    let mut diff: u8 = 0;
    for i in 0..expected.len() {
        diff |= expected[i] ^ sig[i];
    }
    if diff != 0 {
        return None;
    }
    let body = URL_SAFE_NO_PAD.decode(parts[1].trim_end_matches('=')).ok()?;
    serde_json::from_slice(&body).ok()
}

fn get_doc_type(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        ".docx" | ".doc" | ".odt" | ".rtf" | ".txt" | ".md" => "word",
        ".xlsx" | ".xls" | ".ods" | ".csv" => "cell",
        ".pptx" | ".ppt" | ".odp" => "slide",
        _ => "word",
    }
}

/* ── 公開 URL 判定（共通部行 330〜362 相当） ── */

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn is_local_host(host: &str) -> bool {
    let h = host.to_lowercase();
    h == "127.0.0.1"
        || h == "localhost"
        || h.starts_with("127.0.0.1:")
        || h.starts_with("localhost:")
}

fn public_host(cfg: &Config, headers: &HeaderMap) -> String {
    if let Some(h) = header_str(headers, "x-forwarded-host") {
        return h.split(',').next().unwrap_or("").trim().to_string();
    }
    header_str(headers, "host")
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("127.0.0.1:{}", cfg.port))
}

fn public_proto(cfg: &Config, headers: &HeaderMap) -> String {
    if let Some(p) = header_str(headers, "x-forwarded-proto") {
        return p.split(',').next().unwrap_or("").trim().to_string();
    }
    if is_local_host(&public_host(cfg, headers)) {
        "http".to_string()
    } else {
        "https".to_string()
    }
}

fn swap_port(host: &str, port: u16) -> String {
    if let Some(idx) = host.rfind(':') {
        if host[idx + 1..].chars().all(|c| c.is_ascii_digit()) && idx + 1 < host.len() {
            return format!("{}:{}", &host[..idx], port);
        }
    }
    format!("{}:{}", host, port)
}

fn doc_base(cfg: &Config, headers: &HeaderMap) -> String {
    let public = cfg.public_url.trim_end_matches('/');
    if !public.is_empty() {
        return public.to_string();
    }
    let host = public_host(cfg, headers);
    if is_local_host(&host) {
        format!("http://host.docker.internal:{}", cfg.port)
    } else {
        format!("{}://{}", public_proto(cfg, headers), host)
    }
}

fn oo_editor_url(cfg: &Config, headers: &HeaderMap) -> String {
    let url = cfg.onlyoffice_url.trim_end_matches('/');
    if !url.is_empty() {
        return url.to_string();
    }
    format!(
        "{}://{}",
        public_proto(cfg, headers),
        swap_port(&public_host(cfg, headers), cfg.oo_port)
    )
}

/* ── OnlyOffice / Docker ヘルパー（共通部行 85〜269 相当） ── */

async fn oo_healthy(cfg: &Config) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(2500))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    match client
        .get(format!("http://127.0.0.1:{}/healthcheck", cfg.oo_port))
        .send()
        .await
    {
        Ok(r) => r.text().await.map(|t| t.trim() == "true").unwrap_or(false),
        Err(_) => false,
    }
}

async fn oo_container_running() -> bool {
    match sh(
        "docker",
        &["ps", "--filter", "name=onlyoffice", "--filter", "status=running", "-q"],
        15000,
    )
    .await
    {
        Ok(r) => !r.stdout.trim().is_empty(),
        Err(_) => false,
    }
}

async fn oo_compose_command() -> Result<(String, Vec<String>), String> {
    if sh("docker", &["compose", "version"], 20000).await.is_ok() {
        return Ok(("docker".to_string(), vec!["compose".to_string()]));
    }
    if sh("docker-compose", &["version"], 20000).await.is_ok() {
        return Ok(("docker-compose".to_string(), vec![]));
    }
    Err("docker compose プラグインが見つかりません".to_string())
}

async fn oo_docker_daemon_ready(deadline_ms: u64) -> bool {
    let deadline = crate::common::now_ms() + deadline_ms as i64;
    while crate::common::now_ms() < deadline {
        if sh("docker", &["info"], 10000).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(3000)).await;
    }
    false
}

async fn oo_docker_diag() -> String {
    let mut parts: Vec<String> = Vec::new();
    match sh("systemctl", &["is-active", "docker", "containerd"], 10000).await {
        Ok(r) => parts.push(format!(
            "[systemctl] docker/containerd: {}",
            r.stdout.trim().split('\n').collect::<Vec<_>>().join(" ")
        )),
        Err(e) => {
            let out = format!("{}\n{}\n{}", e.stdout, e.message, e.stderr)
                .trim()
                .to_string();
            if !out.is_empty() {
                let joined = out.split('\n').collect::<Vec<_>>().join(" ");
                parts.push(format!(
                    "[systemctl] {}",
                    joined.chars().take(200).collect::<String>()
                ));
            }
        }
    }
    if let Ok(r) = sh("journalctl", &["-u", "docker", "--no-pager", "-n", "20"], 15000).await {
        let lines: Vec<&str> = r.stdout.trim().split('\n').collect();
        let tail = lines[lines.len().saturating_sub(12)..].join("\n");
        if !tail.is_empty() {
            parts.push(format!("[journalctl -u docker]\n{}", tail));
        }
    }
    if let Err(e) = sh("docker", &["info"], 15000).await {
        let src = if !e.stderr.is_empty() {
            &e.stderr
        } else if !e.stdout.is_empty() {
            &e.stdout
        } else {
            &e.message
        };
        let lines: Vec<&str> = src.trim().split('\n').collect();
        let tail = lines[lines.len().saturating_sub(5)..].join("\n");
        if !tail.is_empty() {
            parts.push(format!("[docker info]\n{}", tail));
        }
    }
    let hint = "対処のヒント: sudo systemctl status docker / sudo journalctl -u docker で詳細を確認してください";
    let body = if parts.is_empty() {
        "診断情報を取得できませんでした".to_string()
    } else {
        parts.join("\n")
    };
    format!("{}\n{}", body, hint)
}

async fn oo_dev_lxd_info() -> Option<Value> {
    if !Path::new("/dev/lxd/sock").exists() {
        return None;
    }
    let r = sh(
        "curl",
        &["-sf", "--max-time", "3", "--unix-socket", "/dev/lxd/sock", "http://local/1.0"],
        8000,
    )
    .await
    .ok()?;
    serde_json::from_str(&r.stdout).ok()
}

fn oo_read_attr_current() -> String {
    for f in ["/proc/self/attr/current", "/proc/self/attr/apparmor/current"] {
        if let Ok(v) = fs::read_to_string(f) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return v;
            }
        }
    }
    String::new()
}

fn oo_has_cap_sys_admin() -> Option<bool> {
    let txt = fs::read_to_string("/proc/self/status").ok()?;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            let v = u64::from_str_radix(rest.trim(), 16).ok()?;
            return Some((v >> 21) & 1 == 1);
        }
    }
    None
}

struct EnvCheck {
    virt: String,
    is_lxc: bool,
    container_name: String,
    host_name: String,
    nesting_profile: bool,
    cap_sys_admin: Option<bool>,
    nesting_ok: bool,
}

impl EnvCheck {
    fn to_json(&self) -> Value {
        json!({
            "virt": self.virt,
            "isLxc": self.is_lxc,
            "containerName": self.container_name,
            "hostName": self.host_name,
            "nestingProfile": self.nesting_profile,
            "capSysAdmin": self.cap_sys_admin,
            "nestingOk": self.nesting_ok,
        })
    }
}

async fn oo_env_check() -> EnvCheck {
    let mut virt = "none".to_string();
    if let Ok(r) = sh("systemd-detect-virt", &["-c"], 5000).await {
        virt = r.stdout.trim().to_string();
    }
    let mut is_lxc = virt == "lxc" || virt == "lxd";
    if !is_lxc {
        if let Ok(env) = fs::read("/proc/1/environ") {
            let s = String::from_utf8_lossy(&env);
            if s.contains("container=lxc") || s.contains("container=lxd") {
                is_lxc = true;
                virt = "lxc".to_string();
            }
        }
    }
    if !is_lxc && Path::new("/dev/lxd/sock").exists() {
        is_lxc = true;
        virt = "lxc".to_string();
    }
    let mut container_name = String::new();
    let mut host_name = String::new();
    if is_lxc {
        if let Some(d) = oo_dev_lxd_info().await {
            if let Some(loc) = d.get("location").and_then(|v| v.as_str()) {
                host_name = loc.to_string();
            }
        }
        if let Ok(h) = fs::read_to_string("/etc/hostname") {
            container_name = h.trim().to_string();
        }
    }
    let attr = oo_read_attr_current();
    let nesting_profile = attr.contains(":lxd-nesting:");
    let cap_sys_admin = oo_has_cap_sys_admin();
    let nesting_ok = if is_lxc {
        nesting_profile || cap_sys_admin == Some(true)
    } else {
        true
    };
    EnvCheck {
        virt,
        is_lxc,
        container_name,
        host_name,
        nesting_profile,
        cap_sys_admin,
        nesting_ok,
    }
}

/// Nesting の自動変更はホスト側 lxc CLI が利用できる場合のみ試みる。
/// 戻り値: (result, error)
async fn oo_try_enable_nesting(name: &str) -> (String, Option<String>) {
    let names: Vec<String> = match sh("lxc", &["list", "--format", "csv", "-c", "n"], 15000).await {
        Ok(r) => r
            .stdout
            .split('\n')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => return ("no-cli".to_string(), None),
    };
    if name.is_empty() || !names.iter().any(|n| n == name) {
        return ("not-found".to_string(), None);
    }
    match sh("lxc", &["config", "set", name, "security.nesting", "true"], 20000).await {
        Ok(_) => ("set".to_string(), None),
        Err(e) => ("fail".to_string(), Some(e.message)),
    }
}

/* ── フォント（共通部行 229〜249 相当） ── */

fn font_dir(cfg: &Config) -> PathBuf {
    cfg.root_dir.join("Fonts")
}

fn ff_dir_exists(cfg: &Config) -> bool {
    fs::metadata(font_dir(cfg)).map(|m| m.is_dir()).unwrap_or(false)
}

fn is_font_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".woff")
        || lower.ends_with(".woff2")
}

fn ff_count_fonts(cfg: &Config) -> usize {
    let mut n = 0usize;
    if let Ok(entries) = fs::read_dir(font_dir(cfg)) {
        for e in entries.flatten() {
            let ft = match e.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_file() && is_font_file(&e.file_name().to_string_lossy()) {
                n += 1;
            } else if ft.is_dir() {
                if let Ok(sub) = fs::read_dir(e.path()) {
                    for e2 in sub.flatten() {
                        if e2.file_type().map(|t| t.is_file()).unwrap_or(false)
                            && is_font_file(&e2.file_name().to_string_lossy())
                        {
                            n += 1;
                        }
                    }
                }
            }
        }
    }
    n
}

fn ff_mounted() -> bool {
    fs::read_to_string(OO_COMPOSE_FILE)
        .map(|t| t.contains("/usr/share/fonts/custom"))
        .unwrap_or(false)
}

fn strip_ansi(s: &str) -> String {
    // /\x1b\[[0-9;]*m/g 相当
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let mut it = chars.clone();
            it.next(); // '['
            let mut ok = true;
            let mut consumed = 1usize;
            loop {
                match it.next() {
                    Some(ch) if ch.is_ascii_digit() || ch == ';' => consumed += 1,
                    Some('m') => {
                        consumed += 1;
                        break;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                for _ in 0..consumed {
                    chars.next();
                }
                continue;
            }
        }
        out.push(c);
    }
    out
}

/* ── OnlyOffice ブリッジ待受 ── */

struct BridgeInfo {
    gateway: String,
    subnet: String,
}

async fn oo_bridge_info() -> Option<BridgeInfo> {
    let r = sh("docker", &["network", "inspect", OO_NET_NAME], 15000)
        .await
        .ok()?;
    let arr: Value = serde_json::from_str(&r.stdout).ok()?;
    let cfg = arr.get(0)?.get("IPAM")?.get("Config")?.get(0)?;
    let gateway = cfg.get("Gateway")?.as_str()?.to_string();
    let subnet = cfg.get("Subnet")?.as_str()?.to_string();
    Some(BridgeInfo { gateway, subnet })
}

/// ブリッジ経由では OnlyOffice が使う2経路だけを許可する。
/// コンテナから認証なしで全API（削除・ターミナル等）に届かないようにする。
async fn bridge_guard(req: Request, next: Next) -> Response {
    let allowed = (req.method() == Method::GET && req.uri().path() == "/api/view")
        || (req.method() == Method::POST && req.uri().path() == "/api/onlyoffice/callback");
    if !allowed {
        return Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::from("forbidden"))
            .unwrap();
    }
    next.run(req).await
}

fn ensure_bridge_spawn(cfg: Arc<Config>, ip: &str) {
    if ip.is_empty() {
        return;
    }
    let router = {
        let mut st = lock_state();
        if st.bridge_ips.contains(ip) {
            return;
        }
        match st.bridge_router.clone() {
            Some(r) => {
                st.bridge_ips.insert(ip.to_string());
                r
            }
            None => return, // 親が ensure_bridge_listen でルーターを渡すまでは待受できない
        }
    };
    let ip_owned = ip.to_string();
    let port = cfg.port;
    tokio::spawn(async move {
        let addr: std::net::SocketAddr = match format!("{}:{}", ip_owned, port).parse() {
            Ok(a) => a,
            Err(_) => {
                lock_state().bridge_ips.remove(&ip_owned);
                return;
            }
        };
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                println!(
                    "selfEx additionally listening on http://{}:{} (docker bridge)",
                    ip_owned, port
                );
                let app = router.layer(middleware::from_fn(bridge_guard));
                let _ = axum::serve(listener, app).await;
                lock_state().bridge_ips.remove(&ip_owned);
            }
            Err(_) => {
                // 原本は error を握りつぶして再試行しないが、Rust版は次回呼び出しで再試行できるよう外す
                lock_state().bridge_ips.remove(&ip_owned);
            }
        }
    });
}

/// 起動時のブリッジ待受復元（親が同一ルーターを渡して呼ぶ）。
/// ルーターを保持し、以後の config / install からの待受追加にも使う。
pub async fn ensure_bridge_listen(cfg: Arc<Config>, router: Router) {
    lock_state().bridge_router = Some(router);
    if let Some(info) = oo_bridge_info().await {
        ensure_bridge_spawn(cfg, &info.gateway);
    }
}

async fn oo_ensure_container_fw(cfg: &Config, tx: &SseTx) -> bool {
    // Docker ブリッジ上のコンテナから selfEx (PORT) への到達を許可する。
    // ufw が有効な環境では既定 deny によりコンテナ→ホストが遮断される。
    let info = match oo_bridge_info().await {
        Some(i) => i,
        None => {
            sse_log(tx, "警告: Docker ネットワーク情報を取得できませんでした");
            return false;
        }
    };
    let port = cfg.port.to_string();
    let mut ufw_active = false;
    if let Ok(r) = sh("ufw", &["status"], 10000).await {
        ufw_active = r.stdout.contains("Status: active");
    }
    if ufw_active {
        match sh("ufw", &["status"], 10000).await {
            Ok(r) => {
                let st = r.stdout;
                if st.contains(&info.subnet) && st.contains(&format!("{}/tcp", port)) {
                    sse_log(tx, "ファイアウォール (ufw) のコンテナ用許可は設定済みです");
                } else {
                    sse_log(
                        tx,
                        &format!(
                            "ファイアウォール (ufw) にコンテナ用アクセス許可を追加します: {} → port {}",
                            info.subnet, port
                        ),
                    );
                    if let Err(e) = sh(
                        "ufw",
                        &["allow", "from", &info.subnet, "to", "any", "port", &port, "proto", "tcp"],
                        30000,
                    )
                    .await
                    {
                        sse_log(tx, &format!("警告: ufw 設定に失敗しました: {}", e.message));
                    }
                }
            }
            Err(e) => sse_log(tx, &format!("警告: ufw 設定に失敗しました: {}", e.message)),
        }
    } else {
        let check = sh(
            "iptables",
            &["-C", "INPUT", "-s", &info.subnet, "-p", "tcp", "--dport", &port, "-j", "ACCEPT"],
            10000,
        )
        .await;
        if check.is_err() {
            sse_log(
                tx,
                &format!(
                    "ファイアウォール (iptables) にコンテナ用アクセス許可を追加します: {} → port {}",
                    info.subnet, port
                ),
            );
            if let Err(e) = sh(
                "iptables",
                &["-I", "INPUT", "-s", &info.subnet, "-p", "tcp", "--dport", &port, "-j", "ACCEPT"],
                30000,
            )
            .await
            {
                sse_log(tx, &format!("警告: iptables 設定に失敗しました: {}", e.message));
            }
        }
    }
    true
}

/* ── OnlyOffice API ── */

async fn oo_config(State(st): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let cfg = &st.cfg;
    let query = parse_query(&uri);
    let file_path = query.get("path").cloned().unwrap_or_default();
    let abs = match safe_resolve(cfg, &file_path) {
        Ok(p) => p,
        Err((status, msg)) => return send_err(status, msg),
    };
    let meta = match fs::metadata(&abs) {
        Ok(m) if !m.is_dir() => m,
        _ => return send_err(400, "編集できないファイルです"),
    };
    let ext = match abs.extension() {
        Some(e) => format!(".{}", e.to_string_lossy().to_lowercase()),
        None => {
            // Node path.extname('a.') === '.' 相当
            let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name.ends_with('.') && name.len() > 1 {
                ".".to_string()
            } else {
                String::new()
            }
        }
    };
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let key = md5_hex(format!("{}:{}", file_path, mtime_ms).as_bytes());
    let editor_url = oo_editor_url(cfg, &headers);
    // document.url / callbackUrl は DocumentServer コンテナが取得するため、
    // コンテナ到達可能なブリッジ経由 URL を使う（Tailnet 公開 URL はコンテナから届かない）。
    let mut base = String::new();
    if let Some(binfo) = oo_bridge_info().await {
        ensure_bridge_spawn(cfg.clone(), &binfo.gateway);
        base = format!("http://{}:{}", binfo.gateway, cfg.port);
    }
    if base.is_empty() {
        base = doc_base(cfg, &headers);
    }
    let mut config = json!({
        "document": {
            "fileType": ext.strip_prefix('.').unwrap_or(&ext),
            "key": key,
            "title": name,
            "url": format!("{}/api/view?path={}", base, encode_uri_component(&file_path)),
            "permissions": { "edit": true, "download": true, "print": true }
        },
        "editorConfig": {
            "mode": "edit",
            "lang": "ja-JP",
            "callbackUrl": format!("{}/api/onlyoffice/callback?path={}", base, encode_uri_component(&file_path))
        },
        "documentType": get_doc_type(&ext)
    });
    if !oo_active_secret(cfg).is_empty() {
        let token = sign_jwt(cfg, &config);
        config["token"] = Value::String(token);
    }
    json_resp(json!({ "success": true, "editorUrl": editor_url, "config": config }))
}

async fn oo_callback(State(st): State<AppState>, uri: Uri, body: Bytes) -> Response {
    let cfg = &st.cfg;
    let body = body_json(&body);
    if !oo_active_secret(cfg).is_empty() {
        let token = body.get("token").and_then(|v| v.as_str()).unwrap_or("");
        if verify_jwt(cfg, token).is_none() {
            return json_resp(json!({ "error": 1 }));
        }
    }
    let status = body.get("status").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("");
    if status == 2.0 && !url.is_empty() {
        let query = parse_query(&uri);
        let path = query.get("path").cloned().unwrap_or_default();
        let abs = match safe_resolve(cfg, &path) {
            Ok(p) => p,
            Err(_) => return json_resp(json!({ "error": 1 })),
        };
        match reqwest::get(url).await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(data) => {
                    if fs::write(&abs, &data).is_err() {
                        return json_resp(json!({ "error": 1 }));
                    }
                }
                Err(_) => return json_resp(json!({ "error": 1 })),
            },
            _ => return json_resp(json!({ "error": 1 })),
        }
    }
    json_resp(json!({ "error": 0 }))
}

async fn oo_status(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let cfg = &st.cfg;
    let installed = Path::new(OO_COMPOSE_FILE).exists();
    let running = if installed { oo_container_running().await } else { false };
    let healthy = if running { oo_healthy(cfg).await } else { false };
    let docker = sh("docker", &["version", "--format", "ok"], 10000).await.is_ok();
    let env = oo_env_check().await;
    json_resp(json!({
        "success": true,
        "installed": installed,
        "running": running,
        "healthy": healthy,
        "docker": docker,
        "port": cfg.oo_port,
        "editorUrl": oo_editor_url(cfg, &headers),
        "installing": flag_get(|i| &mut i.oo_installing),
        "env": env.to_json(),
    }))
}

async fn oo_install(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !flag_try_set(|i| &mut i.oo_installing) {
        return send_err(409, "セットアップがすでに進行中です");
    }
    let cfg = st.cfg.clone();
    let editor_url = oo_editor_url(&cfg, &headers);
    let (tx, rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(async move {
        match oo_install_inner(&cfg, &editor_url, &tx).await {
            Ok(need_restart) => {
                if need_restart {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    let _ = sh("systemctl", &["restart", OO_SERVICE_NAME], 30000).await;
                }
            }
            Err(e) => sse_send(&tx, "done", json!({ "ok": false, "error": e })),
        }
        flag_set(|i| &mut i.oo_installing, false);
    });
    sse_response(rx)
}

/// 成功時（Nesting ブロック含む）は done を送って needRestart を返す。
async fn oo_install_inner(cfg: &Arc<Config>, editor_url: &str, tx: &SseTx) -> Result<bool, String> {
    let mut need_restart = false;
    let mut reused = false;
    sse_log(tx, "OnlyOffice Document Server のセットアップを開始します");

    // ── 実行環境チェック（LXD コンテナ / Nesting） ──
    sse_log(tx, "実行環境を確認中...");
    let env_check = oo_env_check().await;
    if env_check.is_lxc && !env_check.nesting_ok {
        let cname = if env_check.container_name.is_empty() {
            "<コンテナ名>".to_string()
        } else {
            env_check.container_name.clone()
        };
        sse_log(
            tx,
            &format!(
                "LXD コンテナ「{}」内で Nesting が無効のため、このままでは Docker を起動できません",
                cname
            ),
        );
        let (fix_result, _fix_error) = oo_try_enable_nesting(&env_check.container_name).await;
        if fix_result == "set" {
            sse_log(tx, "security.nesting=true を設定しました。反映にはコンテナ再起動が必要です");
            sse_send(
                tx,
                "warning",
                json!({
                    "title": "security.nesting を有効にしました",
                    "lines": ["設定の反映にはコンテナの再起動が必要です。ホスト側で次のコマンドを実行してください:"],
                    "command": format!("lxc restart {}", cname),
                    "after": "再起動後、ページを再読み込みしてもう一度インストールを実行してください"
                }),
            );
        } else {
            let host_part = if env_check.host_name.is_empty() {
                String::new()
            } else {
                format!("（{}）", env_check.host_name)
            };
            sse_send(
                tx,
                "warning",
                json!({
                    "title": "LXD コンテナの Nesting を有効にしてください",
                    "lines": [
                        "この環境は LXD コンテナ内で、Nesting が無効のため Docker を起動できません。",
                        format!("ホスト{}側で次のコマンドを実行してください:", host_part)
                    ],
                    "command": format!("lxc config set {} security.nesting true\nlxc restart {}", cname, cname),
                    "after": "再起動後、ページを再読み込みしてもう一度インストールを実行してください"
                }),
            );
        }
        sse_send(
            tx,
            "done",
            json!({
                "ok": false,
                "error": if fix_result == "set" { "コンテナ再起動後に再度実行してください" } else { "Nesting を有効にしてから再度実行してください" },
                "blocked": "nesting"
            }),
        );
        return Ok(false);
    }
    if env_check.is_lxc {
        sse_log(
            tx,
            &format!(
                "LXD コンテナ内を検出 ({}) - Docker の動作に問題なし。続行します",
                if env_check.container_name.is_empty() {
                    "名称不明"
                } else {
                    &env_check.container_name
                }
            ),
        );
    } else {
        sse_log(
            tx,
            &format!(
                "実行環境: {}",
                if env_check.virt == "none" {
                    "ネイティブ (VM/物理)"
                } else {
                    &env_check.virt
                }
            ),
        );
    }

    // ── Docker の確認・インストール ──
    let docker_ok = sh("docker", &["version", "--format", "ok"], 10000).await.is_ok();
    if !docker_ok {
        sse_log(tx, "Docker が見つかりません。インストール中...（数分かかります）");
        if os_is_arch() {
            pkg_install(&["docker", "docker-compose"], 1800000)
                .await
                .map_err(|e| e.message)?;
        } else {
            sh("bash", &["-c", "curl -fsSL https://get.docker.com | sh"], 900000)
                .await
                .map_err(|e| e.message)?;
        }
        // Arch 系の docker.service は containerd への依存が Wants のため、
        // containerd が未有効化だと起動・再起動後に docker が失敗する。
        // 明示的に有効化・起動してから docker を起動する（Debian 系でも無害）。
        sse_log(tx, "containerd を有効化・起動中...");
        if let Err(e) = sh("systemctl", &["enable", "--now", "containerd"], 60000).await {
            sse_log(tx, &format!("警告: containerd の起動に失敗しました: {}", e.message));
        }
        sse_log(tx, "Docker デーモンを有効化・起動中...");
        if let Err(e) = sh("systemctl", &["enable", "--now", "docker"], 60000).await {
            sse_log(tx, &format!("警告: docker の起動要求に失敗しました: {}", e.message));
        }
        if !oo_docker_daemon_ready(60000).await {
            // 一時的な失敗の救済として 1 回だけ再起動して再試行する
            sse_log(tx, "Docker デーモンの起動を確認できません。再起動して再試行します...");
            let _ = sh("systemctl", &["restart", "docker"], 60000).await;
            if !oo_docker_daemon_ready(60000).await {
                let diag = oo_docker_diag().await;
                sse_log(tx, &format!("Docker デーモンの起動に失敗しました:\n{}", diag));
                return Err(format!("Docker デーモンの起動に失敗しました\n{}", diag));
            }
        }
        sse_log(tx, "Docker のインストールが完了しました");
    }

    // ── シークレットの決定（既存環境は再利用） ──
    let mut secret = String::new();
    if Path::new(OO_COMPOSE_FILE).exists() {
        reused = true;
        sse_log(tx, "既存の OnlyOffice 環境 (/opt/onlyoffice) を検出しました。再利用します");
        secret = oo_read_compose_secret();
        if secret.is_empty() {
            sse_log(tx, "既存のシークレットキーを取得できなかったため、新規に生成します");
            secret = random_hex_32();
            reused = false;
        }
    } else {
        secret = random_hex_32();
    }

    // ── docker-compose.yml の生成 ──
    if !reused {
        sse_log(tx, "OnlyOffice のディレクトリを作成...");
        for sub in ["logs", "data", "lib"] {
            fs::create_dir_all(Path::new(OO_DIR).join(sub)).map_err(|e| e.to_string())?;
        }
        let compose_yml = [
            "# OnlyOffice Document Server for selfEx".to_string(),
            format!("# Generated: {}", iso_now()),
            String::new(),
            "services:".to_string(),
            "  onlyoffice:".to_string(),
            "    image: onlyoffice/documentserver:latest".to_string(),
            "    container_name: onlyoffice".to_string(),
            "    restart: unless-stopped".to_string(),
            "    ports:".to_string(),
            format!("      - \"127.0.0.1:{}:80\"", cfg.oo_port),
            "    environment:".to_string(),
            "      JWT_ENABLED: \"true\"".to_string(),
            format!("      JWT_SECRET: \"{}\"", secret),
            "    extra_hosts:".to_string(),
            "      - \"host.docker.internal:host-gateway\"".to_string(),
            "    volumes:".to_string(),
            "      - /opt/onlyoffice/logs:/var/log/onlyoffice".to_string(),
            "      - /opt/onlyoffice/data:/var/www/onlyoffice/Data".to_string(),
            "      - /opt/onlyoffice/lib:/var/lib/onlyoffice".to_string(),
            String::new(),
        ]
        .join("\n");
        fs::write(OO_COMPOSE_FILE, compose_yml).map_err(|e| e.to_string())?;
        sse_log(tx, "docker-compose.yml を生成しました");
    }

    // ── selfEx 側のシークレットを同期（Rust版は selfex-rust.json へ保存） ──
    if oo_current_server_secret(cfg) != secret {
        sse_log(tx, "selfEx 側のシークレットキーを更新します");
        write_rust_secret(cfg, &secret)?;
        need_restart = true;
    }

    // ── コンテナ起動 ──
    let (compose_cmd, compose_base) = oo_compose_command().await?;
    let pull_args: Vec<String> = compose_base
        .iter()
        .cloned()
        .chain(std::iter::once("pull".to_string()))
        .collect();
    let pull_refs: Vec<&str> = pull_args.iter().map(|s| s.as_str()).collect();
    if !reused {
        sse_log(tx, "OnlyOffice イメージをダウンロード中...（初回は数分かかります）");
        sh_cwd(&compose_cmd, &pull_refs, 1800000, Path::new(OO_DIR))
            .await
            .map_err(|e| e.message)?;
    } else {
        let _ = sh_cwd(&compose_cmd, &pull_refs, 1800000, Path::new(OO_DIR)).await;
    }
    sse_log(tx, "OnlyOffice コンテナを起動中...");
    let up_args: Vec<String> = compose_base
        .iter()
        .cloned()
        .chain(["up".to_string(), "-d".to_string()])
        .collect();
    let up_refs: Vec<&str> = up_args.iter().map(|s| s.as_str()).collect();
    sh_cwd(&compose_cmd, &up_refs, 600000, Path::new(OO_DIR))
        .await
        .map_err(|e| e.message)?;
    sse_send(tx, "progress", json!({ "message": "コンテナを起動しました" }));

    // コンテナから selfEx に到達できるよう設定（ブリッジ待受＋ファイアウォール）。
    // Docker ネットワークは up 後に確定するため、ここで行う。
    sse_log(tx, "コンテナから selfEx に到達できるよう設定中...");
    if let Some(binfo) = oo_bridge_info().await {
        ensure_bridge_spawn(cfg.clone(), &binfo.gateway);
        sse_log(
            tx,
            &format!("Docker ブリッジ ({}) での待受を開始しました", binfo.gateway),
        );
    }
    oo_ensure_container_fw(cfg, tx).await;

    // ── Tailscale Serve 設定 ──
    if sh("tailscale", &["version"], 10000).await.is_ok() {
        if let Ok(r) = sh("tailscale", &["serve", "status"], 15000).await {
            if contains_port(&r.stdout, cfg.oo_port) {
                sse_log(
                    tx,
                    &format!("ポート {} はすでに Tailscale Serve に登録されています", cfg.oo_port),
                );
            } else {
                sse_log(tx, &format!("Tailscale Serve にポート {} を追加...", cfg.oo_port));
                let https_arg = format!("--https={}", cfg.oo_port);
                let target = format!("http://127.0.0.1:{}", cfg.oo_port);
                if sh("tailscale", &["serve", "--bg", &https_arg, &target], 30000)
                    .await
                    .is_ok()
                {
                    sse_log(tx, "Tailscale Serve の設定を追加しました");
                }
            }
        }
    }

    // ── 起動待ち（healthcheck） ──
    sse_log(tx, "Document Server の起動を待機中...（初回は2〜3分かかります）");
    let deadline = crate::common::now_ms() + 420000;
    let mut waited: i64 = 0;
    while crate::common::now_ms() < deadline {
        if oo_healthy(cfg).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5000)).await;
        waited += 5;
        if waited % 20 == 0 {
            sse_send(
                tx,
                "progress",
                json!({ "message": format!("起動を待機中... ({}秒経過)", waited) }),
            );
        }
    }

    let healthy = oo_healthy(cfg).await;
    if healthy {
        sse_log(tx, "OnlyOffice Document Server が起動しました！");
    } else {
        sse_log(tx, "警告: タイムアウトまでに起動が確認できませんでした。後ほど「再チェック」をお試しください");
    }

    sse_send(
        tx,
        "done",
        json!({
            "ok": true,
            "healthy": healthy,
            "reused": reused,
            "needRestart": need_restart,
            "editorUrl": editor_url
        }),
    );
    Ok(need_restart)
}

/// /:PORT(\b|$)/ 相当
fn contains_port(s: &str, port: u16) -> bool {
    let needle = format!(":{}", port);
    let mut start = 0usize;
    while let Some(pos) = s[start..].find(&needle) {
        let after = start + pos + needle.len();
        match s[after..].chars().next() {
            None => return true,
            Some(c) if !(c.is_ascii_alphanumeric() || c == '_') => return true,
            _ => start = after,
        }
    }
    false
}

/* ── フォント API ── */

async fn fonts_status(State(st): State<AppState>) -> Response {
    let cfg = &st.cfg;
    let dir_exists = ff_dir_exists(cfg);
    let font_count = if dir_exists { ff_count_fonts(cfg) } else { 0 };
    let mut container_running = false;
    if Path::new(OO_COMPOSE_FILE).exists() {
        container_running = oo_container_running().await;
    }
    let fdir = font_dir(cfg);
    json_resp(json!({
        "success": true,
        "dirExists": dir_exists,
        "fontCount": font_count,
        "mounted": ff_mounted(),
        "onlyOfficeRunning": container_running,
        "busy": flag_get(|i| &mut i.ff_installing),
        "relPath": to_rel(cfg, &fdir),
        "absPath": fdir.to_string_lossy(),
    }))
}

async fn fonts_createdir(State(st): State<AppState>) -> Response {
    let cfg = &st.cfg;
    let fdir = font_dir(cfg);
    match fs::create_dir_all(&fdir) {
        Ok(_) => json_resp(json!({ "success": true, "relPath": to_rel(cfg, &fdir) })),
        Err(e) => send_err(500, e.to_string()),
    }
}

async fn fonts_add(State(st): State<AppState>) -> Response {
    let cfg = st.cfg.clone();
    if flag_get(|i| &mut i.ff_installing) {
        return send_err(409, "フォント処理がすでに進行中です");
    }
    let ff_script = cfg.base_dir.join("add-fonts.sh");
    if !ff_script.exists() {
        return send_err(500, "add-fonts.sh が見つかりません");
    }
    if !ff_dir_exists(&cfg) {
        return send_err(400, "Fonts フォルダがありません。先に作成してください");
    }
    let n = ff_count_fonts(&cfg);
    if n == 0 {
        return send_err(400, "フォントファイル（ttf/otf/woff/woff2）が Fonts フォルダにありません");
    }
    if !Path::new(OO_COMPOSE_FILE).exists() {
        return send_err(400, "OnlyOffice が未セットアップです。先に OnlyOffice をインストールしてください");
    }
    if !flag_try_set(|i| &mut i.ff_installing) {
        return send_err(409, "フォント処理がすでに進行中です");
    }
    let (tx, rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(async move {
        sse_log(&tx, &format!("add-fonts.sh を実行します（フォント {} 件を検出）", n));
        let script_str = ff_script.to_string_lossy().into_owned();
        let tx2 = tx.clone();
        let mut on_line = |line: &str| {
            let clean = strip_ansi(line);
            if !clean.trim().is_empty() {
                sse_log(&tx2, &clean);
            }
        };
        let cwd = ff_script.parent().map(|p| p.to_path_buf());
        match stream_child("bash", &[&script_str], cwd.as_deref(), &mut on_line).await {
            Ok(code) => sse_send(
                &tx,
                "done",
                json!({ "ok": code == Some(0), "code": code, "fontCount": n }),
            ),
            Err(e) => sse_send(&tx, "done", json!({ "ok": false, "error": e })),
        }
        flag_set(|i| &mut i.ff_installing, false);
    });
    sse_response(rx)
}

/* ── バージョン / アップデート / 再起動 ── */

async fn version_handler(State(st): State<AppState>) -> Response {
    let cfg = &st.cfg;
    let mut commit = String::new();
    if let Ok((stdout, _)) = sh_cwd("git", &["rev-parse", "--short", "HEAD"], 30000, &cfg.base_dir).await {
        commit = stdout.trim().to_string();
    }
    let version = fs::read_to_string(cfg.base_dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|j| j.get("version").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_default();
    json_resp(json!({ "success": true, "version": version, "commit": commit }))
}

/// サーバー側変更の反映。原本は server.js.template から server.js を再生成していたが、
/// Rust版では sync スクリプト（あれば）→ cargo build --release の順で更新する。
/// どちらも無ければ再生成不要として省略する。
async fn run_server_sync(cfg: &Config, tx: &SseTx) -> Result<(), String> {
    let candidates = [
        cfg.base_dir.join("sync.sh"),
        cfg.base_dir.join("scripts").join("sync.sh"),
        cfg.server_dir.join("sync.sh"),
    ];
    for script in &candidates {
        if script.is_file() {
            sse_log(tx, "サーバー側の変更があります。sync スクリプトを実行します...");
            let script_str = script.to_string_lossy().into_owned();
            let tx2 = tx.clone();
            let mut on_line = |line: &str| {
                if !line.trim().is_empty() {
                    sse_log(&tx2, line);
                }
            };
            let code = stream_child("bash", &[&script_str], Some(&cfg.base_dir), &mut on_line).await?;
            if code != Some(0) {
                return Err(format!(
                    "sync スクリプト失敗 (code {})",
                    code.map(|c| c.to_string()).unwrap_or_else(|| "null".to_string())
                ));
            }
            return Ok(());
        }
    }
    for dir in [&cfg.server_dir, &cfg.base_dir] {
        if dir.join("Cargo.toml").is_file() {
            sse_log(tx, "サーバー側の変更があります。Rust版を再ビルドします...");
            let tx2 = tx.clone();
            let mut on_line = |line: &str| {
                if !line.trim().is_empty() {
                    sse_log(&tx2, line);
                }
            };
            let code = stream_child("cargo", &["build", "--release"], Some(dir), &mut on_line).await?;
            if code != Some(0) {
                return Err(format!(
                    "cargo build 失敗 (code {})",
                    code.map(|c| c.to_string()).unwrap_or_else(|| "null".to_string())
                ));
            }
            return Ok(());
        }
    }
    sse_log(tx, "サーバー側の変更がありますが、Rust版では server.js 再生成は不要なため省略します");
    Ok(())
}

async fn update_handler(State(st): State<AppState>) -> Response {
    if !flag_try_set(|i| &mut i.up_updating) {
        return send_err(409, "アップデートがすでに進行中です");
    }
    let cfg = st.cfg.clone();
    let (tx, rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(async move {
        update_inner(&cfg, &tx).await;
        flag_set(|i| &mut i.up_updating, false);
    });
    sse_response(rx)
}

async fn update_inner(cfg: &Arc<Config>, tx: &SseTx) {
    let repo_dir = cfg.base_dir.clone();
    let mut old_head = String::new();
    if let Ok((stdout, _)) = sh_cwd("git", &["rev-parse", "HEAD"], 30000, &repo_dir).await {
        old_head = stdout.trim().to_string();
    }
    sse_log(tx, "GitHub から最新版を取得します (git pull --ff-only)");
    // インストーラや npm が書き換える生成物で git pull が失敗するため、
    // 設定差分のみを事前に破棄して回復させる。
    for f in ["public/js/app.js", "server/package-lock.json"] {
        let _ = sh_cwd("git", &["checkout", "--", f], 20000, &repo_dir).await;
    }
    let mut pull_lines: Vec<String> = Vec::new();
    let code = {
        let tx2 = tx.clone();
        let mut on_line = |line: &str| {
            if !line.trim().is_empty() {
                sse_log(&tx2, line);
                pull_lines.push(line.to_string());
                if pull_lines.len() > 50 {
                    pull_lines.remove(0);
                }
            }
        };
        match stream_child("git", &["pull", "--ff-only"], Some(&repo_dir), &mut on_line).await {
            Ok(c) => c,
            Err(e) => {
                sse_send(tx, "done", json!({ "ok": false, "error": e }));
                return;
            }
        }
    };
    if code != Some(0) {
        // 失敗原因を UI に返す。代表例: ローカル変更の競合、ネットワーク異常、upstream 未設定
        let mut dirty = String::new();
        if let Ok((stdout, _)) = sh_cwd("git", &["status", "--porcelain"], 20000, &repo_dir).await {
            dirty = stdout.trim().to_string();
        }
        let tail_lines: Vec<&str> = pull_lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|s| s.as_str())
            .collect();
        let tail = tail_lines[tail_lines.len().saturating_sub(8)..]
            .join("\n")
            .chars()
            .take(1000)
            .collect::<String>();
        sse_send(
            tx,
            "done",
            json!({
                "ok": false,
                "code": code,
                "error": format!(
                    "git pull 失敗 (code {})。ローカルの変更を確認してください",
                    code.map(|c| c.to_string()).unwrap_or_else(|| "null".to_string())
                ),
                "dirty": dirty,
                "pullOutput": tail
            }),
        );
        return;
    }
    let mut changed: Vec<String> = Vec::new();
    if let Ok((stdout, _)) = sh_cwd(
        "git",
        &["diff", "--name-only", &format!("{}..HEAD", old_head)],
        30000,
        &repo_dir,
    )
    .await
    {
        changed = stdout
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
    }
    // 原本は server/ 配下の変更で再生成＋再起動。Rust版は .rs / Cargo.* の変更も対象にする。
    let server_changed = changed.iter().any(|f| {
        f.starts_with("server/")
            || f.ends_with(".rs")
            || f.ends_with("Cargo.toml")
            || f.ends_with("Cargo.lock")
    });
    if server_changed {
        if let Err(e) = run_server_sync(cfg, tx).await {
            sse_send(
                tx,
                "done",
                json!({ "ok": false, "error": e, "changedFiles": changed.len(), "needRestart": false }),
            );
            return;
        }
    }
    let need_restart = server_changed;
    if changed.is_empty() {
        sse_log(tx, "更新はありません");
    } else {
        sse_log(tx, &format!("更新ファイル: {} 件", changed.len()));
    }
    if need_restart {
        sse_log(tx, "サーバー側の変更があるため自動で再起動します...");
    }
    sse_send(
        tx,
        "done",
        json!({
            "ok": true,
            "changedFiles": changed.len(),
            "needRestart": need_restart,
            "autoRestart": need_restart
        }),
    );
    if need_restart {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        if let Err(e) = sh("systemctl", &["restart", OO_SERVICE_NAME], 30000).await {
            eprintln!("auto restart failed: {}", e.message);
        }
    }
}

async fn restart_handler() -> Response {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // 原本は再起動前に server.js を再生成していたが、Rust版では不要
        if let Err(e) = sh("systemctl", &["restart", OO_SERVICE_NAME], 30000).await {
            eprintln!("restart failed: {}", e.message);
        }
    });
    json_resp(json!({ "success": true, "restarting": true }))
}

/* ── フロントエンドの表示用設定 ── */

async fn config_handler(State(st): State<AppState>) -> Response {
    json_resp(json!({
        "success": true,
        "rootPrefix": st.cfg.root_dir.to_string_lossy(),
    }))
}

/* ── お気に入り（サーバ側保持・全クライアント共有） ── */

fn sanitize_fav_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

fn fav_load() -> Vec<Value> {
    let txt = match fs::read_to_string(FAV_FILE) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let j: Value = match serde_json::from_str(&txt) {
        Ok(j) => j,
        Err(_) => return Vec::new(),
    };
    let list: Vec<Value> = if let Some(a) = j.as_array() {
        a.clone()
    } else if let Some(a) = j.get("favorites").and_then(|v| v.as_array()) {
        a.clone()
    } else {
        Vec::new()
    };
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for f in &list {
        let p = sanitize_fav_path(&js_string(f.get("path")));
        if p.is_empty() || p == "." || seen.contains(&p) {
            continue;
        }
        if p.split('/').any(|s| s == "..") {
            continue;
        }
        seen.insert(p.clone());
        let mut name = js_string(f.get("name"));
        if name.is_empty() {
            name = p.split('/').last().unwrap_or(&p).to_string();
        }
        out.push(json!({ "path": p, "name": name }));
    }
    out
}

fn fav_save(list: &[Value]) -> Result<(), String> {
    if let Some(parent) = Path::new(FAV_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = format!("{}.tmp", FAV_FILE);
    fs::write(&tmp, serde_json::to_string_pretty(&Value::Array(list.to_vec())).unwrap())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, FAV_FILE).map_err(|e| e.to_string())
}

fn fav_lock() -> MutexGuard<'static, ()> {
    FAV_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

async fn favorites_get() -> Response {
    let _g = fav_lock();
    json_resp(json!({ "success": true, "favorites": fav_load() }))
}

async fn favorites_post(State(st): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let raw = sanitize_fav_path(&js_string(body.get("path")));
    if raw.is_empty() || raw == "." || raw.split('/').any(|s| s == "..") {
        return send_err(400, "パスが不正です");
    }
    let abs = match safe_resolve(&st.cfg, &raw) {
        Ok(p) => p,
        Err(_) => return send_err(400, "パスが不正です"),
    };
    match fs::metadata(&abs) {
        Ok(m) => {
            if !m.is_dir() {
                return send_err(400, "フォルダではありません");
            }
        }
        Err(_) => return send_err(400, "フォルダが見つかりません"),
    }
    let mut name = js_string(body.get("name"));
    if name.is_empty() {
        name = raw.split('/').last().unwrap_or(&raw).to_string();
    }
    let _g = fav_lock();
    let mut list = fav_load();
    if !list.iter().any(|f| f.get("path").and_then(|v| v.as_str()) == Some(raw.as_str())) {
        list.push(json!({ "path": raw, "name": name }));
        if let Err(e) = fav_save(&list) {
            return send_err(500, e);
        }
    }
    json_resp(json!({ "success": true, "favorites": list }))
}

async fn favorites_delete(body: Bytes) -> Response {
    let body = body_json(&body);
    let raw = sanitize_fav_path(&js_string(body.get("path")));
    let _g = fav_lock();
    let list: Vec<Value> = fav_load()
        .into_iter()
        .filter(|f| f.get("path").and_then(|v| v.as_str()) != Some(raw.as_str()))
        .collect();
    if let Err(e) = fav_save(&list) {
        return send_err(500, e);
    }
    json_resp(json!({ "success": true, "favorites": list }))
}

/// 全置換（初回マイグレーション・複数クライアントの同期用）
async fn favorites_put(State(st): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let input: Vec<Value> = body
        .get("favorites")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for f in &input {
        let p = sanitize_fav_path(&js_string(f.get("path")));
        if p.is_empty() || p == "." || seen.contains(&p) {
            continue;
        }
        if p.split('/').any(|s| s == "..") {
            continue;
        }
        match safe_resolve(&st.cfg, &p) {
            Ok(abs) => {
                if !fs::metadata(&abs).map(|m| m.is_dir()).unwrap_or(false) {
                    continue;
                }
            }
            Err(_) => continue,
        }
        seen.insert(p.clone());
        let mut name = js_string(f.get("name"));
        if name.is_empty() {
            name = p.split('/').last().unwrap_or(&p).to_string();
        }
        out.push(json!({ "path": p, "name": name }));
        if out.len() >= 500 {
            break;
        }
    }
    let _g = fav_lock();
    if let Err(e) = fav_save(&out) {
        return send_err(500, e);
    }
    json_resp(json!({ "success": true, "favorites": out }))
}

/* ── Web サーバ（公開フォルダ） ── */

async fn tailnet_hostname() -> String {
    if let Ok(r) = sh("tailscale", &["whoami", "--json"], 10000).await {
        if let Ok(j) = serde_json::from_str::<Value>(&r.stdout) {
            if let Some(name) = j
                .get("Node")
                .and_then(|n| n.get("Name"))
                .and_then(|v| v.as_str())
            {
                return name.trim_end_matches('.').to_string();
            }
        }
    }
    if let Ok(r) = sh("tailscale", &["status", "--self", "--json"], 10000).await {
        if let Ok(j) = serde_json::from_str::<Value>(&r.stdout) {
            if let Some(name) = j
                .get("Self")
                .and_then(|n| n.get("DNSName"))
                .and_then(|v| v.as_str())
            {
                return name.trim_end_matches('.').to_string();
            }
        }
    }
    String::new()
}

/// 語彙的なパス正規化（path.normalize / path.resolve 相当。シンボリックリンクは辿らない）
fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !p.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(s) => out.push(s),
            Component::Prefix(_) => {}
        }
    }
    if out.as_os_str().is_empty() {
        out.push(if p.is_absolute() { "/" } else { "." });
    }
    out
}

/// 公開フォルダのパス正規化（ホスト直インストール対応: 絶対パス入力可）。
/// 入力は絶対パス (/mnt/share) でも ROOT_DIR からの相対パスでも受け付け、
/// ROOT_DIR 内の相対形 (rel, abs) にそろえて返す。
fn norm_share_path(cfg: &Config, input: &str) -> Result<(String, PathBuf), String> {
    let mut raw = input.trim().replace('\\', "/");
    if raw.is_empty() {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    // /\/+/g -> '/'
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for c in raw.chars() {
        if c == '/' {
            if prev_slash {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        collapsed.push(c);
    }
    raw = collapsed;
    if raw.len() > 1 {
        raw = raw.trim_end_matches('/').to_string();
    }
    if raw.is_empty() || raw == "." {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    if raw.chars().any(|c| matches!(c, '[' | ']' | '\n' | '\r')) {
        return Err("パスに使用できない文字が含まれています".to_string());
    }
    let abs = if Path::new(&raw).is_absolute() {
        normalize_lexical(Path::new(&raw))
    } else {
        normalize_lexical(&cfg.root_dir.join(&raw))
    };
    let root = normalize_lexical(&cfg.root_dir);
    let rel = match abs.strip_prefix(&root) {
        Ok(r) => r
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => return Err("パスが不正です（公開範囲外です）".to_string()),
    };
    if rel.is_empty() || rel == "." {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    if rel.split('/').any(|s| s == "..") {
        return Err("パスに .. は使用できません".to_string());
    }
    if rel.chars().any(|c| matches!(c, '[' | ']' | '\n' | '\r')) {
        return Err("パスに使用できない文字が含まれています".to_string());
    }
    if !fs::metadata(&abs).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("公開するフォルダが見つかりません: {}", input.trim()));
    }
    Ok((rel, abs))
}

fn web_read_saved() -> (String, bool) {
    if let Ok(txt) = fs::read_to_string(WEB_STATE_FILE) {
        if let Ok(j) = serde_json::from_str::<Value>(&txt) {
            if j.is_object() {
                let folder = j
                    .get("folder")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let autostart = j.get("autostart") != Some(&Value::Bool(false));
                return (folder, autostart);
            }
        }
    }
    (String::new(), true)
}

fn web_write_saved(folder: &str, autostart: bool) -> Result<(), String> {
    if let Some(parent) = Path::new(WEB_STATE_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(
        WEB_STATE_FILE,
        serde_json::to_string_pretty(&json!({ "folder": folder, "autostart": autostart })).unwrap(),
    )
    .map_err(|e| e.to_string())
}

fn web_safe_abs(cfg: &Config, folder: &str, rel: &str) -> Option<PathBuf> {
    let base = normalize_lexical(&cfg.root_dir.join(folder));
    let abs = normalize_lexical(&base.join(rel));
    if abs == base || abs.starts_with(&base) {
        Some(abs)
    } else {
        None
    }
}

fn format_web_size(b: u64) -> String {
    if b < 1024 {
        return format!("{} B", b);
    }
    let k = 1024f64;
    let s = ["KB", "MB", "GB", "TB", "PB", "EB"];
    let i = (((b as f64).log(k)).floor() as i64 - 1).min(s.len() as i64 - 1);
    format!(
        "{:.1} {}",
        b as f64 / k.powi((i + 1) as i32),
        s[i.max(0) as usize]
    )
}

fn web_listing(cfg: &Config, folder: &str, rel: &str) -> Response {
    let abs = match web_safe_abs(cfg, folder, rel) {
        Some(p) => p,
        None => return text_html_resp(403, "Forbidden"),
    };
    let rd = match fs::read_dir(&abs) {
        Ok(r) => r,
        Err(_) => return text_html_resp(404, "Not found"),
    };
    let mut entries: Vec<(String, bool)> = Vec::new();
    for e in rd.flatten() {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push((e.file_name().to_string_lossy().into_owned(), is_dir));
    }
    entries.sort_by(|a, b| {
        if a.1 != b.1 {
            if a.1 {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        } else {
            a.0.cmp(&b.0)
        }
    });
    let rel_trim = rel.trim_end_matches('/');
    let rel_path = if !rel.is_empty() {
        format!("/{}/{}", folder, rel_trim)
    } else {
        format!("/{}", folder)
    };
    let parent_href = if !rel.is_empty() && !rel_trim.is_empty() {
        let parts: Vec<&str> = rel_trim.split('/').collect();
        let parent = parts[..parts.len() - 1].join("/");
        let href = encode_uri(&format!("/{}/{}", folder, parent));
        format!("{}/", href.strip_suffix('/').unwrap_or(&href))
    } else {
        "/".to_string()
    };
    let mut rows = String::new();
    rows.push_str(&format!(
        "<tr><td><a href=\"{}\">..</a></td><td></td><td></td></tr>",
        parent_href
    ));
    for (name, is_dir) in &entries {
        let mut size = String::new();
        if !is_dir {
            if let Ok(m) = fs::metadata(abs.join(name)) {
                size = format_web_size(m.len());
            }
        }
        rows.push_str(&format!(
            "<tr><td><a href=\"{}{}\">{} {}</a></td><td class=\"sz\">{}</td></tr>",
            encode_uri(name),
            if *is_dir { "/" } else { "" },
            if *is_dir { "📁" } else { "📄" },
            escape_html(name),
            if *is_dir { "-" } else { size.as_str() }
        ));
    }
    let html = format!(
        "<!DOCTYPE html><html lang=\"ja\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Index of {}</title><style>body{{font-family:system-ui,sans-serif;margin:40px auto;max-width:800px;padding:0 16px;color:#222}}a{{color:#0b5cad;text-decoration:none}}a:hover{{text-decoration:underline}}table{{width:100%;border-collapse:collapse}}td{{padding:6px 10px;border-bottom:1px solid #eee}}td.sz{{text-align:right;color:#666;white-space:nowrap}}h1{{font-size:18px;font-weight:600}}</style></head><body><h1>Index of {}</h1><table>{}</table></body></html>",
        escape_html(&rel_path),
        escape_html(&rel_path),
        rows
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, html.len().to_string())
        .body(Body::from(html))
        .unwrap()
}

/// express.static 相当の静的配信（Range / ETag / Last-Modified 対応）
async fn web_serve_file(path: &Path, method: &Method, headers: &HeaderMap) -> Response {
    let meta = match fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => return text_html_resp(404, "Not found"),
    };
    let len = meta.len();
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let mtime_ms = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let etag = format!("W/\"{:x}-{:x}\"", len, mtime_ms);
    let last_modified = chrono::DateTime::<chrono::Utc>::from(mtime)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let mime = mime_guess::from_path(path)
        .first()
        .map(|m| m.essence_str().to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let content_type = if mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/javascript"
        || mime == "image/svg+xml"
    {
        format!("{}; charset=utf-8", mime)
    } else {
        mime
    };

    // 条件付きリクエスト
    let mut not_modified = false;
    if let Some(inm) = header_str(headers, "if-none-match") {
        not_modified = inm
            .split(',')
            .any(|t| t.trim() == etag || t.trim() == "*");
    } else if let Some(ims) = header_str(headers, "if-modified-since") {
        if let Ok(t) = chrono::DateTime::parse_from_rfc2822(ims) {
            not_modified = t.timestamp() >= mtime_ms / 1000;
        }
    }
    if not_modified {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag.as_str())
            .header(header::CACHE_CONTROL, "public, max-age=0")
            .header(header::LAST_MODIFIED, last_modified.as_str())
            .body(Body::empty())
            .unwrap();
    }

    // Range（単一範囲のみ。複数範囲・不正形式は全体を返す）
    let mut start: u64 = 0;
    let mut end: u64 = len.saturating_sub(1);
    let mut ranged = false;
    if let Some(range) = header_str(headers, "range") {
        if let Some(spec) = range.strip_prefix("bytes=") {
            if !spec.contains(',') {
                if let Some((a, b)) = spec.split_once('-') {
                    let parsed: Option<(u64, u64)> = if a.is_empty() {
                        b.parse::<u64>().ok().and_then(|suffix| {
                            if suffix == 0 || len == 0 {
                                None
                            } else {
                                Some((len.saturating_sub(suffix), len - 1))
                            }
                        })
                    } else {
                        a.parse::<u64>().ok().map(|s| {
                            let e = if b.is_empty() {
                                len.saturating_sub(1)
                            } else {
                                b.parse::<u64>().unwrap_or(len.saturating_sub(1))
                            };
                            (s, e)
                        })
                    };
                    if let Some((s, e)) = parsed {
                        if len == 0 || s >= len || s > e {
                            return Response::builder()
                                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                                .header(header::CONTENT_RANGE, format!("bytes */{}", len))
                                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                                .body(Body::from("Range Not Satisfiable"))
                                .unwrap();
                        }
                        start = s;
                        end = e.min(len - 1);
                        ranged = true;
                    }
                }
            }
        }
    }
    let count = if len == 0 { 0 } else { end - start + 1 };

    let mut builder = Response::builder()
        .status(if ranged {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, content_type.as_str())
        .header(header::CONTENT_LENGTH, count.to_string())
        .header(header::ETAG, etag.as_str())
        .header(header::CACHE_CONTROL, "public, max-age=0")
        .header(header::LAST_MODIFIED, last_modified.as_str())
        .header(header::ACCEPT_RANGES, "bytes");
    if ranged {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, len),
        );
    }
    if *method == Method::HEAD || count == 0 {
        return builder.body(Body::empty()).unwrap();
    }
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return text_html_resp(404, "Not found"),
    };
    if start > 0 {
        let _ = file.seek(std::io::SeekFrom::Start(start)).await;
    }
    let stream = stream::unfold((file, count), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut buf = vec![0u8; std::cmp::min(65536, remaining as usize)];
        match file.read(&mut buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((
                    Ok::<Bytes, Infallible>(Bytes::from(buf)),
                    (file, remaining - n as u64),
                ))
            }
        }
    });
    builder.body(Body::from_stream(stream)).unwrap()
}

async fn web_status_endpoint(State(cfg): State<Arc<Config>>) -> Response {
    // /_status は認証なしのヘルスチェック用
    let st = lock_state();
    json_resp(json!({
        "running": !st.web_folder.is_empty() && st.web_listening,
        "folder": st.web_folder,
        "port": cfg.web_port,
    }))
}

async fn web_fallback(
    State(cfg): State<Arc<Config>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let folder = lock_state().web_folder.clone();
    if folder.is_empty() {
        return text_html_resp(503, "Web server is not running");
    }
    // Express の req.path はデコード済みのため、ここで1回だけデコードする
    let p_decoded = match percent_encoding::percent_decode_str(uri.path()).decode_utf8() {
        Ok(p) => p.into_owned(),
        Err(_) => return text_html_resp(400, "Bad Request"),
    };
    let mut p = p_decoded.as_str();
    let root_slash = format!("/{}/", folder);
    if p == "/" || p == format!("/{}", folder).as_str() {
        p = &root_slash;
    }
    if !p.starts_with(&root_slash) {
        return text_html_resp(404, "Not found");
    }
    let rel = &p[folder.len() + 2..];
    let abs = match web_safe_abs(&cfg, &folder, rel) {
        Some(a) => a,
        None => return text_html_resp(403, "Forbidden"),
    };
    if fs::metadata(&abs).map(|m| m.is_dir()).unwrap_or(false) {
        let index = abs.join("index.html");
        if fs::metadata(&index).map(|m| m.is_file()).unwrap_or(false) {
            if method == Method::GET || method == Method::HEAD {
                return web_serve_file(&index, &method, &headers).await;
            }
            return text_html_resp(404, "Not found");
        }
        return web_listing(&cfg, &folder, rel);
    }
    if method == Method::GET || method == Method::HEAD {
        return web_serve_file(&abs, &method, &headers).await;
    }
    text_html_resp(404, "Not found")
}

fn web_router(cfg: Arc<Config>) -> Router {
    Router::new()
        .route("/_status", get(web_status_endpoint))
        .fallback(web_fallback)
        .with_state(cfg)
}

/// リスナー停止（web_starting フラグは触らない内部用）
async fn stop_web_listener() {
    let (shutdown, handle) = {
        let mut st = lock_state();
        st.web_listening = false;
        (st.web_shutdown.take(), st.web_handle.take())
    };
    if let Some(tx) = shutdown {
        let _ = tx.send(());
    }
    if let Some(h) = handle {
        let _ = h.await;
    }
}

async fn start_web_server(
    cfg: &Arc<Config>,
    folder_input: &str,
) -> Result<Option<(String, u16)>, String> {
    {
        let mut st = lock_state();
        if st.web_starting {
            return Err("すでに処理中です".to_string());
        }
        st.web_starting = true;
    }
    let result = start_web_server_inner(cfg, folder_input).await;
    flag_set(|i| &mut i.web_starting, false);
    result
}

async fn start_web_server_inner(
    cfg: &Arc<Config>,
    folder_input: &str,
) -> Result<Option<(String, u16)>, String> {
    let (folder, _abs) = norm_share_path(cfg, folder_input)?;
    let (listening, current) = {
        let st = lock_state();
        (st.web_listening, st.web_folder.clone())
    };
    if listening && current == folder {
        return Ok(None);
    }
    if listening && current != folder {
        // stopWebServer 相当（リスナー停止＋Tailscale Serve off）
        lock_state().web_folder = String::new();
        stop_web_listener().await;
        let https_arg = format!("--https={}", cfg.web_port);
        let _ = sh("tailscale", &["serve", &https_arg, "off"], 20000).await;
    }
    let result: Result<(String, u16), String> = async {
        lock_state().web_folder = folder.clone();
        if !lock_state().web_listening {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", cfg.web_port))
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AddrInUse {
                        format!(
                            "listen EADDRINUSE: address already in use 127.0.0.1:{}",
                            cfg.web_port
                        )
                    } else {
                        e.to_string()
                    }
                })?;
            let (tx, rx) = oneshot::channel::<()>();
            let app = web_router(cfg.clone());
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
            let mut st = lock_state();
            st.web_shutdown = Some(tx);
            st.web_handle = Some(handle);
            st.web_listening = true;
        }
        // Tailscale Serve で公開
        let serve_status = sh("tailscale", &["serve", "status"], 15000)
            .await
            .map(|r| r.stdout)
            .unwrap_or_default();
        let https_arg = format!("--https={}", cfg.web_port);
        if contains_port(&serve_status, cfg.web_port) {
            // 既に登録済みなら設定を付け替え
            let _ = sh("tailscale", &["serve", &https_arg, "off"], 20000).await;
        }
        let target = format!("http://127.0.0.1:{}", cfg.web_port);
        sh("tailscale", &["serve", "--bg", &https_arg, &target], 30000)
            .await
            .map_err(|e| e.message)?;
        let _ = web_write_saved(&folder, web_read_saved().1);
        Ok((folder.clone(), cfg.web_port))
    }
    .await;
    if result.is_err() {
        lock_state().web_folder = String::new();
    }
    result.map(Some)
}

async fn stop_web_server(cfg: &Config) -> Result<(), String> {
    {
        let mut st = lock_state();
        if st.web_starting {
            return Err("すでに処理中です".to_string());
        }
        st.web_starting = true;
        st.web_folder = String::new();
    }
    stop_web_listener().await;
    let https_arg = format!("--https={}", cfg.web_port);
    let _ = sh("tailscale", &["serve", &https_arg, "off"], 20000).await;
    flag_set(|i| &mut i.web_starting, false);
    Ok(())
}

/* ── Web サーバ API ── */

async fn webserver_folders(State(st): State<AppState>) -> Response {
    let mut dirs: Vec<String> = Vec::new();
    match fs::read_dir(&st.cfg.root_dir) {
        Ok(rd) => {
            for ent in rd.flatten() {
                if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(ent.file_name().to_string_lossy().into_owned());
                }
            }
        }
        Err(e) => return send_err(500, e.to_string()),
    }
    dirs.sort();
    json_resp(json!({ "success": true, "folders": dirs }))
}

async fn webserver_status(State(st): State<AppState>) -> Response {
    let cfg = &st.cfg;
    let host = tailnet_hostname().await;
    let tailnet_base = if host.is_empty() {
        String::new()
    } else {
        format!("https://{}:{}", host, cfg.web_port)
    };
    let (saved_folder, autostart) = web_read_saved();
    let (running, folder, starting) = {
        let s = lock_state();
        (
            !s.web_folder.is_empty() && s.web_listening,
            s.web_folder.clone(),
            s.web_starting,
        )
    };
    json_resp(json!({
        "success": true,
        "running": running,
        "folder": folder,
        "port": cfg.web_port,
        "tailnetBase": tailnet_base,
        "starting": starting,
        "savedFolder": saved_folder,
        "autostart": autostart,
    }))
}

async fn webserver_start(State(st): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let input = js_string(body.get("folder")).trim().to_string();
    if input.is_empty() {
        return send_err(400, "公開するフォルダのパスを入力してください");
    }
    let folder = match norm_share_path(&st.cfg, &input) {
        Ok((rel, _)) => rel,
        Err(e) => return send_err(400, e),
    };
    match start_web_server(&st.cfg, &folder).await {
        Ok(r) => json_resp(json!({
            "success": true,
            "folder": folder,
            "port": st.cfg.web_port,
            "started": r.is_some(),
        })),
        Err(e) => send_err(500, e),
    }
}

async fn webserver_stop(State(st): State<AppState>) -> Response {
    match stop_web_server(&st.cfg).await {
        Ok(_) => json_resp(json!({ "success": true })),
        Err(e) => send_err(500, e),
    }
}

async fn webserver_autostart(body: Bytes) -> Response {
    let body = body_json(&body);
    let on = body.get("enabled") != Some(&Value::Bool(false));
    let (saved_folder, _) = web_read_saved();
    let current = lock_state().web_folder.clone();
    let folder = if current.is_empty() { saved_folder } else { current };
    match web_write_saved(&folder, on) {
        Ok(_) => json_resp(json!({ "success": true, "autostart": on })),
        Err(e) => send_err(500, e),
    }
}

/* ── 起動時の自動復元（Web サーバ） ── */

pub async fn boot_restore(cfg: Arc<Config>) {
    let (folder, autostart) = web_read_saved();
    if !autostart || folder.is_empty() {
        return;
    }
    for i in 0..6 {
        match start_web_server(&cfg, &folder).await {
            Ok(_) => {
                println!("Web server auto-started for folder: {}", folder);
                return;
            }
            Err(e) => {
                eprintln!("Web server auto-start failed (try {}/6): {}", i + 1, e);
                tokio::time::sleep(Duration::from_millis(15000)).await;
            }
        }
    }
    eprintln!("Web server auto-start gave up for folder: {}", folder);
}

/* ── ルート ── */

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/onlyoffice/config", get(oo_config))
        .route("/api/onlyoffice/callback", post(oo_callback))
        .route("/api/onlyoffice/status", get(oo_status))
        .route("/api/onlyoffice/install", get(oo_install))
        .route("/api/fonts/status", get(fonts_status))
        .route("/api/fonts/createdir", post(fonts_createdir))
        .route("/api/fonts/add", get(fonts_add))
        .route("/api/version", get(version_handler))
        .route("/api/update", get(update_handler))
        .route("/api/restart", post(restart_handler))
        .route("/api/config", get(config_handler))
        .route(
            "/api/favorites",
            get(favorites_get)
                .post(favorites_post)
                .delete(favorites_delete)
                .put(favorites_put),
        )
        .route("/api/webserver/folders", get(webserver_folders))
        .route("/api/webserver/status", get(webserver_status))
        .route("/api/webserver/start", post(webserver_start))
        .route("/api/webserver/stop", post(webserver_stop))
        .route("/api/webserver/autostart", post(webserver_autostart))
}
