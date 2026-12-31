// selfcode サーバーの Rust 実装。
// 挙動の正本は ../server.js（Node.js 版）。API・環境変数・保存先は互換を保つ。
// フロントエンド (../public) と monaco/xterm (node_modules) は埋め込まず、
// ディスク上のディレクトリからそのまま配信する（再ビルドなしで即反映できる）。

mod container;
mod files;
mod github;
mod installs;
mod terminal;

use axum::{
    body::Bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ================= 設定 =================

pub struct Config {
    pub port: u16,
    pub host: String,
    pub root: PathBuf,
    pub self_user: String,
    pub self_pass: String,
    pub oc_bin_raw: String,
    pub workspace: PathBuf,
    pub beacon_data_dir: PathBuf,
    pub beacon_bin_dir: PathBuf,
    pub beacon_bin_raw: String,
    pub beacon_harnesses: String,
    pub beacon_service: String,
    pub config_dir: PathBuf,
    pub legacy_config_dirs: Vec<PathBuf>,
    pub memo_file: PathBuf,
    pub term_md_dir: PathBuf,
    pub restart_cmd: String,
    pub update_timeout_ms: u64,
    pub distro: String,
    pub term_user: String,
    pub is_root: bool,
    pub boot_id: String,
    pub public_dir: PathBuf,
    pub node_modules_dir: PathBuf,
    pub exe_dir: PathBuf,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn primary_home() -> PathBuf {
    if let Ok(out) = std::process::Command::new("getent").args(["passwd", "1000"]).output() {
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some(home) = s.trim().split(':').nth(5) {
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
    }
    home_dir()
}

pub fn home_dir() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/root"))
}

fn detect_distro() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("ID=") {
                return v.trim().trim_matches('"').to_lowercase();
            }
        }
    }
    "unknown".to_string()
}

pub fn passwd_entries() -> Vec<Vec<String>> {
    std::fs::read_to_string("/etc/passwd")
        .map(|t| t.lines().map(|l| l.split(':').map(|s| s.to_string()).collect()).collect())
        .unwrap_or_default()
}

fn default_term_user() -> String {
    if let Ok(u) = std::env::var("SELFCODE_TERM_USER") {
        return u;
    }
    let cur = std::env::var("USER").unwrap_or_default();
    if !cur.is_empty() && cur != "root" {
        return cur;
    }
    for parts in passwd_entries() {
        if parts.len() < 7 {
            continue;
        }
        let (name, shell) = (&parts[0], &parts[6]);
        let uid: i64 = parts[2].parse().unwrap_or(-1);
        if name.is_empty() || name == "root" || name == "nobody" {
            continue;
        }
        if !(1000..65534).contains(&uid) {
            continue;
        }
        if shell.contains("nologin") || shell == "/bin/false" {
            continue;
        }
        return name.clone();
    }
    "root".to_string()
}

pub fn user_home_of(name: &str) -> String {
    for parts in passwd_entries() {
        if parts.len() >= 6 && parts[0] == name {
            return parts[5].clone();
        }
    }
    format!("/home/{}", name)
}

pub fn user_uid_of(name: &str) -> u32 {
    for parts in passwd_entries() {
        if parts.len() >= 3 && parts[0] == name {
            if let Ok(uid) = parts[2].parse() {
                return uid;
            }
        }
    }
    1000
}

pub fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn current_username() -> String {
    let uid = current_uid();
    for parts in passwd_entries() {
        if parts.len() >= 3 && parts[2].parse::<u32>().ok() == Some(uid) {
            return parts[0].clone();
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "root".to_string())
}

// public / node_modules の場所。環境変数で上書き可能。既定は server.js と同じ
// 相対配置（バイナリと同じディレクトリ、無ければその親、次に cwd）。
fn resolve_asset_dir(env_key: &str, name: &str, exe_dir: &Path) -> PathBuf {
    if let Ok(v) = std::env::var(env_key) {
        return PathBuf::from(v);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let candidates = [
        exe_dir.join(name),
        exe_dir.join("..").join(name),
        cwd.join(name),
        cwd.join("..").join(name),
    ];
    for c in &candidates {
        if c.is_dir() {
            return normalize_path(c);
        }
    }
    normalize_path(&candidates[0])
}

pub fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

impl Config {
    fn load() -> Config {
        // HOME 未設定時は補完し、無ければ作成する（server.js と同じ）
        if std::env::var("HOME").is_err() {
            std::env::set_var("HOME", home_dir());
        }
        if let Err(e) = std::fs::create_dir_all(home_dir()) {
            eprintln!("[selfcode] HOME を作成できませんでした: {} ({})", home_dir().display(), e);
        }
        let workspace = std::env::var("CACHY_WORKSPACE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| primary_home().join("workspace"));
        let data_dir = workspace.join("selfcode").join("data");
        let beacon_data_dir = std::env::var("BEACON_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("beacon"));
        if std::env::var("BEACON_DATA_DIR").is_err() {
            std::env::set_var("BEACON_DATA_DIR", &beacon_data_dir);
        }
        if let Err(e) = std::fs::create_dir_all(&beacon_data_dir) {
            eprintln!("[selfcode] BEACON_DATA_DIR を作成できませんでした: {} ({})", beacon_data_dir.display(), e);
        }
        let config_dir = std::env::var("SELFCODE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("config"));
        let legacy = std::env::var("SELFCODE_LEGACY_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| workspace.join("lxd-data").join("note").join("selfcode"));
        let mut legacy_dirs = vec![legacy];
        let opt_legacy = PathBuf::from("/opt/lxd-data/note/selfcode");
        if !legacy_dirs.contains(&opt_legacy) {
            legacy_dirs.push(opt_legacy);
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let root = normalize_path(&PathBuf::from(env_or("ROOT", "/")));
        let root = if root.is_absolute() {
            root
        } else {
            normalize_path(&std::env::current_dir().unwrap_or_default().join(root))
        };
        Config {
            port: env_or("PORT", "3339").parse().unwrap_or(3339),
            host: env_or("HOST", "127.0.0.1"),
            root,
            self_user: env_or("SELFCODE_USERNAME", "selfcode"),
            self_pass: env_or("SELFCODE_PASSWORD", ""),
            oc_bin_raw: env_or("OPENCODE_BIN", "opencode"),
            beacon_bin_dir: workspace.join("beacon").join("bin"),
            beacon_bin_raw: env_or("BEACON_BIN", "beacon"),
            beacon_harnesses: env_or("BEACON_HARNESSES", "opencode,claude,codex,cline"),
            beacon_service: env_or("BEACON_COLLECTOR_SERVICE", "beacon-collector"),
            memo_file: std::env::var("SELFCODE_MEMO")
                .map(PathBuf::from)
                .unwrap_or_else(|_| config_dir.join("selfcode-memo.md")),
            term_md_dir: std::env::var("SELFCODE_TERM_MD_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| config_dir.join("terminalmd")),
            restart_cmd: env_or("SELFCODE_RESTART_CMD", "systemctl restart selfcode"),
            update_timeout_ms: env_or("SELFCODE_UPDATE_TIMEOUT", "900000").parse().unwrap_or(900000),
            distro: detect_distro(),
            term_user: default_term_user(),
            is_root: current_uid() == 0,
            boot_id: format!(
                "{}-{}-{:08x}",
                to_base36(now_ms()),
                std::process::id(),
                rand_u32()
            ),
            public_dir: resolve_asset_dir("SELFCODE_PUBLIC_DIR", "public", &exe_dir),
            node_modules_dir: resolve_asset_dir("SELFCODE_NODE_MODULES_DIR", "node_modules", &exe_dir),
            exe_dir,
            workspace,
            beacon_data_dir,
            config_dir,
            legacy_config_dirs: legacy_dirs,
        }
    }

    pub fn hermes_config(&self) -> PathBuf {
        std::env::var("SELFCODE_HERMES_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.config_dir.join("selfcode-hermes.json"))
    }
    pub fn ssh_state_file(&self) -> PathBuf {
        std::env::var("SELFCODE_SSH_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.config_dir.join("selfcode-ssh.json"))
    }
    pub fn term_state_file(&self) -> PathBuf {
        std::env::var("SELFCODE_TERM_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.config_dir.join("selfcode-term.json"))
    }
    pub fn github_config(&self) -> PathBuf {
        std::env::var("SELFCODE_GITHUB_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.config_dir.join("selfcode-github.json"))
    }
    pub fn templates_config(&self) -> PathBuf {
        std::env::var("SELFCODE_TEMPLATES_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.config_dir.join("selfcode-templates.json"))
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn to_base36(mut n: i64) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut s = Vec::new();
    while n > 0 {
        s.push(digits[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

pub fn rand_u32() -> u32 {
    let mut buf = [0u8; 4];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    }
    u32::from_le_bytes(buf)
}

pub fn rand_id() -> String {
    format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", rand_u32(), rand_u32() & 0xffff, rand_u32() & 0xffff, rand_u32() & 0xffff, (rand_u32() as u64) << 16 | (rand_u32() as u64 & 0xffff))
}

// ================= 共通の状態 =================

#[derive(Clone)]
pub struct ContainerCtx {
    pub name: String,
    pub runtime: String,
    pub shell: String,
}

#[derive(Default)]
pub struct InstallState {
    pub running: bool,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub ok: Option<bool>,
    pub log: Vec<String>,
    pub target: Option<Value>,
}

impl InstallState {
    pub fn push_log(&mut self, chunk: &str, max: usize) {
        for line in chunk.split(|c| c == '\n' || c == '\r') {
            if line.trim().is_empty() {
                continue;
            }
            self.log.push(line.chars().take(500).collect());
        }
        if self.log.len() > max {
            let excess = self.log.len() - max;
            self.log.drain(..excess);
        }
    }
    pub fn summary(&self) -> Value {
        json!({
            "running": self.running,
            "ok": self.ok,
            "target": self.target,
            "startedAt": self.started_at,
            "finishedAt": self.finished_at,
            "log": self.log.iter().rev().take(40).rev().cloned().collect::<Vec<_>>().join("\n"),
        })
    }
}

pub struct AppState {
    pub cfg: Config,
    pub container: Mutex<Option<ContainerCtx>>,
    pub beacon_install: Mutex<InstallState>,
    pub hermes_install: Mutex<InstallState>,
    pub headless_install: Mutex<InstallState>,
    pub font_install: Mutex<InstallState>,
    pub hermes_cfg: Mutex<Option<Value>>,
    pub ssh_temp: Mutex<Value>,
    pub github: Mutex<Value>,
    pub templates: Mutex<(Option<String>, Option<String>)>,
    pub terminals: Mutex<HashMap<String, Arc<terminal::TermRecord>>>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    pub fn container(&self) -> Option<ContainerCtx> {
        self.container.lock().unwrap().clone()
    }
    pub fn container_json(&self) -> Value {
        match self.container() {
            Some(c) => json!({"name": c.name, "runtime": c.runtime}),
            None => Value::Null,
        }
    }
}

// ================= エラー =================

pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub extra: serde_json::Value,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> ApiError {
        ApiError {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message: message.into(),
            extra: serde_json::Value::Null,
        }
    }
    pub fn msg(message: impl Into<String>) -> ApiError {
        ApiError::new(500, message)
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        ApiError::msg(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.as_u16() >= 500 {
            eprintln!("[selfcode] error: {}", self.message);
        }
        let mut body = json!({"error": self.message});
        if let (Some(obj), Some(extra)) = (body.as_object_mut(), self.extra.as_object()) {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        (self.status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

// ================= ユーティリティ =================

pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn hidden_names() -> HashSet<&'static str> {
    ["node_modules", ".git", "dist", "build", ".next", "__pycache__", ".venv", ".cache"]
        .into_iter()
        .collect()
}

impl Config {
    pub fn resolve_rel(&self, p: &str) -> ApiResult<PathBuf> {
        let rel = p.trim_start_matches('/');
        let target = normalize_path(&self.root.join(rel));
        if self.root != Path::new("/") && target != self.root && !target.starts_with(&self.root) {
            return Err(ApiError::new(403, "forbidden path"));
        }
        Ok(target)
    }
    pub fn rel_of(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| abs.to_string_lossy().to_string())
    }
    pub fn assert_not_root(&self, abs: &Path) -> ApiResult<()> {
        if abs == self.root {
            return Err(ApiError::new(400, "workspace root itself cannot be modified"));
        }
        Ok(())
    }
}

pub struct CmdOut {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CmdOut {
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).to_string()
    }
    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).to_string()
    }
}

// コマンドを実行して終了コードを問わず出力を返す（runOut 相当）
pub async fn run_out(
    bin: &str,
    args: &[&str],
    timeout_ms: u64,
    env: Option<&HashMap<String, String>>,
    cwd: Option<&Path>,
    input: Option<Vec<u8>>,
) -> ApiResult<CmdOut> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(e) = env {
        cmd.envs(e.iter());
    }
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let mut child = cmd.spawn().map_err(|e| ApiError::msg(e.to_string()))?;
    if let Some(data) = input {
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(&data).await;
            let _ = stdin.shutdown().await;
        }
    }
    let fut = child.wait_with_output();
    match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), fut).await {
        Ok(Ok(o)) => Ok(CmdOut {
            code: o.status.code().unwrap_or(-1),
            stdout: o.stdout,
            stderr: o.stderr,
        }),
        Ok(Err(e)) => Err(ApiError::msg(e.to_string())),
        Err(_) => Err(ApiError::msg("command timed out")),
    }
}

// コマンドを実行し、非ゼロ終了なら stderr をエラーにする（runCmd 相当）
pub async fn run_cmd(bin: &str, args: &[&str], timeout_ms: u64) -> ApiResult<Vec<u8>> {
    let r = run_out(bin, args, timeout_ms, None, None, None).await?;
    if r.code != 0 {
        let msg = r.err().trim().to_string();
        return Err(ApiError::msg(if msg.is_empty() { format!("exit code {}", r.code) } else { msg }));
    }
    Ok(r.stdout)
}

pub fn process_env() -> HashMap<String, String> {
    std::env::vars().collect()
}

// JSON 状態ファイルの読み書き（readStateFile / writeStateFile 相当）
pub async fn read_state_file(file: &Path, fallback: Value) -> Value {
    match tokio::fs::read(file).await {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or(fallback),
        Err(_) => fallback,
    }
}

pub async fn write_state_file(file: &Path, data: &Value) -> ApiResult<()> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(file, serde_json::to_string_pretty(data).unwrap()).await?;
    Ok(())
}

pub fn body_json(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}))
}

pub fn query_map(uri: &axum::http::Uri) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            map.insert(url_decode(k), url_decode(v));
        }
    }
    map
}

pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

// ================= 認証 =================

async fn auth_middleware(State(st): State<Shared>, req: Request, next: Next) -> Response {
    if st.cfg.self_pass.is_empty() {
        return next.run(req).await;
    }
    let header_val = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Some(b64) = header_val.strip_prefix("Basic ") else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"selfcode\"")],
        )
            .into_response();
    };
    use base64::Engine;
    let Ok(dec) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let dec = String::from_utf8_lossy(&dec).to_string();
    let Some(idx) = dec.find(':') else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let (user, pass) = (&dec[..idx], &dec[idx + 1..]);
    use sha2::Digest;
    let hash = |s: &str| sha2::Sha256::digest(s.as_bytes());
    let eq = |a: &[u8], b: &[u8]| {
        a.len() == b.len() && a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    };
    if !eq(&hash(user), &hash(&st.cfg.self_user)) || !eq(&hash(pass), &hash(&st.cfg.self_pass)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

// ================= 静的配信（フロント外置き） =================

fn mime_of(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "map" => "application/json; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

async fn serve_static(st: &Shared, uri_path: &str) -> Response {
    let cfg = &st.cfg;
    let (base, rel): (PathBuf, String) = if let Some(r) = uri_path.strip_prefix("/monaco/vs/") {
        (cfg.node_modules_dir.join("monaco-editor/min/vs"), r.to_string())
    } else if let Some(r) = uri_path.strip_prefix("/monaco/") {
        (cfg.node_modules_dir.join("monaco-editor/min/vs"), r.to_string())
    } else if let Some(r) = uri_path.strip_prefix("/xterm-css/") {
        (cfg.node_modules_dir.join("@xterm/xterm/css"), r.to_string())
    } else if let Some(r) = uri_path.strip_prefix("/xterm-fit/") {
        (cfg.node_modules_dir.join("@xterm/addon-fit/lib"), r.to_string())
    } else if let Some(r) = uri_path.strip_prefix("/xterm/") {
        (cfg.node_modules_dir.join("@xterm/xterm/lib"), r.to_string())
    } else {
        (cfg.public_dir.clone(), uri_path.trim_start_matches('/').to_string())
    };
    let rel = if rel.is_empty() { "index.html".to_string() } else { rel };
    let target = normalize_path(&base.join(&rel));
    if !target.starts_with(&normalize_path(&base)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let target = if target.is_dir() { target.join("index.html") } else { target };
    match tokio::fs::read(&target).await {
        Ok(data) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime_of(&target))],
            data,
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("Cannot GET {}", uri_path)})),
        )
            .into_response(),
    }
}

// ================= ルーター =================

fn build_router(st: Shared) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/beacon/status", get(installs::beacon_status_route))
        .route("/api/beacon/restart", post(installs::beacon_restart))
        .route("/api/beacon/stop", post(installs::beacon_stop))
        .route("/api/beacon/install", post(installs::beacon_install_route))
        .route("/api/hermes/status", get(installs::hermes_status_route))
        .route("/api/hermes/install", post(installs::hermes_install_route))
        .route("/api/hermes/browser/start", post(installs::hermes_browser_start))
        .route("/api/hermes/browser/stop", post(installs::hermes_browser_stop))
        .route("/api/hermes/settings", put(installs::hermes_settings_put))
        .route("/api/hermes/settings", delete(installs::hermes_settings_delete))
        .route("/api/headless-browser/status", get(installs::headless_status_route))
        .route("/api/headless-browser/install", post(installs::headless_install_route))
        .route("/api/headless-browser/font", post(installs::font_install_route))
        .route("/api/headless-browser/log/clear", post(installs::log_clear))
        .route("/api/opencode/upgrade", post(files::opencode_upgrade))
        .route("/api/ssh-temp", get(files::ssh_temp_get))
        .route("/api/ssh-temp", post(files::ssh_temp_post))
        .route("/api/tree", get(files::tree))
        .route("/api/file", get(files::file_get))
        .route("/api/file", put(files::file_put))
        .route("/api/file", delete(files::file_delete))
        .route("/api/file/upload", post(files::file_upload))
        .route("/api/file/rename", post(files::file_rename))
        .route("/api/file/mkdir", post(files::file_mkdir))
        .route("/api/file/zip", get(files::file_zip))
        .route("/api/memo", get(files::memo_get))
        .route("/api/memo", put(files::memo_put))
        .route("/api/terminal/save-md", post(files::terminal_save_md))
        .route("/api/term/state", get(files::term_state_get))
        .route("/api/term/state", put(files::term_state_put))
        .route("/api/github/status", get(github::status))
        .route("/api/github/settings", put(github::settings_put))
        .route("/api/github/settings", delete(github::settings_delete))
        .route("/api/github/settings/active", post(github::settings_active))
        .route("/api/github/git-config", get(github::git_config_get))
        .route("/api/github/git-config", put(github::git_config_put))
        .route("/api/github/git-config/list", get(github::git_config_list))
        .route("/api/github/git-config/apply-all", post(github::git_config_apply_all))
        .route("/api/github/user", get(github::user))
        .route("/api/github/repos", get(github::repos_list))
        .route("/api/github/repos", post(github::repos_clone))
        .route("/api/github/repos/registered", get(github::repos_registered))
        .route("/api/github/repos/existing", post(github::repos_existing))
        .route("/api/github/repos/{id}/action", post(github::repo_action))
        .route("/api/github/repos/{id}/gitignore", post(github::repo_gitignore))
        .route("/api/github/repos/{id}/agents-md", post(github::repo_agents_md))
        .route("/api/github/repos/{id}/remote", post(github::repo_remote))
        .route("/api/github/repos/{id}/first-push", post(github::repo_first_push))
        .route("/api/github/repos/{id}", delete(github::repo_delete))
        .route("/api/github/templates", get(github::templates_get))
        .route("/api/github/templates", put(github::templates_put))
        .route("/api/github/templates/reset", post(github::templates_reset))
        .route("/api/container/list", get(container::list))
        .route("/api/container/select", post(container::select))
        .route("/api/container/exit", post(container::exit))
        .route("/api/restart", post(container::restart))
        .route("/api/update", post(container::update))
        .route("/terminal", get(terminal::ws_handler))
        .fallback(|State(st): State<Shared>, req: Request| async move {
            serve_static(&st, req.uri().path()).await
        })
        .layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(st.clone(), auth_middleware))
        .with_state(st)
}

async fn status(State(st): State<Shared>) -> Json<Value> {
    Json(json!({
        "name": "selfcode",
        "version": "4.7.1",
        "bootId": st.cfg.boot_id,
        "workspace": st.cfg.root.to_string_lossy(),
        "distro": st.cfg.distro,
        "container": st.container_json(),
        "termUser": st.cfg.term_user,
        "termIsRoot": st.cfg.is_root,
    }))
}

async fn migrate_legacy_config(st: &Shared) {
    const FILES: [&str; 6] = [
        "selfcode-memo.md",
        "selfcode-ssh.json",
        "selfcode-term.json",
        "selfcode-github.json",
        "selfcode-templates.json",
        "selfcode-hermes.json",
    ];
    for name in FILES {
        let to = st.cfg.config_dir.join(name);
        if to.exists() {
            continue;
        }
        for legacy in &st.cfg.legacy_config_dirs {
            let from = legacy.join(name);
            if let Ok(raw) = tokio::fs::read(&from).await {
                let _ = tokio::fs::create_dir_all(&st.cfg.config_dir).await;
                if tokio::fs::write(&to, raw).await.is_ok() {
                    println!("[selfcode] migrated config file: {} -> {}", from.display(), to.display());
                }
                break;
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let cfg = Config::load();
    let st: Shared = Arc::new(AppState {
        container: Mutex::new(None),
        beacon_install: Mutex::new(InstallState::default()),
        hermes_install: Mutex::new(InstallState::default()),
        headless_install: Mutex::new(InstallState::default()),
        font_install: Mutex::new(InstallState::default()),
        hermes_cfg: Mutex::new(None),
        ssh_temp: Mutex::new(json!({"on": false, "target": null})),
        github: Mutex::new(github::default_cfg()),
        templates: Mutex::new((None, None)),
        terminals: Mutex::new(HashMap::new()),
        cfg,
    });

    // 旧保存先からの移行 → GitHub 設定・テンプレート・SSH状態の読み込み
    migrate_legacy_config(&st).await;
    github::load_config(&st).await;
    github::load_templates(&st).await;
    if let Some(s) = read_state_file(&st.cfg.ssh_state_file(), Value::Null).await.as_object() {
        if s.get("on").and_then(|v| v.as_bool()) == Some(true) {
            *st.ssh_temp.lock().unwrap() = json!({"on": true, "target": s.get("target").cloned().unwrap_or(Value::Null)});
        }
    }

    let addr = format!("{}:{}", st.cfg.host, st.cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind failed");
    println!(
        "[selfcode] listening on http://{}:{}",
        if st.cfg.host == "0.0.0.0" { "localhost" } else { &st.cfg.host },
        st.cfg.port
    );
    println!("[selfcode] root: {}", st.cfg.root.display());
    if !st.cfg.self_pass.is_empty() {
        println!("[selfcode] basic auth enabled (user: {})", st.cfg.self_user);
    }
    let st2 = st.clone();
    axum::serve(listener, build_router(st))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            println!("\n[selfcode] shutting down");
            terminal::kill_all(&st2);
        })
        .await
        .expect("server failed");
}

// 未使用警告回避（HeaderMap は将来の拡張用）
#[allow(dead_code)]
fn _unused(_: HeaderMap) {}
