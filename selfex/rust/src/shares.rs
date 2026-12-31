// selfEx: Samba 共有 / バックアップ (rsync+SSH) / rclone 連携 API
// 原本 server.js.template 行2263〜3929 の移植。
// Samba のヘルパー群（行1861 tailnetHostname、1899 shareNameOf、
// 1880 normSharePath、2035〜2261 smb*）は対象範囲の直前にあるが、
// このモジュール単体で完結させるためここに含めた。

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use chrono::{Datelike, Local, Timelike, Utc};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{
    now_ms, os_is_arch, pkg_install, pkg_install_hint, safe_resolve, send_err, sh, to_rel,
    AppState, Config, ShError,
};

/* ── モジュール内状態 ── */

#[derive(Clone)]
struct AuthSession {
    type_: String,
    remote_name: String,
    token: Option<Value>,
    done: bool,
    auth_url: String,
    success: bool,
    write_error: Option<String>,
}

struct Inner {
    cfg: Option<Arc<Config>>,
    smb_installing: bool,
    smb_busy: bool,
    bk_running: bool,
    bk_last_run: Option<Value>,
    bk_watch: Option<tokio::task::JoinHandle<()>>,
    bk_last_fired_minute: Option<String>,
    bk_sshpass_installing: bool,
    rc_running: bool,
    rc_last_run: Option<Value>,
    rc_watch: Option<tokio::task::JoinHandle<()>>,
    rc_last_fired_minute: Option<String>,
    rc_version_cache: Option<String>,
    rc_auth_sessions: HashMap<String, AuthSession>,
    rc_auth_pids: Vec<u32>,
}

impl Inner {
    fn new() -> Self {
        Inner {
            cfg: None,
            smb_installing: false,
            smb_busy: false,
            bk_running: false,
            bk_last_run: None,
            bk_watch: None,
            bk_last_fired_minute: None,
            bk_sshpass_installing: false,
            rc_running: false,
            rc_last_run: None,
            rc_watch: None,
            rc_last_fired_minute: None,
            rc_version_cache: None,
            rc_auth_sessions: HashMap::new(),
            rc_auth_pids: Vec::new(),
        }
    }
}

fn state() -> &'static Mutex<Inner> {
    static S: OnceLock<Mutex<Inner>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Inner::new()))
}

fn lock() -> MutexGuard<'static, Inner> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

fn set_cfg(cfg: Arc<Config>) {
    lock().cfg = Some(cfg);
}

static RAND_CTR: AtomicU64 = AtomicU64::new(0);

/// Math.random() の代用（ジョブID・一時パスワード等の生成用。秘密用途ではない）。
fn rand_u64() -> u64 {
    let n = RAND_CTR.fetch_add(1, Ordering::Relaxed);
    let mut x = (now_ms() as u64)
        ^ ((std::process::id() as u64) << 32)
        ^ n.wrapping_mul(0x9E3779B97F4A7C15);
    // xorshift64*
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545F4914F6CDD1D)
}

/* ── 共通ヘルパー ── */

fn json_resp(v: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        v.to_string(),
    )
        .into_response()
}

fn body_obj(bytes: &Bytes) -> Map<String, Value> {
    if bytes.is_empty() {
        return Map::new();
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// JS の !!value
fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// JS の String(body.x || '')
fn js_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Bool(true)) => "true".to_string(),
        _ => String::new(),
    }
}

/// JS parseInt(value, 10)
fn js_parse_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().map(|f| f as i64),
        Some(Value::String(s)) => {
            let t = s.trim_start();
            let mut end = 0usize;
            for (i, c) in t.char_indices() {
                if i == 0 && (c == '+' || c == '-') {
                    end = i + c.len_utf8();
                } else if c.is_ascii_digit() {
                    end = i + c.len_utf8();
                } else {
                    break;
                }
            }
            if end == 0 {
                return None;
            }
            t[..end].parse::<i64>().ok()
        }
        _ => None,
    }
}

/// JS の s.slice(0, n)
fn slice_head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// JS の s.slice(-n)
fn slice_tail(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n {
        s.to_string()
    } else {
        s.chars().skip(count - n).collect()
    }
}

fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn chmod(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

fn is_dir_path(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn is_file_path(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// path.normalize 相当（字句的な正規化。シンボリックリンクは辿らない）
fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
            Component::Prefix(pr) => out.push(pr.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[derive(Clone, Default)]
struct ExecOut {
    stdout: String,
    stderr: String,
}

#[derive(Clone)]
struct ExecErr {
    stdout: String,
    stderr: String,
    message: String,
}

impl From<ShError> for ExecErr {
    fn from(e: ShError) -> Self {
        ExecErr {
            stdout: e.stdout,
            stderr: e.stderr,
            message: e.message,
        }
    }
}

impl From<std::io::Error> for ExecErr {
    fn from(e: std::io::Error) -> Self {
        ExecErr {
            stdout: String::new(),
            stderr: String::new(),
            message: e.to_string(),
        }
    }
}

/// 環境変数・標準入力つきの execFile 相当（bkExec / rcRcloneSync / smbpasswd 用）
async fn exec_env(
    cmd: &str,
    args: &[String],
    env_add: &[(String, String)],
    stdin_data: Option<String>,
    timeout_ms: u64,
) -> Result<ExecOut, ExecErr> {
    let mut command = tokio::process::Command::new(cmd);
    command
        .args(args)
        .stdin(if stdin_data.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env_add {
        command.env(k, v);
    }
    let mut child = command.spawn().map_err(ExecErr::from)?;
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = stdin.write_all(data.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
    }
    let fut = child.wait_with_output();
    match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            if out.status.success() {
                Ok(ExecOut { stdout, stderr })
            } else {
                // Node の err.message は "Command failed: cmd args\n<stderr>" 形式
                let message = format!("Command failed: {} {}\n{}", cmd, args.join(" "), stderr);
                Err(ExecErr {
                    stdout,
                    stderr,
                    message,
                })
            }
        }
        Ok(Err(e)) => Err(ExecErr::from(e)),
        Err(_) => Err(ExecErr {
            stdout: String::new(),
            stderr: String::new(),
            message: format!("Command failed: {} {} (timeout)", cmd, args.join(" ")),
        }),
    }
}

/// spawn して stdout/stderr を混ぜて末尾 cap 文字まで保持する（bkRunSpawn / rcSpawn 相当）
async fn run_spawn(
    cmd: &str,
    args: &[String],
    env_add: &[(String, String)],
    cap: usize,
    timeout_ms: u64,
) -> (i64, String) {
    let mut command = tokio::process::Command::new(cmd);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env_add {
        command.env(k, v);
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return (-1, format!("spawn failed: {}", e)),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    if let Some(mut out) = child.stdout.take() {
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match out.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx2.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    if let Some(mut err) = child.stderr.take() {
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match err.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx2.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    drop(tx);
    let mut log = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut code: i64 = -1;
    let mut spawn_err: Option<String> = None;
    loop {
        tokio::select! {
            chunk = rx.recv() => {
                match chunk {
                    Some(bytes) => {
                        log.push_str(&String::from_utf8_lossy(&bytes));
                        if log.chars().count() > cap {
                            log = slice_tail(&log, cap);
                        }
                    }
                    None => {
                        // 出力終了。プロセス終了を待つ
                        match tokio::time::timeout_at(deadline, child.wait()).await {
                            Ok(Ok(status)) => { code = status.code().map(|c| c as i64).unwrap_or(-1); }
                            Ok(Err(e)) => { spawn_err = Some(e.to_string()); }
                            Err(_) => { let _ = child.kill().await; }
                        }
                        break;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = child.kill().await;
                break;
            }
        }
    }
    // 残りの出力を回収
    while let Ok(bytes) = rx.try_recv() {
        log.push_str(&String::from_utf8_lossy(&bytes));
    }
    if log.chars().count() > cap {
        log = slice_tail(&log, cap);
    }
    if let Some(e) = spawn_err {
        log.push_str(&format!("\nspawn error: {}", e));
        code = -1;
    }
    (code, log)
}

fn has_cmd(cmd: &str) -> bool {
    // bkHas: PATH 上のファイル存在チェック
    let path_var = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    path_var
        .split(':')
        .any(|d| is_file_path(&Path::new(d).join(cmd)))
}

async fn tailnet_hostname() -> String {
    if let Ok(r) = sh("tailscale", &["whoami", "--json"], 10000).await {
        if let Ok(j) = serde_json::from_str::<Value>(&r.stdout) {
            if let Some(name) = j
                .get("Node")
                .and_then(|n| n.get("Name"))
                .and_then(|n| n.as_str())
            {
                if !name.is_empty() {
                    return name.strip_suffix('.').unwrap_or(name).to_string();
                }
            }
        }
    }
    if let Ok(r) = sh("tailscale", &["status", "--self", "--json"], 10000).await {
        if let Ok(j) = serde_json::from_str::<Value>(&r.stdout) {
            if let Some(name) = j
                .get("Self")
                .and_then(|n| n.get("DNSName"))
                .and_then(|n| n.as_str())
            {
                if !name.is_empty() {
                    return name.strip_suffix('.').unwrap_or(name).to_string();
                }
            }
        }
    }
    String::new()
}

/* ── 公開フォルダのパス正規化（normSharePath / shareNameOf） ── */

fn norm_share_path(cfg: &Config, input: &str) -> Result<(String, PathBuf), String> {
    let mut raw = input.trim().replace('\\', "/");
    if raw.is_empty() {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    // /+ を / に潰す
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for c in raw.chars() {
        if c == '/' {
            if !prev_slash {
                collapsed.push(c);
            }
            prev_slash = true;
        } else {
            collapsed.push(c);
            prev_slash = false;
        }
    }
    raw = collapsed;
    if raw.len() > 1 {
        raw = raw.trim_end_matches('/').to_string();
    }
    if raw.is_empty() || raw == "." {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    if raw.contains(['[', ']', '\n', '\r']) {
        return Err("パスに使用できない文字が含まれています".to_string());
    }
    let abs = if Path::new(&raw).is_absolute() {
        normalize_path(Path::new(&raw))
    } else {
        normalize_path(&cfg.root_dir.join(&raw))
    };
    let root = normalize_path(&cfg.root_dir);
    if abs != root && !abs.starts_with(&root) {
        return Err("パスが不正です（公開範囲外です）".to_string());
    }
    let rel = to_rel(cfg, &abs);
    if rel.is_empty() || rel == "." {
        return Err("公開するフォルダのパスを入力してください".to_string());
    }
    if rel.split('/').any(|p| p == "..") {
        return Err("パスに .. は使用できません".to_string());
    }
    if rel.contains(['[', ']', '\n', '\r']) {
        return Err("パスに使用できない文字が含まれています".to_string());
    }
    if !is_dir_path(&abs) {
        return Err(format!(
            "公開するフォルダが見つかりません: {}",
            input.trim()
        ));
    }
    Ok((rel, abs))
}

fn share_name_of(rel: &str) -> Result<String, String> {
    let base = rel.split('/').filter(|s| !s.is_empty()).last().unwrap_or("");
    if base.is_empty() || base.contains(['[', ']', '\n', '\r']) {
        return Err("フォルダ名に使用できない文字が含まれています".to_string());
    }
    Ok(base.to_string())
}

/* ── Samba（Windows ファイル共有） ── */

const SMB_CONF: &str = "/etc/samba/smb.conf";
const SMB_MANAGED_CONF: &str = "/etc/samba/selfex.conf";
const SMB_STATE_FILE: &str = "/etc/samba/selfex.json";

fn smb_is_installed() -> bool {
    Path::new("/usr/sbin/smbd").exists() || Path::new("/usr/bin/smbd").exists()
}

/// Samba のサービス名は OS で異なる。Debian 系は smbd、Arch 系（CachyOS 含む）は smb/nmb
fn smb_service_names() -> Vec<&'static str> {
    if os_is_arch() {
        vec!["smb", "nmb"]
    } else {
        vec!["smbd"]
    }
}

async fn smb_daemon_active() -> bool {
    for svc in smb_service_names() {
        if sh("systemctl", &["is-active", "--quiet", svc], 10000)
            .await
            .is_ok()
        {
            return true;
        }
    }
    if let Ok(r) = sh("pgrep", &["smbd"], 10000).await {
        return !r.stdout.trim().is_empty();
    }
    false
}

async fn smb_autostart_enabled() -> bool {
    for svc in smb_service_names() {
        match sh("systemctl", &["is-enabled", svc], 10000).await {
            Ok(r) => {
                if r.stdout.trim() == "enabled" {
                    return true;
                }
            }
            Err(e) => {
                if e.stdout.trim() == "enabled" {
                    return true;
                }
            }
        }
    }
    false
}

/// Samba 関連サービスを有効化＋起動する（失敗したサービスは無視）
async fn smb_enable_start() -> bool {
    let mut ok = false;
    for svc in smb_service_names() {
        if sh("systemctl", &["enable", "--now", svc], 60000)
            .await
            .is_ok()
        {
            ok = true;
        }
    }
    if !ok && !os_is_arch() {
        if sh("service", &["smbd", "start"], 60000).await.is_ok() {
            ok = true;
        }
    }
    ok
}

async fn smb_set_autostart(on: bool) {
    for svc in smb_service_names() {
        let _ = sh(
            "systemctl",
            &[if on { "enable" } else { "disable" }, svc],
            30000,
        )
        .await;
    }
}

fn smb_read_state() -> Option<Value> {
    let txt = fs::read_to_string(SMB_STATE_FILE).ok()?;
    match serde_json::from_str::<Value>(&txt) {
        Ok(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

fn smb_write_state(s: &Value) -> Result<(), String> {
    if let Some(parent) = Path::new(SMB_STATE_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(
        SMB_STATE_FILE,
        serde_json::to_string_pretty(s).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    chmod(Path::new(SMB_STATE_FILE), 0o600);
    Ok(())
}

fn smb_managed_content() -> String {
    fs::read_to_string(SMB_MANAGED_CONF).unwrap_or_default()
}

fn smb_share_block(
    share: &str,
    abs_path: &Path,
    username: &str,
    guest_ok: bool,
    readonly: bool,
    force_user: &str,
) -> String {
    let mut lines: Vec<String> = vec![
        "# Generated by selfEx - DO NOT EDIT".to_string(),
        format!("# {}", iso_now()),
        String::new(),
        "[global]".to_string(),
        "  map to guest = Bad User".to_string(),
        "  guest account = nobody".to_string(),
        String::new(),
        format!("[{}]", share),
        format!("  path = {}", abs_path.display()),
        "  browseable = yes".to_string(),
        format!("  guest ok = {}", if guest_ok { "yes" } else { "no" }),
        format!("  read only = {}", if readonly { "yes" } else { "no" }),
        "  create mask = 0644".to_string(),
        "  directory mask = 0755".to_string(),
    ];
    if !force_user.is_empty() {
        lines.push(format!("  force user = {}", force_user));
    }
    if !guest_ok && !username.is_empty() {
        lines.push(format!("  valid users = {}", username));
    }
    lines.push(String::new());
    lines.join("\n")
}

async fn smb_owner_name(abs_path: &Path) -> String {
    if let Ok(st) = fs::metadata(abs_path) {
        let uid = st.uid().to_string();
        if let Ok(r) = sh("id", &["-nu", &uid], 10000).await {
            let name = r.stdout.trim();
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    "root".to_string()
}

async fn smb_samba_user_exists(username: &str) -> bool {
    match sh("pdbedit", &["-L"], 15000).await {
        Ok(r) => r
            .stdout
            .lines()
            .any(|l| l.split(':').next().unwrap_or("") == username),
        Err(_) => false,
    }
}

/// ログイン不可シェルの実在パスを返す（Arch 系は /usr/bin/nologin）
fn smb_login_shell() -> &'static str {
    for p in ["/usr/sbin/nologin", "/usr/bin/nologin"] {
        if is_file_path(Path::new(p)) {
            return p;
        }
    }
    "/bin/false"
}

async fn smb_ensure_system_user(username: &str) -> Result<(), ExecErr> {
    if sh("id", &[username], 10000).await.is_ok() {
        return Ok(());
    }
    sh("useradd", &["-M", "-s", smb_login_shell(), username], 30000)
        .await
        .map(|_| ())
        .map_err(ExecErr::from)
}

async fn smb_set_password(username: &str, password: &str) -> Result<(), String> {
    // パスワードは標準入力でのみ渡し、ログ・エラー文には含めない
    let args: Vec<String> = vec![
        "-a".to_string(),
        "-s".to_string(),
        username.to_string(),
    ];
    let stdin_data = format!("{}\n{}\n", password, password);
    match exec_env("smbpasswd", &args, &[], Some(stdin_data), 30000).await {
        Ok(_) => {}
        Err(e) => {
            let detail = e.stderr.trim().replace(password, "****");
            return Err(format!("smbpasswd 失敗: {}", detail));
        }
    }
    let _ = sh("smbpasswd", &["-e", username], 30000).await;
    Ok(())
}

async fn smb_reload() -> Result<(), String> {
    if sh("smbcontrol", &["all", "reload-config"], 30000)
        .await
        .is_ok()
    {
        return Ok(());
    }
    for svc in smb_service_names() {
        if sh("systemctl", &["reload", svc], 30000).await.is_ok() {
            return Ok(());
        }
    }
    for svc in smb_service_names() {
        if sh("systemctl", &["restart", svc], 60000).await.is_ok() {
            return Ok(());
        }
    }
    Err("Samba サービスの再起動に失敗しました".to_string())
}

fn smb_ensure_include() -> Result<(), String> {
    match fs::read_to_string(SMB_CONF) {
        Err(_) => {
            // Arch 系（CachyOS 含む）の pacman 版 samba は既定の smb.conf を同梱しないため、
            // 存在しない場合は最小構成を新規作成する（Debian 系は apt が雛形を配置する）。
            if let Some(parent) = Path::new(SMB_CONF).parent() {
                let _ = fs::create_dir_all(parent);
            }
            let main = [
                "# Generated by selfEx",
                "[global]",
                "  workgroup = WORKGROUP",
                "  server string = selfEx Samba Server",
                "  security = user",
                "  map to guest = Bad User",
                "  log file = /var/log/samba/%m.log",
                "  max log size = 1000",
                "",
                "# Added by selfEx",
                &format!("include = {}", SMB_MANAGED_CONF),
                "",
            ]
            .join("\n");
            fs::write(SMB_CONF, main).map_err(|e| e.to_string())
        }
        Ok(main) => {
            if !main.contains("selfex.conf") {
                use std::io::Write as _;
                let mut f = fs::OpenOptions::new()
                    .append(true)
                    .open(SMB_CONF)
                    .map_err(|e| e.to_string())?;
                write!(f, "\n# Added by selfEx\ninclude = {}\n", SMB_MANAGED_CONF)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }
}

async fn smb_server_ips() -> Vec<String> {
    if let Ok(r) = sh("hostname", &["-I"], 10000).await {
        let ips: Vec<String> = r
            .stdout
            .split_whitespace()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.starts_with("127."))
            .collect();
        if !ips.is_empty() {
            return ips;
        }
    }
    // hostname コマンドが無い環境（Arch 系の最小構成など）は ip コマンドで取得
    if let Ok(r) = sh("ip", &["-o", "-4", "addr", "show"], 10000).await {
        let mut ips = Vec::new();
        for line in r.stdout.lines() {
            if let Some(pos) = line.find("inet ") {
                let rest = &line[pos + 5..];
                let ip: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                if ip.split('.').count() == 4 && !ip.starts_with("127.") {
                    ips.push(ip);
                }
            }
        }
        return ips;
    }
    Vec::new()
}

fn smb_validate_username(username: &str) -> Result<(), String> {
    let chars: Vec<char> = username.chars().collect();
    let ok = !chars.is_empty()
        && chars.len() <= 32
        && (chars[0].is_ascii_alphabetic() || chars[0] == '_')
        && chars[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-');
    if !ok {
        return Err("ユーザー名は英数字・_-・最大32文字で入力してください".to_string());
    }
    Ok(())
}

/* ── Samba API ── */

async fn samba_folders(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let mut dirs: Vec<String> = Vec::new();
    match fs::read_dir(&st.cfg.root_dir) {
        Ok(entries) => {
            for ent in entries.flatten() {
                if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(ent.file_name().to_string_lossy().into_owned());
                }
            }
        }
        Err(e) => return send_err(500, e.to_string()),
    }
    // 原本は localeCompare(b, 'ja')。ここでは通常の文字列順で代用する。
    dirs.sort();
    json_resp(json!({ "success": true, "folders": dirs }))
}

async fn samba_status(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let installed = smb_is_installed();
    let active = if installed {
        smb_daemon_active().await
    } else {
        false
    };
    let state_v = smb_read_state();
    let content = if installed {
        smb_managed_content()
    } else {
        String::new()
    };
    let share_active = match &state_v {
        Some(s) => {
            js_truthy(s.get("enabled"))
                && !js_str(s.get("share")).is_empty()
                && content.contains(&format!("[{}]", js_str(s.get("share"))))
        }
        None => false,
    };
    let ips = if installed {
        smb_server_ips().await
    } else {
        Vec::new()
    };
    let tailnet = if installed {
        tailnet_hostname().await
    } else {
        String::new()
    };
    let autostart = if installed {
        smb_autostart_enabled().await
    } else {
        false
    };
    let share = match &state_v {
        Some(s) => json!({
            "folder": js_str(s.get("folder")),
            "share": js_str(s.get("share")),
            "username": js_str(s.get("username")),
            "guestOk": js_truthy(s.get("guestOk")),
            "readonly": js_truthy(s.get("readonly")),
            "enabled": js_truthy(s.get("enabled")),
        }),
        None => Value::Null,
    };
    let (installing, busy) = {
        let g = lock();
        (g.smb_installing, g.smb_busy)
    };
    json_resp(json!({
        "success": true,
        "installed": installed,
        "running": share_active && active,
        "smbdActive": active,
        "share": share,
        "ips": ips,
        "tailnet": tailnet,
        "autostart": autostart,
        "installing": installing,
        "busy": busy,
    }))
}

async fn samba_install(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    {
        let mut g = lock();
        if g.smb_installing {
            return send_err(409, "セットアップがすでに進行中です");
        }
        if smb_is_installed() {
            return send_err(400, "Samba はすでにインストールされています");
        }
        g.smb_installing = true;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        let send = |tx: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>,
                    event: &str,
                    data: Value| {
            let tx = tx.clone();
            let ev = Event::default().event(event.to_string()).data(data.to_string());
            async move {
                let _ = tx.send(Ok(ev)).await;
            }
        };
        let log = |tx: &tokio::sync::mpsc::Sender<Result<Event, Infallible>>, m: &str| {
            send(tx, "log", json!({ "message": m }))
        };
        let result: Result<(), ExecErr> = async {
            log(&tx, "Samba のセットアップを開始します").await;
            if os_is_arch() {
                log(&tx, "pacman で Samba をインストール中...（数分かかる場合があります）").await;
                pkg_install(&["samba"], 1800000).await.map_err(ExecErr::from)?;
            } else {
                log(&tx, "パッケージリストを更新中...").await;
                sh("apt-get", &["update"], 600000)
                    .await
                    .map_err(ExecErr::from)?;
                log(&tx, "Samba をインストール中...（数分かかる場合があります）").await;
                sh(
                    "bash",
                    &["-c", "DEBIAN_FRONTEND=noninteractive apt-get install -y samba"],
                    1800000,
                )
                .await
                .map_err(ExecErr::from)?;
            }
            log(&tx, "設定ファイルを確認中...").await;
            smb_ensure_include().map_err(|m| ExecErr {
                stdout: String::new(),
                stderr: String::new(),
                message: m,
            })?;
            log(&tx, "設定ファイルの include を確認しました").await;
            if !Path::new(SMB_MANAGED_CONF).exists() {
                let _ = fs::write(
                    SMB_MANAGED_CONF,
                    "# Managed by selfEx - no shares configured\n",
                );
            }
            log(&tx, "Samba サービスを有効化・起動中...").await;
            if !smb_enable_start().await {
                log(&tx, "警告: サービスの自動起動に失敗しました。共有設定時に再試行します").await;
            }
            log(&tx, "Samba のインストールが完了しました！").await;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => send(&tx, "done", json!({ "ok": true })).await,
            Err(e) => {
                let detail_src = if !e.stderr.is_empty() {
                    e.stderr.clone()
                } else if !e.stdout.is_empty() {
                    e.stdout.clone()
                } else {
                    e.message.clone()
                };
                send(
                    &tx,
                    "done",
                    json!({ "ok": false, "error": slice_head(&detail_src, 500) }),
                )
                .await;
            }
        }
        lock().smb_installing = false;
    });
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut resp = Sse::new(stream).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    resp.headers_mut().insert(
        "x-accel-buffering",
        header::HeaderValue::from_static("no"),
    );
    resp
}

async fn samba_start(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    if lock().smb_busy {
        return send_err(409, "すでに処理中です");
    }
    if !smb_is_installed() {
        return send_err(400, "Samba がインストールされていません");
    }
    let body = body_obj(&body);
    let folder_input = js_str(body.get("folder")).trim().to_string();
    let guest_ok = js_truthy(body.get("guestOk"));
    let readonly = js_truthy(body.get("readonly"));
    let username = js_str(body.get("username")).trim().to_string();
    let password = js_str(body.get("password"));
    let (folder, abs, share) = match norm_share_path(&st.cfg, &folder_input) {
        Ok((rel, abs)) => match share_name_of(&rel) {
            Ok(share) => (rel, abs, share),
            Err(m) => return send_err(400, m),
        },
        Err(m) => return send_err(400, m),
    };
    if !guest_ok {
        if username.is_empty() {
            return send_err(
                400,
                "ユーザー名を入力してください（匿名の場合は匿名アクセスを有効にしてください）",
            );
        }
        // 原本では smbValidateUsername の例外は外側 catch で 500 になる
        if let Err(m) = smb_validate_username(&username) {
            return send_err(500, m);
        }
        let is_new = !smb_samba_user_exists(&username).await;
        if is_new && password.is_empty() {
            return send_err(400, "新規ユーザーのためパスワードを入力してください");
        }
    }
    lock().smb_busy = true;
    let resp = async {
        if !guest_ok {
            if let Err(e) = smb_ensure_system_user(&username).await {
                return send_err(500, e.message);
            }
            if !password.is_empty() {
                if let Err(m) = smb_set_password(&username, &password).await {
                    return send_err(500, m);
                }
            } else if !smb_samba_user_exists(&username).await {
                return send_err(400, "パスワードを入力してください");
            }
        }
        let force_user = smb_owner_name(&abs).await;
        if let Err(m) = smb_ensure_include() {
            return send_err(500, m);
        }
        let block = smb_share_block(&share, &abs, &username, guest_ok, readonly, &force_user);
        if let Err(e) = fs::write(SMB_MANAGED_CONF, block) {
            return send_err(500, e.to_string());
        }
        if let Err(e) = sh("testparm", &["-s"], 30000).await {
            let detail = if !e.stderr.is_empty() {
                e.stderr.clone()
            } else {
                e.message.clone()
            };
            return send_err(
                500,
                format!(
                    "smb.conf の検証に失敗しました: {}",
                    slice_head(&detail, 300)
                ),
            );
        }
        chmod(&abs, 0o755);
        smb_enable_start().await;
        if let Err(m) = smb_reload().await {
            return send_err(500, m);
        }
        let state_v = json!({
            "folder": folder,
            "share": share,
            "username": if guest_ok { String::new() } else { username.clone() },
            "guestOk": guest_ok,
            "readonly": readonly,
            "enabled": true,
        });
        if let Err(m) = smb_write_state(&state_v) {
            return send_err(500, m);
        }
        let ips = smb_server_ips().await;
        json_resp(json!({
            "success": true,
            "folder": folder,
            "share": share,
            "guestOk": guest_ok,
            "readonly": readonly,
            "ips": ips,
        }))
    }
    .await;
    lock().smb_busy = false;
    resp
}

async fn samba_stop(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    if lock().smb_busy {
        return send_err(409, "すでに処理中です");
    }
    if !smb_is_installed() {
        return send_err(400, "Samba がインストールされていません");
    }
    lock().smb_busy = true;
    let resp = async {
        let prev = smb_read_state().unwrap_or_else(|| json!({}));
        if let Err(e) = fs::write(
            SMB_MANAGED_CONF,
            "# Managed by selfEx - no shares configured\n",
        ) {
            return send_err(500, e.to_string());
        }
        let _ = smb_reload().await;
        let state_v = json!({
            "folder": js_str(prev.get("folder")),
            "share": js_str(prev.get("share")),
            "username": js_str(prev.get("username")),
            "guestOk": js_truthy(prev.get("guestOk")),
            "readonly": js_truthy(prev.get("readonly")),
            "enabled": false,
        });
        if let Err(m) = smb_write_state(&state_v) {
            return send_err(500, m);
        }
        json_resp(json!({ "success": true }))
    }
    .await;
    lock().smb_busy = false;
    resp
}

async fn samba_autostart(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    if !smb_is_installed() {
        return send_err(400, "Samba がインストールされていません");
    }
    let body = body_obj(&body);
    let on = !(body.get("enabled") == Some(&Value::Bool(false)));
    smb_set_autostart(on).await;
    json_resp(json!({ "success": true, "autostart": on }))
}

/* ── バックアップ（rsync + SSH。selfphoto のバックアップ機能と同方式） ──
   ソース複数・ターゲット1箇所。各ソースはそのフォルダを起点として、
   ターゲット直下に同名フォルダを作成して以下を同期する。
   （例: ソース /opt/1・/opt/2 → ターゲット /backup/1・/backup/2）
   固定オプション: -r -t -u -v --progress（除外: .upload-tmp/）。
   ミラーリングON時は --delete を追加し、ソースに無いファイルを削除する。 */

const BK_FILE: &str = "/var/lib/selfex/backup.json";
const BK_FIXED_OPTS: [&str; 5] = ["-r", "-t", "-u", "-v", "--progress"];
const BK_EXCLUDE: &str = ".upload-tmp/";
const BK_INTERVALS: [i64; 5] = [60, 300, 900, 1800, 3600];
const BK_DEFAULT_INTERVAL: i64 = 300;
const BK_TIME_POLL_SEC: u64 = 15;
const BK_SSH_TIMEOUT: u64 = 20000;

#[derive(Clone)]
struct WatchCfg {
    enabled: bool,
    mode: String,
    interval_sec: i64,
    times: Vec<String>,
    days: Vec<i64>,
}

impl WatchCfg {
    fn to_value(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "mode": self.mode,
            "intervalSec": self.interval_sec,
            "times": self.times,
            "days": self.days,
        })
    }
}

fn bk_default_watch() -> WatchCfg {
    WatchCfg {
        enabled: false,
        mode: "interval".to_string(),
        interval_sec: BK_DEFAULT_INTERVAL,
        times: vec!["02:00".to_string()],
        days: vec![0, 1, 2, 3, 4, 5, 6],
    }
}

#[derive(Clone, Default)]
struct SshCfg {
    enabled: bool,
    host: String,
    user: String,
    port: String,
    key: String,
    password: String,
}

impl SshCfg {
    fn to_value(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "host": self.host,
            "user": self.user,
            "port": self.port,
            "key": self.key,
            "password": self.password,
        })
    }
}

#[derive(Clone)]
struct BkConfig {
    sources: Vec<String>,
    target: String,
    mirror: bool,
    ssh: SshCfg,
    watch: WatchCfg,
    last_run: Option<Value>,
}

fn bk_default_config() -> BkConfig {
    BkConfig {
        sources: Vec::new(),
        target: String::new(),
        mirror: false,
        ssh: SshCfg {
            enabled: false,
            host: String::new(),
            user: String::new(),
            port: "22".to_string(),
            key: String::new(),
            password: String::new(),
        },
        watch: bk_default_watch(),
        last_run: None,
    }
}

fn bk_load() -> BkConfig {
    let mut cfg = bk_default_config();
    let saved = match fs::read_to_string(BK_FILE) {
        Ok(txt) => serde_json::from_str::<Value>(&txt).ok(),
        Err(_) => None,
    };
    if let Some(Value::Object(saved)) = saved {
        if let Some(Value::Array(srcs)) = saved.get("sources") {
            cfg.sources = srcs
                .iter()
                .filter_map(|s| s.as_str().map(|s| s.to_string()))
                .collect();
        }
        if let Some(Value::String(t)) = saved.get("target") {
            cfg.target = t.clone();
        }
        if let Some(m) = saved.get("mirror") {
            cfg.mirror = js_truthy(Some(m));
        }
        if let Some(Value::Object(ssh)) = saved.get("ssh") {
            for k in ["enabled", "host", "user", "port", "key", "password"] {
                if let Some(v) = ssh.get(k) {
                    match k {
                        "enabled" => cfg.ssh.enabled = js_truthy(Some(v)),
                        "host" => cfg.ssh.host = js_str(Some(v)),
                        "user" => cfg.ssh.user = js_str(Some(v)),
                        "port" => cfg.ssh.port = js_str(Some(v)),
                        "key" => cfg.ssh.key = js_str(Some(v)),
                        "password" => cfg.ssh.password = js_str(Some(v)),
                        _ => {}
                    }
                }
            }
        }
        if let Some(Value::Object(watch)) = saved.get("watch") {
            let mut merged = match cfg.watch.to_value() {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            for (k, v) in watch {
                merged.insert(k.clone(), v.clone());
            }
            cfg.watch = bk_norm_watch(Some(&Value::Object(merged)));
        }
        // bkLoad は純粋な読み取り専用（bkLastRun は boot() で1回だけ復元する）
        if let Some(lr @ Value::Object(_)) = saved.get("lastRun") {
            cfg.last_run = Some(lr.clone());
        }
    }
    cfg
}

fn bk_save(cfg: &BkConfig) -> Result<(), String> {
    if let Some(parent) = Path::new(BK_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let v = json!({
        "sources": cfg.sources,
        "target": cfg.target,
        "mirror": cfg.mirror,
        "ssh": cfg.ssh.to_value(),
        "watch": cfg.watch.to_value(),
        "lastRun": cfg.last_run,
    });
    let tmp = format!("{}.tmp", BK_FILE);
    fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, BK_FILE).map_err(|e| e.to_string())?;
    chmod(Path::new(BK_FILE), 0o600);
    Ok(())
}

fn bk_parse_time(s: Option<&Value>) -> Option<String> {
    let text = match s {
        Some(Value::String(t)) => t.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let (h_str, m_str) = text.split_once(':')?;
    if h_str.is_empty()
        || h_str.len() > 2
        || m_str.is_empty()
        || m_str.len() > 2
        || !h_str.chars().all(|c| c.is_ascii_digit())
        || !m_str.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let h: i64 = h_str.parse().ok()?;
    let mi: i64 = m_str.parse().ok()?;
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) {
        return None;
    }
    Some(format!("{:02}:{:02}", h, mi))
}

fn bk_norm_watch(w: Option<&Value>) -> WatchCfg {
    let empty = Map::new();
    let src = match w {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    let mut mode = {
        let m = js_str(src.get("mode"));
        if m.is_empty() {
            "interval".to_string()
        } else {
            m
        }
    };
    if mode != "interval" && mode != "time" {
        mode = "interval".to_string();
    }
    let mut iv = js_parse_int(src.get("intervalSec")).unwrap_or(0);
    if !BK_INTERVALS.contains(&iv) {
        iv = BK_DEFAULT_INTERVAL;
    }
    let mut times: Vec<String> = Vec::new();
    let raw_times: Vec<Value> = match src.get("times") {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
        None => vec![Value::Null],
    };
    for t in &raw_times {
        if let Some(p) = bk_parse_time(Some(t)) {
            if !times.contains(&p) {
                times.push(p);
            }
        }
        if times.len() >= 10 {
            break;
        }
    }
    if times.is_empty() {
        times = vec!["02:00".to_string()];
    }
    let mut days: Vec<i64> = Vec::new();
    if let Some(Value::Array(raw_days)) = src.get("days") {
        for d in raw_days {
            if let Some(di) = js_parse_int(Some(d)) {
                if (0..=6).contains(&di) && !days.contains(&di) {
                    days.push(di);
                }
            }
        }
    }
    if days.is_empty() {
        days = vec![0, 1, 2, 3, 4, 5, 6];
    }
    days.sort();
    WatchCfg {
        enabled: js_truthy(src.get("enabled")),
        mode,
        interval_sec: iv,
        times,
        days,
    }
}

fn bk_norm_sources(list: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(Value::Array(items)) = list {
        for s in items {
            let t = js_str(Some(s))
                .trim()
                .trim_matches('/')
                .to_string();
            if t.is_empty() || t == "." || t == ".." || t.contains('\\') {
                continue;
            }
            if t.split('/').any(|p| p == "..") {
                continue;
            }
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

fn bk_check_source_dir(cfg: &Config, rel: &str) -> Option<String> {
    if rel.is_empty() {
        return Some("source required".to_string());
    }
    let abs = match safe_resolve(cfg, rel) {
        Ok(p) => p,
        Err(_) => return Some("invalid source path".to_string()),
    };
    match fs::metadata(&abs) {
        Ok(m) => {
            if !m.is_dir() {
                return Some(format!("source is not a folder: {}", rel));
            }
        }
        Err(_) => return Some(format!("source not found: {}", rel)),
    }
    None
}

/// 保存時バリデーション（target 空は許容）。実行時は for_run=true で厳密に。
fn bk_validate(app_cfg: &Config, cfg: &BkConfig, for_run: bool) -> Option<String> {
    for s in &cfg.sources {
        if let Some(err) = bk_check_source_dir(app_cfg, s) {
            return Some(err);
        }
    }
    if for_run && cfg.sources.is_empty() {
        return Some("source required".to_string());
    }
    let tgt = cfg.target.trim();
    if for_run && tgt.is_empty() {
        return Some("target required".to_string());
    }
    if !tgt.is_empty() {
        if cfg.ssh.enabled && !cfg.ssh.host.trim().is_empty() {
            let rp = bk_parse_remote(tgt);
            if !(rp.starts_with('/') || rp.starts_with('~')) {
                return Some("remote target must be absolute path".to_string());
            }
        } else if !Path::new(tgt).is_absolute() {
            return Some("target must be absolute".to_string());
        }
    }
    if cfg.ssh.enabled && cfg.ssh.host.trim().is_empty() {
        return Some("ssh host required".to_string());
    }
    let w = bk_norm_watch(Some(&cfg.watch.to_value()));
    if !BK_INTERVALS.contains(&w.interval_sec) {
        return Some("bad interval".to_string());
    }
    if w.mode == "time" {
        if w.times.is_empty() {
            return Some("bad time".to_string());
        }
        for t in &w.times {
            if bk_parse_time(Some(&Value::String(t.clone()))).is_none() {
                return Some("bad time".to_string());
            }
        }
        if w.days.is_empty() || w.days.iter().any(|d| !(0..=6).contains(d)) {
            return Some("bad days".to_string());
        }
    }
    None
}

fn bk_ssh_dest(ssh: &SshCfg) -> String {
    let host = ssh.host.trim();
    let user = ssh.user.trim();
    if user.is_empty() {
        host.to_string()
    } else {
        format!("{}@{}", user, host)
    }
}

fn bk_ssh_args(ssh: &SshCfg) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "ssh".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        "ConnectTimeout=10".to_string(),
    ];
    let port = {
        let p = ssh.port.trim();
        if p.is_empty() {
            "22"
        } else {
            p
        }
    };
    if port != "22" {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    let key = ssh.key.trim();
    if !key.is_empty() {
        args.push("-i".to_string());
        args.push(key.to_string());
    }
    args
}

fn bk_ssh_env(ssh: &SshCfg) -> Vec<(String, String)> {
    if !ssh.password.is_empty() && has_cmd("sshpass") {
        vec![("SSHPASS".to_string(), ssh.password.clone())]
    } else {
        Vec::new()
    }
}

fn bk_ssh_prefix(ssh: &SshCfg) -> Vec<String> {
    if bk_ssh_env(ssh).is_empty() {
        Vec::new()
    } else {
        vec!["sshpass".to_string(), "-e".to_string()]
    }
}

fn bk_parse_remote(tgt: &str) -> String {
    let t = tgt.trim();
    if let Some(pos) = t.rfind(':') {
        let rest = t[pos + 1..].trim();
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    t.to_string()
}

async fn bk_exec(
    cmd: &str,
    args: &[String],
    env_add: &[(String, String)],
    timeout_ms: u64,
) -> Result<ExecOut, ExecErr> {
    exec_env(cmd, args, env_add, None, timeout_ms).await
}

fn passwd_entry() -> (String, String) {
    // os.userInfo() / os.homedir() 相当
    let uid = unsafe { libc::getuid() };
    let mut username = format!("uid={}", uid);
    let mut home = std::env::var("HOME").unwrap_or_default();
    if let Ok(txt) = fs::read_to_string("/etc/passwd") {
        for line in txt.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 6 {
                if let Ok(u) = parts[2].parse::<u32>() {
                    if u == uid {
                        username = parts[0].to_string();
                        if home.is_empty() {
                            home = parts[5].to_string();
                        }
                        break;
                    }
                }
            }
        }
    }
    (username, home)
}

fn bk_ssh_diag(ssh: &SshCfg) -> Value {
    let (run_user, home) = passwd_entry();
    let key = ssh.key.trim();
    let mut key_info = Map::new();
    key_info.insert("specified".to_string(), json!(!key.is_empty()));
    if !key.is_empty() {
        key_info.insert("path".to_string(), json!(key));
        match fs::metadata(key) {
            Ok(st) => {
                key_info.insert("exists".to_string(), json!(st.is_file()));
                let readable = fs::File::open(key).is_ok();
                key_info.insert("readable".to_string(), json!(readable));
            }
            Err(_) => {
                key_info.insert("exists".to_string(), json!(false));
                key_info.insert("readable".to_string(), json!(false));
            }
        }
    }
    let mut defaults: Vec<String> = Vec::new();
    for n in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        if is_file_path(&Path::new(&home).join(".ssh").join(n)) {
            defaults.push(n.to_string());
        }
    }
    json!({
        "runUser": run_user,
        "home": home,
        "sshpassAvailable": has_cmd("sshpass"),
        "passwordSet": !ssh.password.is_empty(),
        "key": Value::Object(key_info),
        "defaultKeys": defaults,
    })
}

fn bk_known_hosts_path() -> String {
    let (_, home) = passwd_entry();
    if home.is_empty() {
        "/root/.ssh/known_hosts".to_string()
    } else {
        Path::new(&home)
            .join(".ssh")
            .join("known_hosts")
            .to_string_lossy()
            .into_owned()
    }
}

struct HostKeyInfo {
    changed: bool,
    fingerprint: String,
    known_hosts: String,
    line: String,
    #[allow(dead_code)]
    suggested_host: String,
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    // to_ascii_lowercase はバイト長を変えないため、元の文字列の添字として使える
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

/// ssh のホスト鍵エラーを検出する（bkParseHostKeyError 相当）
fn bk_parse_host_key_error(log: &str) -> HostKeyInfo {
    let changed = find_ci(log, "REMOTE HOST IDENTIFICATION HAS CHANGED").is_some()
        || (find_ci(log, "Offending ").is_some() && log.contains("known_hosts"))
        || find_ci(log, "Host key verification failed").is_some();
    if !changed {
        return HostKeyInfo {
            changed: false,
            fingerprint: String::new(),
            known_hosts: String::new(),
            line: String::new(),
            suggested_host: String::new(),
        };
    }
    let mut fingerprint = String::new();
    if let Some(pos) = log.find("SHA256:") {
        let rest = &log[pos..];
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | ':'))
            .collect();
        fingerprint = token;
    } else if let Some(pos) = find_ci(log, "fingerprint for ") {
        // "fingerprint for XXX key ... is: YYY" 形式
        let rest = &log[pos..];
        if let Some(is_pos) = find_ci(rest, " is") {
            let after = rest[is_pos + 3..].trim_start_matches([':', ' ']);
            let token: String = after
                .chars()
                .take_while(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | ':' | '_' | '-')
                })
                .collect();
            fingerprint = token;
        }
    }
    let mut known_hosts = String::new();
    let mut line = String::new();
    if let Some(pos) = find_ci(log, "Offending ") {
        let rest = &log[pos..];
        if let Some(kpos) = rest.find(" key in ") {
            let after = &rest[kpos + 8..];
            // "path:line" 形式
            let token: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
            if let Some(cpos) = token.rfind(':') {
                let (p, l) = token.split_at(cpos);
                let l = &l[1..];
                if !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()) {
                    known_hosts = p.to_string();
                    line = l.to_string();
                }
            }
        }
    }
    if known_hosts.is_empty() {
        if let Some(pos) = find_ci(log, "Add correct host key in ") {
            let after = &log[pos + 24..];
            let token: String = after.chars().take_while(|c| !c.is_whitespace()).collect();
            if !token.is_empty() {
                known_hosts = token;
            }
        }
    }
    if known_hosts.is_empty() {
        known_hosts = bk_known_hosts_path();
    }
    let mut suggested_host = String::new();
    if let Some(pos) = log.find("ssh-keygen -f '") {
        let rest = &log[pos + 15..];
        if let Some(end) = rest.find("' -R '") {
            let after = &rest[end + 6..];
            if let Some(end2) = after.find('\'') {
                suggested_host = after[..end2].to_string();
            }
        }
    }
    HostKeyInfo {
        changed: true,
        fingerprint,
        known_hosts,
        line,
        suggested_host,
    }
}

/// known_hosts から指定ホストの古い登録を削除する。
/// 非標準ポートの場合は [host]:port 形式のエントリも併せて消す。
async fn bk_remove_known_host(
    host: &str,
    port: &str,
) -> Result<(bool, String, String), (u16, String)> {
    let h = host.trim();
    if h.is_empty() {
        return Err((400, "host required".to_string()));
    }
    if !h
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err((400, "不正なホスト名です".to_string()));
    }
    if h.len() > 253 {
        return Err((400, "不正なホスト名です".to_string()));
    }
    let kh = bk_known_hosts_path();
    if !is_file_path(Path::new(&kh)) {
        return Ok((false, kh, String::new()));
    }
    let mut targets: Vec<String> = vec![h.to_string()];
    let p = {
        let p = port.trim();
        if p.is_empty() {
            "22"
        } else {
            p
        }
    };
    if p != "22" {
        targets.push(format!("[{}]:{}", h, p));
    }
    let mut removed = false;
    let mut last_out = String::new();
    for t in &targets {
        let args: Vec<String> = vec![
            "-f".to_string(),
            kh.clone(),
            "-R".to_string(),
            t.clone(),
        ];
        match bk_exec("ssh-keygen", &args, &[], 15000).await {
            Ok(r) => {
                last_out.push_str(&r.stdout);
                last_out.push_str(&r.stderr);
                removed = true;
            }
            Err(e) => {
                let msg = format!("{}{}{}", e.stdout, e.stderr, e.message);
                // 未登録の場合 ssh-keygen は "not found" 系メッセージで非0終了する。
                // これは正常 (消すものが無い) として扱う。
                let lower = msg.to_lowercase();
                if lower.contains("not found")
                    || lower.contains("does not exist")
                    || lower.contains("no such")
                {
                    last_out.push_str(&msg);
                    continue;
                }
                return Err((
                    500,
                    format!(
                        "known_hosts の削除に失敗しました: {}",
                        slice_head(&msg, 500)
                    ),
                ));
            }
        }
    }
    Ok((removed, kh, slice_head(&last_out, 500)))
}

fn bk_ssh_hint(diag: &Value) -> String {
    let mut hints: Vec<String> = Vec::new();
    let password_set = js_truthy(diag.get("passwordSet"));
    let sshpass_available = js_truthy(diag.get("sshpassAvailable"));
    if password_set && !sshpass_available {
        hints.push(format!(
            "パスワードが入力されていますが sshpass が無いためパスワード認証に使われていません ({} が必要)。",
            pkg_install_hint("sshpass")
        ));
    }
    let key = diag.get("key").cloned().unwrap_or_else(|| json!({}));
    if js_truthy(key.get("specified")) {
        let path = js_str(key.get("path"));
        if !js_truthy(key.get("exists")) {
            hints.push(format!(
                "鍵ファイル {} がサーバー上に存在しません (サーバーから見える絶対パスを指定してください)。",
                path
            ));
        } else if !js_truthy(key.get("readable")) {
            hints.push(format!(
                "鍵ファイル {} が読み取れません (パーミッションを確認)。",
                path
            ));
        }
    } else {
        let defaults_empty = match diag.get("defaultKeys") {
            Some(Value::Array(a)) => a.is_empty(),
            _ => true,
        };
        if defaults_empty {
            hints.push(format!(
                "サーバー実行ユーザー({})の {}/.ssh に秘密鍵が無く、鍵ファイルも未指定です。サーバー用の鍵を作って転送先に登録するか、鍵ファイルに絶対パスを指定してください。",
                js_str(diag.get("runUser")),
                js_str(diag.get("home"))
            ));
        }
    }
    if hints.is_empty() {
        hints.push("転送先の authorized_keys・ユーザー名・パスワードを確認してください。".to_string());
    }
    hints.join(" ")
}

fn bk_ssh_full(ssh: &SshCfg, extra: &[String]) -> (String, Vec<String>) {
    let mut full = bk_ssh_prefix(ssh);
    full.extend(bk_ssh_args(ssh));
    full.extend(extra.iter().cloned());
    let cmd = full.first().cloned().unwrap_or_default();
    let args = if full.len() > 1 {
        full[1..].to_vec()
    } else {
        Vec::new()
    };
    (cmd, args)
}

fn host_key_value(host: &str, port: &str, hk: &HostKeyInfo) -> Value {
    json!({
        "host": host,
        "port": port,
        "fingerprint": hk.fingerprint,
        "knownHosts": hk.known_hosts,
        "line": hk.line,
    })
}

async fn bk_test_ssh(ssh: &SshCfg) -> Value {
    let host = ssh.host.trim().to_string();
    if host.is_empty() {
        return json!({ "ok": false, "error": "ssh host required" });
    }
    if !has_cmd("ssh") {
        return json!({ "ok": false, "error": "ssh not found" });
    }
    let diag = bk_ssh_diag(ssh);
    if js_truthy(diag.get("passwordSet")) && !js_truthy(diag.get("sshpassAvailable")) {
        return json!({
            "ok": false,
            "error": format!(
                "パスワード認証できません: sshpass が未導入のため無視されます。{} で導入するか、鍵認証を使ってください。",
                pkg_install_hint("sshpass")
            ),
            "diagnostics": diag,
            "needSshpassInstall": true,
        });
    }
    let dest = bk_ssh_dest(ssh);
    let extra: Vec<String> = vec![dest, "echo".to_string(), "ok".to_string()];
    let (cmd, args) = bk_ssh_full(ssh, &extra);
    let port = if ssh.port.is_empty() {
        "22".to_string()
    } else {
        ssh.port.clone()
    };
    match bk_exec(&cmd, &args, &bk_ssh_env(ssh), BK_SSH_TIMEOUT).await {
        Ok(r) => {
            if r.stdout.trim().ends_with("ok") {
                return json!({ "ok": true, "message": "SSH接続OK", "diagnostics": diag });
            }
            let log = slice_head(format!("{}{}", r.stdout, r.stderr).trim(), 2000);
            let hk = bk_parse_host_key_error(&log);
            if hk.changed {
                return json!({
                    "ok": false,
                    "error": format!("ssh connection failed: {}", log),
                    "diagnostics": diag,
                    "hostKeyChanged": true,
                    "hostKey": host_key_value(&host, &port, &hk),
                });
            }
            json!({
                "ok": false,
                "error": format!("ssh connection failed: {}", log),
                "diagnostics": diag,
            })
        }
        Err(e) => {
            let log = slice_head(&format!("{}{}{}", e.stdout, e.stderr, e.message), 2000);
            let hk = bk_parse_host_key_error(&log);
            let mut err = format!("ssh connection failed: {}", log);
            if hk.changed {
                err.push_str(" [ヒント: 接続先のホスト鍵が変更されています。古い登録を削除して再接続してください");
                if !hk.fingerprint.is_empty() {
                    err.push_str(&format!(" (新しい鍵: {})", hk.fingerprint));
                }
                err.push(']');
                return json!({
                    "ok": false,
                    "error": err,
                    "diagnostics": diag,
                    "hostKeyChanged": true,
                    "hostKey": host_key_value(&host, &port, &hk),
                });
            }
            if find_ci(&log, "Permission denied").is_some() {
                err.push_str(&format!(" [ヒント: {}]", bk_ssh_hint(&diag)));
            }
            json!({ "ok": false, "error": err, "diagnostics": diag })
        }
    }
}

struct TargetCheck {
    ok: bool,
    error: String,
    message: String,
    created: bool,
    host_key_changed: bool,
    host_key: Option<Value>,
}

impl TargetCheck {
    fn fail(error: String) -> Self {
        TargetCheck {
            ok: false,
            error,
            message: String::new(),
            created: false,
            host_key_changed: false,
            host_key: None,
        }
    }
}

async fn bk_check_target(target: &str, ssh: &SshCfg, create: bool) -> TargetCheck {
    let tgt = target.trim();
    if tgt.is_empty() {
        return TargetCheck::fail("target required".to_string());
    }
    let use_ssh = ssh.enabled && !ssh.host.trim().is_empty();
    if use_ssh {
        let remote = bk_parse_remote(tgt);
        if !(remote.starts_with('/') || remote.starts_with('~')) {
            return TargetCheck::fail("remote target must be absolute path".to_string());
        }
        if !has_cmd("ssh") {
            return TargetCheck::fail("ssh not found".to_string());
        }
        let dest = bk_ssh_dest(ssh);
        let env = bk_ssh_env(ssh);
        let host = ssh.host.trim().to_string();
        let port = if ssh.port.is_empty() {
            "22".to_string()
        } else {
            ssh.port.clone()
        };
        let run = |extra: Vec<String>| {
            let mut all = vec![dest.clone()];
            all.extend(extra);
            let (cmd, args) = bk_ssh_full(ssh, &all);
            let env = env.clone();
            async move { bk_exec(&cmd, &args, &env, BK_SSH_TIMEOUT).await }
        };
        let mut existed = true;
        if run(vec![
            "test".to_string(),
            "-d".to_string(),
            remote.clone(),
        ])
        .await
        .is_err()
        {
            existed = false;
        }
        if !existed && create {
            if let Err(e) = run(vec![
                "mkdir".to_string(),
                "-p".to_string(),
                remote.clone(),
            ])
            .await
            {
                let m = slice_head(
                    &format!(
                        "{}{}",
                        e.stdout,
                        if !e.stderr.is_empty() {
                            e.stderr.clone()
                        } else {
                            e.message.clone()
                        }
                    ),
                    2000,
                );
                let hk = bk_parse_host_key_error(&m);
                let mut tc = TargetCheck::fail(format!("mkdir remote failed: {}", m));
                if hk.changed {
                    tc.host_key_changed = true;
                    tc.host_key = Some(host_key_value(&host, &port, &hk));
                }
                return tc;
            }
        }
        if let Err(e) = run(vec![
            "test".to_string(),
            "-d".to_string(),
            remote.clone(),
        ])
        .await
        {
            let m = slice_head(&format!("{}{}", e.stdout, e.stderr), 2000);
            let hk = bk_parse_host_key_error(&m);
            let mut tc = TargetCheck::fail(format!("remote target not found: {}", m));
            if hk.changed {
                tc.host_key_changed = true;
                tc.host_key = Some(host_key_value(&host, &port, &hk));
            }
            return tc;
        }
        return TargetCheck {
            ok: true,
            error: String::new(),
            message: if existed {
                "フォルダOK（既存）".to_string()
            } else {
                "フォルダを作成しました".to_string()
            },
            created: !existed,
            host_key_changed: false,
            host_key: None,
        };
    }
    if !Path::new(tgt).is_absolute() {
        return TargetCheck::fail("target must be absolute".to_string());
    }
    let existed = is_dir_path(Path::new(tgt));
    if !existed && create {
        if let Err(e) = fs::create_dir_all(tgt) {
            return TargetCheck::fail(format!("mkdir target failed: {}", e));
        }
    }
    if !is_dir_path(Path::new(tgt)) {
        return TargetCheck::fail("target not found".to_string());
    }
    // fs.accessSync(tgt, W_OK | X_OK) 相当
    let writable = match std::ffi::CString::new(tgt) {
        Ok(c) => unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 },
        Err(_) => false,
    };
    if !writable {
        return TargetCheck::fail("target not writable".to_string());
    }
    TargetCheck {
        ok: true,
        error: String::new(),
        message: if existed {
            "フォルダOK（既存）".to_string()
        } else {
            "フォルダを作成しました".to_string()
        },
        created: !existed,
        host_key_changed: false,
        host_key: None,
    }
}

struct BkJob {
    rel: String,
    dest: String,
    argv: Vec<String>,
    env_add: Vec<(String, String)>,
    use_ssh: bool,
}

fn bk_build_jobs(app_cfg: &Config, cfg: &BkConfig) -> Vec<BkJob> {
    let ssh = &cfg.ssh;
    let use_ssh = ssh.enabled && !ssh.host.trim().is_empty();
    let tgt = cfg.target.trim();
    // 各ソースはそのフォルダを起点とし、ターゲット直下に同名フォルダを作成して
    // 以下を同期する。（例: ソース opt/1・opt/2 → ターゲット /backup/1・/backup/2）
    cfg.sources
        .iter()
        .map(|rel| {
            let src_abs = format!("{}/", app_cfg.root_dir.join(rel).display());
            let base = Path::new(rel)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel.clone());
            let (dest, ssh_cmd, env_add) = if use_ssh {
                let mut parts: Vec<String> = vec![
                    "ssh".to_string(),
                    "-o".to_string(),
                    "StrictHostKeyChecking=no".to_string(),
                ];
                let port = {
                    let p = ssh.port.trim();
                    if p.is_empty() {
                        "22"
                    } else {
                        p
                    }
                };
                if port != "22" {
                    parts.push("-p".to_string());
                    parts.push(port.to_string());
                }
                let key = ssh.key.trim();
                if !key.is_empty() {
                    parts.push("-i".to_string());
                    parts.push(key.to_string());
                }
                let ssh_cmd = parts.join(" ");
                let user = ssh.user.trim();
                let prefix = if user.is_empty() {
                    String::new()
                } else {
                    format!("{}@", user)
                };
                let remote_base = bk_parse_remote(tgt).trim_end_matches('/').to_string();
                let remote_dest = format!("{}/{}", remote_base, base);
                let dest = format!("{}{}:{}", prefix, ssh.host.trim(), remote_dest);
                let mut env_add = Vec::new();
                if !ssh.password.is_empty() && has_cmd("sshpass") {
                    env_add.push(("SSHPASS".to_string(), ssh.password.clone()));
                }
                (dest, Some(ssh_cmd), env_add)
            } else {
                (format!("{}/", Path::new(tgt).join(&base).display()), None, Vec::new())
            };
            let mut argv: Vec<String> = vec!["rsync".to_string()];
            argv.extend(BK_FIXED_OPTS.iter().map(|s| s.to_string()));
            argv.push(format!("--exclude={}", BK_EXCLUDE));
            if cfg.mirror {
                argv.push("--delete".to_string());
            }
            if let Some(ssh_cmd) = &ssh_cmd {
                argv.push("-e".to_string());
                argv.push(ssh_cmd.clone());
            }
            if !env_add.is_empty() {
                let mut with_prefix = vec!["sshpass".to_string(), "-e".to_string()];
                with_prefix.extend(argv);
                argv = with_prefix;
            }
            argv.push(src_abs);
            argv.push(dest.clone());
            BkJob {
                rel: rel.clone(),
                dest,
                argv,
                env_add,
                use_ssh,
            }
        })
        .collect()
}

fn bk_finish(ok: bool, exit_code: i64, log: &str, started: f64, detail: &str) -> Value {
    let last = json!({
        "ok": ok,
        "exitCode": exit_code,
        "startedAt": started,
        "finishedAt": now_ms() as f64 / 1000.0,
        "logTail": slice_tail(log, 8000),
        "detail": detail,
    });
    lock().bk_last_run = Some(last.clone());
    let mut cfg = bk_load();
    cfg.last_run = Some(last.clone());
    let _ = bk_save(&cfg);
    last
}

/// 戻り値: None = alreadyRunning、Some(lastRun)
async fn bk_run_once(app_cfg: Arc<Config>, detail: &str) -> Option<Value> {
    {
        let mut g = lock();
        if g.bk_running {
            return None;
        }
        g.bk_running = true;
    }
    let started = now_ms() as f64 / 1000.0;
    let result = async {
        if !has_cmd("rsync") {
            return bk_finish(
                false,
                -1,
                &format!(
                    "rsync not found ({} で導入してください)",
                    pkg_install_hint("rsync")
                ),
                started,
                detail,
            );
        }
        let cfg = bk_load();
        if let Some(err) = bk_validate(&app_cfg, &cfg, true) {
            return bk_finish(
                false,
                -1,
                &format!("invalid config: {}", err),
                started,
                detail,
            );
        }
        let jobs = bk_build_jobs(&app_cfg, &cfg);
        let mut all_log = String::new();
        let mut fail = 0;
        for job in &jobs {
            if !job.use_ssh {
                if let Err(e) = fs::create_dir_all(&job.dest) {
                    all_log.push_str(&format!("\n[{}] mkdir failed: {}\n", job.rel, e));
                    fail += 1;
                    continue;
                }
            } else {
                let base = Path::new(&job.rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| job.rel.clone());
                let target_dir = format!("{}/{}", cfg.target, base);
                let chk = bk_check_target(&target_dir, &cfg.ssh, true).await;
                if !chk.ok {
                    all_log.push_str(&format!(
                        "\n[{}] target check failed: {}\n",
                        job.rel, chk.error
                    ));
                    fail += 1;
                    continue;
                }
            }
            all_log.push_str(&format!("\n$ {}\n", job.argv.join(" ")));
            let (cmd, args) = job.argv.split_first().unwrap();
            let (code, log) = run_spawn(cmd, args, &job.env_add, 60000, 6 * 3600 * 1000).await;
            all_log.push_str(&log);
            all_log.push('\n');
            all_log.push_str(&format!("[{}] exit {}\n", job.rel, code));
            if code != 0 {
                fail += 1;
            }
        }
        bk_finish(
            fail == 0,
            if fail == 0 { 0 } else { 1 },
            &all_log,
            started,
            detail,
        )
    }
    .await;
    lock().bk_running = false;
    Some(result)
}

/// 戻り値: true = started、false = alreadyRunning
fn bk_run_async(app_cfg: Arc<Config>, detail: &str) -> bool {
    if lock().bk_running {
        return false;
    }
    let detail = detail.to_string();
    tokio::spawn(async move {
        let _ = bk_run_once(app_cfg, &detail).await;
    });
    true
}

fn bk_status() -> Value {
    let cfg = bk_load();
    let (running, watching, last_run_mem) = {
        let g = lock();
        (
            g.bk_running,
            g.bk_watch.is_some(),
            g.bk_last_run.clone(),
        )
    };
    json!({
        "rsyncAvailable": has_cmd("rsync"),
        "running": running,
        "watching": watching,
        "watch": cfg.watch.to_value(),
        "sources": cfg.sources,
        "target": cfg.target,
        "lastRun": last_run_mem.or(cfg.last_run),
    })
}

fn bk_current_watch() -> WatchCfg {
    bk_norm_watch(Some(&bk_load().watch.to_value()))
}

fn bk_time_matches(hm: &str, wday: i64, times: &[String], days: &[i64]) -> bool {
    days.contains(&wday) && times.iter().any(|t| t == hm)
}

fn bk_now_hm() -> (String, i64, String) {
    let n = Local::now();
    let hm = format!("{:02}:{:02}", n.hour(), n.minute());
    let wday = n.weekday().num_days_from_sunday() as i64;
    let key = format!("{}-{}-{} {}", n.year(), n.month(), n.day(), hm);
    (hm, wday, key)
}

fn bk_time_tick(app_cfg: Arc<Config>) {
    if lock().bk_running {
        return;
    }
    let w = bk_current_watch();
    if !w.enabled || w.mode != "time" {
        return;
    }
    let (hm, wday, key) = bk_now_hm();
    if !bk_time_matches(&hm, wday, &w.times, &w.days) {
        return;
    }
    {
        let mut g = lock();
        if g.bk_last_fired_minute.as_deref() == Some(key.as_str()) {
            return;
        }
        g.bk_last_fired_minute = Some(key.clone());
    }
    eprintln!("Backup watch-time matched {} -> starting backup", key);
    tokio::spawn(async move {
        let _ = bk_run_once(app_cfg, "watch-time").await;
    });
}

fn bk_set_watch(app_cfg: Arc<Config>, enabled: bool) -> bool {
    {
        let mut g = lock();
        if let Some(handle) = g.bk_watch.take() {
            handle.abort();
        }
    }
    if enabled {
        let w = bk_current_watch();
        if w.mode == "time" {
            // bkLastFiredMinute はここでリセットしない。保存し直し直後の同一分による
            // 二重実行を防ぐため（キーに日付+時刻を含むので日またぎの誤抑止は起きない）。
            eprintln!(
                "Backup watch-time started: times={} days={}",
                w.times.join(","),
                w.days
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let cfg2 = app_cfg.clone();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(BK_TIME_POLL_SEC)).await;
                    bk_time_tick(cfg2.clone());
                }
            });
            lock().bk_watch = Some(handle);
            // 保存・起動直後に即時判定する。対象分内に保存や対象分内の再起動でも、
            // 初回ポーリングを待たずその場で実行される。
            bk_time_tick(app_cfg);
        } else {
            let sec = if BK_INTERVALS.contains(&w.interval_sec) {
                w.interval_sec
            } else {
                BK_DEFAULT_INTERVAL
            };
            let handle = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(sec as u64)).await;
                    if !lock().bk_running {
                        let _ = bk_run_once(app_cfg.clone(), "watch").await;
                    }
                }
            });
            lock().bk_watch = Some(handle);
        }
    }
    lock().bk_watch.is_some()
}

fn bk_ensure_watch(app_cfg: Arc<Config>) {
    if bk_load().watch.enabled {
        bk_set_watch(app_cfg, true);
    }
}

fn bk_ssh_from_body(body: &Map<String, Value>) -> SshCfg {
    let saved = bk_load().ssh;
    let mut ssh = saved.clone();
    if let Some(Value::Object(src)) = body.get("ssh") {
        for k in ["enabled", "host", "user", "port", "key", "password"] {
            if let Some(v) = src.get(k) {
                match k {
                    "enabled" => ssh.enabled = js_truthy(Some(v)),
                    "host" => ssh.host = js_str(Some(v)),
                    "user" => ssh.user = js_str(Some(v)),
                    "port" => ssh.port = js_str(Some(v)),
                    "key" => ssh.key = js_str(Some(v)),
                    "password" => ssh.password = js_str(Some(v)),
                    _ => {}
                }
            }
        }
        match src.get("password") {
            None | Some(Value::Null) => ssh.password = saved.password.clone(),
            Some(Value::String(p)) if p.is_empty() || p == "****" => {
                ssh.password = saved.password.clone()
            }
            _ => {}
        }
    }
    ssh
}

/* ── バックアップ API ── */

async fn backup_config_get(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let cfg = bk_load();
    let mut ssh = cfg.ssh.clone();
    ssh.password = if cfg.ssh.password.is_empty() {
        String::new()
    } else {
        "****".to_string()
    };
    let (watching, last_run_mem) = {
        let g = lock();
        (g.bk_watch.is_some(), g.bk_last_run.clone())
    };
    json_resp(json!({
        "success": true,
        "sources": cfg.sources,
        "target": cfg.target,
        "mirror": cfg.mirror,
        "ssh": ssh.to_value(),
        "watch": cfg.watch.to_value(),
        "fixedOptions": BK_FIXED_OPTS,
        "exclude": BK_EXCLUDE,
        "intervals": BK_INTERVALS,
        "rsyncAvailable": has_cmd("rsync"),
        "watching": watching,
        "lastRun": last_run_mem.or(cfg.last_run),
    }))
}

/// watch のマージ（バックアップ / rclone 共通）。スケジュール更新時は自動で監視ON。
fn merge_watch(current: &WatchCfg, body_watch: &Map<String, Value>) -> WatchCfg {
    let mut merged = match current.to_value() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Some(v) = body_watch.get("enabled") {
        merged.insert("enabled".to_string(), json!(js_truthy(Some(v))));
    }
    for k in ["mode", "intervalSec", "times", "days"] {
        if let Some(v) = body_watch.get(k) {
            merged.insert(k.to_string(), v.clone());
        }
    }
    // スケジュール (mode/intervalSec/times/days) が更新されたら自動で監視ONにする。
    // 「時刻を指定して保存したのに実行されない」事故を防ぐため。
    // 明示的な停止は watch API (enabled:false) で行う。
    if ["mode", "intervalSec", "times", "days"]
        .iter()
        .any(|k| body_watch.contains_key(*k))
    {
        merged.insert("enabled".to_string(), json!(true));
    }
    bk_norm_watch(Some(&Value::Object(merged)))
}

async fn backup_config_post(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let mut cfg = bk_load();
    if let Some(v) = body.get("sources") {
        cfg.sources = bk_norm_sources(Some(v));
    }
    if let Some(Value::String(t)) = body.get("target") {
        cfg.target = t.trim().to_string();
    }
    if let Some(v) = body.get("mirror") {
        cfg.mirror = js_truthy(Some(v));
    }
    if matches!(body.get("ssh"), Some(Value::Object(_))) {
        cfg.ssh = bk_ssh_from_body(&body);
    }
    if let Some(Value::Object(w)) = body.get("watch") {
        cfg.watch = merge_watch(&cfg.watch, w);
    }
    if let Some(err) = bk_validate(&st.cfg, &cfg, false) {
        return send_err(400, err);
    }
    if let Err(m) = bk_save(&cfg) {
        return send_err(500, m);
    }
    bk_set_watch(st.cfg.clone(), cfg.watch.enabled);
    json_resp(json!({ "success": true, "watching": cfg.watch.enabled }))
}

async fn backup_sources_add(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let rel = js_str(body.get("path")).trim().trim_matches('/').to_string();
    if rel.is_empty() {
        return send_err(400, "フォルダを指定してください");
    }
    if let Some(err) = bk_check_source_dir(&st.cfg, &rel) {
        return send_err(400, err);
    }
    let mut cfg = bk_load();
    let mut list: Vec<Value> = cfg.sources.iter().map(|s| json!(s)).collect();
    list.push(json!(rel));
    cfg.sources = bk_norm_sources(Some(&Value::Array(list)));
    if let Err(m) = bk_save(&cfg) {
        return send_err(500, m);
    }
    json_resp(json!({ "success": true, "sources": cfg.sources }))
}

async fn backup_sources_remove(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let rel = js_str(body.get("path")).trim().trim_matches('/').to_string();
    let mut cfg = bk_load();
    cfg.sources.retain(|s| s != &rel);
    if let Err(m) = bk_save(&cfg) {
        return send_err(500, m);
    }
    json_resp(json!({ "success": true, "sources": cfg.sources }))
}

async fn backup_run(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    if !bk_run_async(st.cfg.clone(), "manual") {
        return send_err(409, "バックアップがすでに実行中です");
    }
    json_resp(json!({ "success": true, "started": true }))
}

async fn backup_status(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let mut v = bk_status();
    if let Value::Object(ref mut m) = v {
        let mut out = Map::new();
        out.insert("success".to_string(), json!(true));
        for (k, val) in m.iter() {
            out.insert(k.clone(), val.clone());
        }
        v = Value::Object(out);
    }
    json_resp(v)
}

async fn backup_watch(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let enabled = js_truthy(body.get("enabled"));
    let mut cfg = bk_load();
    cfg.watch.enabled = enabled;
    if let Err(m) = bk_save(&cfg) {
        return send_err(500, m);
    }
    let watching = bk_set_watch(st.cfg.clone(), enabled);
    json_resp(json!({ "success": true, "watching": watching }))
}

async fn backup_ssh_test(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let ssh = bk_ssh_from_body(&body);
    let r = bk_test_ssh(&ssh).await;
    if js_truthy(r.get("ok")) {
        json_resp(json!({
            "success": true,
            "message": js_str(r.get("message")),
            "diagnostics": r.get("diagnostics").cloned().unwrap_or(Value::Null),
        }))
    } else {
        let mut out = Map::new();
        out.insert("success".to_string(), json!(false));
        out.insert("error".to_string(), json!(js_str(r.get("error"))));
        if let Some(d) = r.get("diagnostics") {
            out.insert("diagnostics".to_string(), d.clone());
        }
        out.insert(
            "needSshpassInstall".to_string(),
            json!(js_truthy(r.get("needSshpassInstall"))),
        );
        out.insert(
            "hostKeyChanged".to_string(),
            json!(js_truthy(r.get("hostKeyChanged"))),
        );
        out.insert(
            "hostKey".to_string(),
            r.get("hostKey").cloned().unwrap_or(Value::Null),
        );
        json_resp(Value::Object(out))
    }
}

/// known_hosts に残った古いホスト鍵を削除する。
async fn backup_ssh_knownhost_reset(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let src: Map<String, Value> = match body.get("ssh") {
        Some(Value::Object(m)) => m.clone(),
        _ => body.clone(),
    };
    let mut host = js_str(src.get("host")).trim().to_string();
    let mut port = {
        let p = js_str(src.get("port")).trim().to_string();
        if p.is_empty() {
            "22".to_string()
        } else {
            p
        }
    };
    if host.is_empty() {
        // フォーム値が送られていない場合は保存済み設定を使う
        let cfg = bk_load();
        let saved_host = cfg.ssh.host.trim().to_string();
        if !saved_host.is_empty() {
            host = saved_host;
        }
        let saved_port = cfg.ssh.port.trim().to_string();
        if !saved_port.is_empty() {
            port = saved_port;
        }
    }
    match bk_remove_known_host(&host, &port).await {
        Ok((removed, known_hosts, _detail)) => json_resp(json!({
            "success": true,
            "message": "ホスト鍵の古い登録を削除しました。再度「接続確認」してください。",
            "knownHosts": known_hosts,
            "removed": removed,
        })),
        Err((status, msg)) => send_err(status, msg),
    }
}

async fn backup_sshpass_install(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    if has_cmd("sshpass") {
        return json_resp(json!({
            "success": true,
            "message": "sshpass はすでにインストールされています",
            "alreadyInstalled": true,
        }));
    }
    {
        let mut g = lock();
        if g.bk_sshpass_installing {
            return send_err(409, "インストールがすでに進行中です");
        }
        g.bk_sshpass_installing = true;
    }
    let result = pkg_install(&["sshpass"], 1800000).await;
    lock().bk_sshpass_installing = false;
    match result {
        Ok(()) => {
            if !has_cmd("sshpass") {
                return send_err(
                    400,
                    "インストールを実行しましたが sshpass が見つかりません",
                );
            }
            json_resp(json!({
                "success": true,
                "message": "sshpass をインストールしました",
            }))
        }
        Err(e) => {
            let detail_src = if !e.stderr.is_empty() {
                e.stderr.clone()
            } else if !e.stdout.is_empty() {
                e.stdout.clone()
            } else {
                e.message.clone()
            };
            send_err(400, slice_head(&detail_src, 500))
        }
    }
}

async fn backup_target_check(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let target = match body.get("target") {
        Some(Value::String(t)) => t.clone(),
        _ => bk_load().target,
    };
    let ssh = bk_ssh_from_body(&body);
    let r = bk_check_target(&target, &ssh, true).await;
    if r.ok {
        json_resp(json!({
            "success": true,
            "message": r.message,
            "created": r.created,
        }))
    } else {
        json_resp(json!({
            "success": false,
            "error": r.error,
            "hostKeyChanged": r.host_key_changed,
            "hostKey": r.host_key,
        }))
    }
}

/* ── rclone（クラウドへのバックアップ。rcloneGUI の機能を selfEx に統合） ──
   コピー元（ローカルフォルダ）は複数指定でき、転送先は rclone の
   「リモート名:パス」1箇所のみ。各ソースはフォルダ名を保って転送先直下へ
   コピーする。（例: ソース Photos/2026 → 転送先 gdrive:backup/2026）
   固定オプション: --stats 2s --stats-one-line -v（除外: .upload-tmp/）。
   ミラーリングON時は sync を使い、ソースに無いファイルを転送先で削除する。
   スケジュール（間隔 / 指定時刻+曜日）の扱いはバックアップパネルと同一。 */

const RC_FILE: &str = "/var/lib/selfex/rclone.json";
const RC_DIR: &str = "/var/lib/selfex/rclone";
const RC_CONF_PATH: &str = "/var/lib/selfex/rclone/rclone.conf";
const RC_JOBS_DIR: &str = "/var/lib/selfex/rclone/jobs";
const RC_SHARE_CONF: &str = "/opt/rclonegui/config/rclone.conf";
const RC_FIXED_OPTS: [&str; 4] = ["--stats", "2s", "--stats-one-line", "-v"];
const RC_EXCLUDE: &str = ".upload-tmp/";
const RC_REMOTE_TYPES: [&str; 2] = ["drive", "onedrive"];
const RC_JOB_RETENTION_DAYS: i64 = 30;
const RC_TIMEOUT_MS: u64 = 30000;
const RC_AUTH_TIMEOUT_MS: u64 = 300000;

fn rc_ensure_dirs() {
    let _ = fs::create_dir_all(RC_DIR);
    let _ = fs::create_dir_all(RC_JOBS_DIR);
    // 既存の rcloneGUI を使っている環境では、その設定を一度だけ取り込む
    if !Path::new(RC_CONF_PATH).exists() && Path::new(RC_SHARE_CONF).exists() {
        if fs::copy(RC_SHARE_CONF, RC_CONF_PATH).is_ok() {
            chmod(Path::new(RC_CONF_PATH), 0o600);
            eprintln!(
                "[rclone] rcloneGUI の設定を取り込みました: {}",
                RC_SHARE_CONF
            );
        }
    }
}

fn rc_read_conf() -> String {
    if Path::new(RC_CONF_PATH).exists() {
        fs::read_to_string(RC_CONF_PATH).unwrap_or_default()
    } else {
        String::new()
    }
}

fn rc_write_conf(content: &str) -> Result<(), String> {
    rc_ensure_dirs();
    let tmp = format!("{}.tmp", RC_CONF_PATH);
    fs::write(&tmp, format!("{}\n", content.trim())).map_err(|e| e.to_string())?;
    fs::rename(&tmp, RC_CONF_PATH).map_err(|e| e.to_string())?;
    chmod(Path::new(RC_CONF_PATH), 0o600);
    Ok(())
}

fn rc_valid_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn rc_valid_job_id(id: &str) -> bool {
    rc_valid_remote_name(id)
}

struct RcRemote {
    name: String,
    type_: String,
    #[allow(dead_code)]
    params: Map<String, Value>,
}

/// rclone.conf を [名前] / key = value 形式で読み取る（rcloneGUI と同一方式）
fn rc_parse_remotes() -> Vec<RcRemote> {
    let content = rc_read_conf();
    if content.trim().is_empty() {
        return Vec::new();
    }
    let mut remotes: Vec<RcRemote> = Vec::new();
    let mut current: Option<RcRemote> = None;
    for line in content.split('\n') {
        let section = if line.starts_with('[') && line.ends_with(']') && line.len() > 2 {
            Some(&line[1..line.len() - 1])
        } else {
            None
        };
        if let Some(name) = section {
            if let Some(cur) = current.take() {
                remotes.push(cur);
            }
            current = Some(RcRemote {
                name: name.to_string(),
                type_: String::new(),
                params: Map::new(),
            });
        } else if let Some(cur) = current.as_mut() {
            if let Some(eq) = line.find('=') {
                let key = line[..eq].trim().to_string();
                let val = line[eq + 1..].trim().to_string();
                if key == "type" {
                    cur.type_ = val.clone();
                }
                cur.params.insert(key, json!(val));
            }
        }
    }
    if let Some(cur) = current.take() {
        remotes.push(cur);
    }
    remotes
}

fn rc_rclone_env() -> Vec<(String, String)> {
    vec![("RCLONE_CONFIG".to_string(), RC_CONF_PATH.to_string())]
}

struct RcSyncResult {
    ok: bool,
    data: String,
    error: String,
}

async fn rc_rclone_sync(args: &[String], timeout_ms: u64) -> RcSyncResult {
    rc_ensure_dirs();
    match exec_env(
        "rclone",
        args,
        &rc_rclone_env(),
        None,
        if timeout_ms == 0 {
            RC_TIMEOUT_MS
        } else {
            timeout_ms
        },
    )
    .await
    {
        Ok(r) => RcSyncResult {
            ok: true,
            data: r.stdout.trim().to_string(),
            error: String::new(),
        },
        Err(e) => {
            let msg = if !e.stdout.trim().is_empty() {
                e.stdout.trim().to_string()
            } else {
                e.message.clone()
            };
            RcSyncResult {
                ok: false,
                data: String::new(),
                error: slice_head(msg.trim(), 2000),
            }
        }
    }
}

async fn rc_version_text() -> String {
    if let Some(v) = lock().rc_version_cache.clone() {
        return v;
    }
    if !has_cmd("rclone") {
        lock().rc_version_cache = Some(String::new());
        return String::new();
    }
    let r = rc_rclone_sync(&["version".to_string()], 10000).await;
    let mut v = String::new();
    if r.ok {
        let first = r.data.lines().next().unwrap_or("");
        // /v?([0-9][^\s-]*)/
        if let Some(pos) = first.find(|c: char| c.is_ascii_digit()) {
            let token: String = first[pos..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '-')
                .collect();
            v = token;
        }
    }
    lock().rc_version_cache = Some(v.clone());
    v
}

/// 転送先（リモート:パス）の正規化・検証
fn rc_norm_remote_path(p: Option<&Value>) -> Option<String> {
    let text = match p {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    };
    let t = text.trim().trim_matches('/');
    if t.contains(['\r', '\n', '\0']) {
        return None;
    }
    let parts: Vec<&str> = t
        .split('/')
        .filter(|x| !x.is_empty() && *x != ".")
        .collect();
    if parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

#[derive(Clone)]
struct RcConfig {
    sources: Vec<String>,
    remote: String,
    remote_path: String,
    delete_extra: bool,
    watch: WatchCfg,
    last_run: Option<Value>,
}

fn rc_dest_base(cfg: &RcConfig) -> String {
    let name = cfg.remote.trim();
    let p = rc_norm_remote_path(Some(&Value::String(cfg.remote_path.clone())))
        .unwrap_or_default();
    if p.is_empty() {
        format!("{}:", name)
    } else {
        format!("{}:{}", name, p)
    }
}

fn rc_check_remote(cfg: &RcConfig) -> Option<String> {
    let name = cfg.remote.trim();
    if name.is_empty() {
        return Some("remote required".to_string());
    }
    if !rc_valid_remote_name(name) {
        return Some("remote name invalid".to_string());
    }
    if !rc_parse_remotes().iter().any(|r| r.name == name) {
        return Some(format!("remote not found: {}", name));
    }
    if rc_norm_remote_path(Some(&Value::String(cfg.remote_path.clone()))).is_none() {
        return Some("remote path invalid".to_string());
    }
    None
}

fn rc_default_config() -> RcConfig {
    RcConfig {
        sources: Vec::new(),
        remote: String::new(),
        remote_path: String::new(),
        delete_extra: false,
        watch: bk_default_watch(),
        last_run: None,
    }
}

fn rc_load() -> RcConfig {
    let mut cfg = rc_default_config();
    let saved = match fs::read_to_string(RC_FILE) {
        Ok(txt) => serde_json::from_str::<Value>(&txt).ok(),
        Err(_) => None,
    };
    if let Some(Value::Object(saved)) = saved {
        if let Some(srcs) = saved.get("sources") {
            if srcs.is_array() {
                cfg.sources = bk_norm_sources(Some(srcs));
            }
        }
        if let Some(Value::String(r)) = saved.get("remote") {
            cfg.remote = r.trim().to_string();
        }
        if let Some(Value::String(rp)) = saved.get("remotePath") {
            cfg.remote_path =
                rc_norm_remote_path(Some(&Value::String(rp.clone()))).unwrap_or_default();
        }
        if let Some(d) = saved.get("deleteExtra") {
            cfg.delete_extra = js_truthy(Some(d));
        }
        if let Some(Value::Object(watch)) = saved.get("watch") {
            let mut merged = match cfg.watch.to_value() {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            for (k, v) in watch {
                merged.insert(k.clone(), v.clone());
            }
            cfg.watch = bk_norm_watch(Some(&Value::Object(merged)));
        }
        if let Some(lr @ Value::Object(_)) = saved.get("lastRun") {
            cfg.last_run = Some(lr.clone());
        }
    }
    cfg
}

fn rc_save(cfg: &RcConfig) -> Result<(), String> {
    if let Some(parent) = Path::new(RC_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let v = json!({
        "sources": cfg.sources,
        "remote": cfg.remote,
        "remotePath": cfg.remote_path,
        "deleteExtra": cfg.delete_extra,
        "watch": cfg.watch.to_value(),
        "lastRun": cfg.last_run,
    });
    let tmp = format!("{}.tmp", RC_FILE);
    fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, RC_FILE).map_err(|e| e.to_string())?;
    chmod(Path::new(RC_FILE), 0o600);
    Ok(())
}

/// 保存時は転送先未設定を許容。実行時は for_run=true で厳密に検証する
/// （ただし原本の rcCheckRemote は保存時も remote 必須として扱う。そのまま移植）
fn rc_validate(app_cfg: &Config, cfg: &RcConfig, for_run: bool) -> Option<String> {
    for s in &cfg.sources {
        if let Some(err) = bk_check_source_dir(app_cfg, s) {
            return Some(err);
        }
    }
    if for_run && cfg.sources.is_empty() {
        return Some("source required".to_string());
    }
    if let Some(rerr) = rc_check_remote(cfg) {
        return Some(rerr);
    }
    let w = bk_norm_watch(Some(&cfg.watch.to_value()));
    if !BK_INTERVALS.contains(&w.interval_sec) {
        return Some("bad interval".to_string());
    }
    if w.mode == "time" {
        if w.times.is_empty() {
            return Some("bad time".to_string());
        }
        for t in &w.times {
            if bk_parse_time(Some(&Value::String(t.clone()))).is_none() {
                return Some("bad time".to_string());
            }
        }
        if w.days.is_empty() || w.days.iter().any(|d| !(0..=6).contains(d)) {
            return Some("bad days".to_string());
        }
    }
    None
}

struct RcJob {
    rel: String,
    dest: String,
    args: Vec<String>,
    mode: String,
}

/// 各ソースを起点に、転送先直下へ同名フォルダを作ってコピーするジョブを組む
fn rc_build_jobs(app_cfg: &Config, cfg: &RcConfig) -> Vec<RcJob> {
    let base = rc_dest_base(cfg).trim_end_matches('/').to_string();
    cfg.sources
        .iter()
        .map(|rel| {
            let src_abs = app_cfg.root_dir.join(rel).display().to_string();
            let base_name = Path::new(rel)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel.clone());
            let dest = if base.ends_with(':') {
                format!("{}{}", base, base_name)
            } else {
                format!("{}/{}", base, base_name)
            };
            let mode = if cfg.delete_extra { "sync" } else { "copy" }.to_string();
            let mut args: Vec<String> = vec![mode.clone()];
            args.extend(RC_FIXED_OPTS.iter().map(|s| s.to_string()));
            args.push("--exclude".to_string());
            args.push(RC_EXCLUDE.to_string());
            args.push(src_abs);
            args.push(dest.clone());
            RcJob {
                rel: rel.clone(),
                dest,
                args,
                mode,
            }
        })
        .collect()
}

/* ── ジョブ履歴（rcloneGUI と同じく JSON ファイルで保持） ── */

fn rc_job_path(id: &str) -> PathBuf {
    Path::new(RC_JOBS_DIR).join(format!("{}.json", id))
}

/// ISO8601 (YYYY-MM-DDTHH:MM:SS(.fff)?(Z|±HH:MM)) を epoch ミリ秒へ。
/// ジョブ履歴の createdAt（自前で書いた iso_now 形式）の解析用。
fn parse_iso_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> {
        s.get(from..from + len)?.parse::<i64>().ok()
    };
    let year = num(0, 4)?;
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    let hour = num(11, 2)?;
    let min = num(14, 2)?;
    let sec = num(17, 2)?;
    let mut idx = 19;
    let mut ms: i64 = 0;
    if b.get(idx) == Some(&b'.') {
        let mut digits = String::new();
        idx += 1;
        while let Some(c) = b.get(idx) {
            if c.is_ascii_digit() {
                digits.push(*c as char);
                idx += 1;
            } else {
                break;
            }
        }
        while digits.len() < 3 {
            digits.push('0');
        }
        ms = digits[..3].parse().ok()?;
    }
    let mut offset_min: i64 = 0;
    match b.get(idx) {
        Some(b'Z') | None => {}
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(idx + 1, 2)?;
            let om = num(idx + 4, 2).unwrap_or(0);
            offset_min = oh * 60 + om;
            if *sign == b'-' {
                offset_min = -offset_min;
            }
        }
        _ => return None,
    }
    // days-from-civil (Howard Hinnant)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((((days * 24 + hour) * 60 + min - offset_min) * 60 + sec) * 1000 + ms)
}

fn rc_cleanup_jobs() {
    let entries = match fs::read_dir(RC_JOBS_DIR) {
        Ok(e) => e,
        Err(_) => return,
    };
    let cutoff = now_ms() - RC_JOB_RETENTION_DAYS * 24 * 60 * 60 * 1000;
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let path = ent.path();
        if let Ok(txt) = fs::read_to_string(&path) {
            if let Ok(job) = serde_json::from_str::<Value>(&txt) {
                let created = job
                    .get("createdAt")
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso_ms);
                if let Some(created) = created {
                    if created < cutoff {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

fn rc_list_jobs() -> Vec<Value> {
    rc_ensure_dirs();
    rc_cleanup_jobs();
    let entries = match fs::read_dir(RC_JOBS_DIR) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut jobs: Vec<Value> = Vec::new();
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        if let Ok(txt) = fs::read_to_string(ent.path()) {
            if let Ok(job) = serde_json::from_str::<Value>(&txt) {
                jobs.push(job);
            }
        }
    }
    jobs.sort_by(|a, b| {
        let ta = a
            .get("createdAt")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let tb = b
            .get("createdAt")
            .and_then(|v| v.as_str())
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        tb.cmp(&ta)
    });
    jobs
}

fn rc_finish(ok: bool, exit_code: i64, log: &str, started: f64, detail: &str) -> Value {
    let last = json!({
        "ok": ok,
        "exitCode": exit_code,
        "startedAt": started,
        "finishedAt": now_ms() as f64 / 1000.0,
        "logTail": slice_tail(log, 8000),
        "detail": detail,
    });
    lock().rc_last_run = Some(last.clone());
    let mut cfg = rc_load();
    cfg.last_run = Some(last.clone());
    let _ = rc_save(&cfg);
    last
}

/// 戻り値: None = alreadyRunning、Some(lastRun)
async fn rc_run_once(app_cfg: Arc<Config>, detail: &str) -> Option<Value> {
    {
        let mut g = lock();
        if g.rc_running {
            return None;
        }
        g.rc_running = true;
    }
    let started = now_ms() as f64 / 1000.0;
    let result = async {
        if !has_cmd("rclone") {
            return rc_finish(
                false,
                -1,
                &format!(
                    "rclone not found ({} で導入してください)",
                    pkg_install_hint("rclone")
                ),
                started,
                detail,
            );
        }
        rc_ensure_dirs();
        let cfg = rc_load();
        if let Some(err) = rc_validate(&app_cfg, &cfg, true) {
            return rc_finish(
                false,
                -1,
                &format!("invalid config: {}", err),
                started,
                detail,
            );
        }
        let jobs = rc_build_jobs(&app_cfg, &cfg);
        let mut all_log = String::new();
        let mut fail = 0;
        for job in &jobs {
            let job_id = format!(
                "job_{}_{}",
                now_ms(),
                1000 + (rand_u64() % 9000)
            );
            let mut rec = json!({
                "id": job_id,
                "name": format!("/{} → {}", job.rel, job.dest),
                "source": format!("/{}", job.rel),
                "dest": job.dest,
                "mode": job.mode,
                "deleteExtra": job.mode == "sync",
                "status": "running",
                "log": "",
                "detail": if detail.is_empty() { "manual" } else { detail },
                "createdAt": iso_now(),
            });
            let _ = fs::write(
                rc_job_path(&job_id),
                serde_json::to_string_pretty(&rec).unwrap_or_default(),
            );
            all_log.push_str(&format!("$ rclone {}\n", job.args.join(" ")));
            let (code, log) = run_spawn(
                "rclone",
                &job.args,
                &rc_rclone_env(),
                80000,
                6 * 3600 * 1000,
            )
            .await;
            all_log.push_str(&log);
            all_log.push('\n');
            if let Value::Object(ref mut m) = rec {
                m.insert(
                    "status".to_string(),
                    json!(if code == 0 { "completed" } else { "failed" }),
                );
                m.insert("completedAt".to_string(), json!(iso_now()));
                m.insert("exitCode".to_string(), json!(code));
                m.insert("log".to_string(), json!(slice_tail(&log, 20000)));
            }
            let _ = fs::write(
                rc_job_path(&job_id),
                serde_json::to_string_pretty(&rec).unwrap_or_default(),
            );
            if code != 0 {
                fail += 1;
            }
        }
        rc_finish(
            fail == 0,
            if fail == 0 { 0 } else { 1 },
            if all_log.is_empty() {
                "(no output)"
            } else {
                &all_log
            },
            started,
            detail,
        )
    }
    .await;
    lock().rc_running = false;
    Some(result)
}

/// 戻り値: true = started、false = alreadyRunning
fn rc_run_async(app_cfg: Arc<Config>, detail: &str) -> bool {
    if lock().rc_running {
        return false;
    }
    let detail = detail.to_string();
    tokio::spawn(async move {
        let _ = rc_run_once(app_cfg, &detail).await;
    });
    true
}

async fn rc_status() -> Value {
    let cfg = rc_load();
    let (running, watching, last_run_mem) = {
        let g = lock();
        (g.rc_running, g.rc_watch.is_some(), g.rc_last_run.clone())
    };
    json!({
        "rcloneAvailable": has_cmd("rclone"),
        "rcloneVersion": rc_version_text().await,
        "running": running,
        "watching": watching,
        "watch": cfg.watch.to_value(),
        "sources": cfg.sources,
        "remote": cfg.remote,
        "remotePath": cfg.remote_path,
        "deleteExtra": cfg.delete_extra,
        "dest": if cfg.remote.is_empty() { String::new() } else { rc_dest_base(&cfg) },
        "remotes": rc_parse_remotes().iter().map(|r| json!({ "name": r.name, "type": r.type_ })).collect::<Vec<_>>(),
        "fixedOptions": RC_FIXED_OPTS,
        "exclude": RC_EXCLUDE,
        "intervals": BK_INTERVALS,
        "lastRun": last_run_mem.or(cfg.last_run),
    })
}

fn rc_current_watch() -> WatchCfg {
    bk_norm_watch(Some(&rc_load().watch.to_value()))
}

fn rc_time_tick(app_cfg: Arc<Config>) {
    if lock().rc_running {
        return;
    }
    let w = rc_current_watch();
    if !w.enabled || w.mode != "time" {
        return;
    }
    let (hm, wday, key) = bk_now_hm();
    if !bk_time_matches(&hm, wday, &w.times, &w.days) {
        return;
    }
    {
        let mut g = lock();
        if g.rc_last_fired_minute.as_deref() == Some(key.as_str()) {
            return;
        }
        g.rc_last_fired_minute = Some(key.clone());
    }
    eprintln!(
        "rclone watch-time matched {} -> starting transfer",
        key
    );
    tokio::spawn(async move {
        let _ = rc_run_once(app_cfg, "watch-time").await;
    });
}

fn rc_set_watch(app_cfg: Arc<Config>, enabled: bool) -> bool {
    {
        let mut g = lock();
        if let Some(handle) = g.rc_watch.take() {
            handle.abort();
        }
    }
    if enabled {
        let w = rc_current_watch();
        if w.mode == "time" {
            eprintln!(
                "rclone watch-time started: times={} days={}",
                w.times.join(","),
                w.days
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let cfg2 = app_cfg.clone();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(BK_TIME_POLL_SEC)).await;
                    rc_time_tick(cfg2.clone());
                }
            });
            lock().rc_watch = Some(handle);
            rc_time_tick(app_cfg);
        } else {
            let sec = if BK_INTERVALS.contains(&w.interval_sec) {
                w.interval_sec
            } else {
                BK_DEFAULT_INTERVAL
            };
            let handle = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(sec as u64)).await;
                    if !lock().rc_running {
                        let _ = rc_run_once(app_cfg.clone(), "watch").await;
                    }
                }
            });
            lock().rc_watch = Some(handle);
        }
    }
    lock().rc_watch.is_some()
}

fn rc_ensure_watch(app_cfg: Arc<Config>) {
    if rc_load().watch.enabled {
        rc_set_watch(app_cfg, true);
    }
}

/* ── OAuth 認証（rclone authorize。rcloneGUI と同一のトンネル方式） ── */

async fn rc_fetch_drive_id(access_token: &str) -> Option<String> {
    // トークンはヘッダでのみ渡し、ログに出さない
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(10000))
        .build()
        .ok()?;
    let resp = client
        .get("https://graph.microsoft.com/v1.0/me/drive")
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", access_token),
        )
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let info: Value = resp.json().await.ok()?;
    info.get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// rclone.conf から [name] セクションを取り除く（/\n?\[name\][^\[]*/g 相当）。
/// 戻り値: (除去後の内容, 見つかったか)
fn rc_remove_section(content: &str, name: &str) -> (String, bool) {
    let header = format!("[{}]", name);
    let mut result = content.to_string();
    let mut found = false;
    loop {
        // 行頭の [name] を探す（先頭 or \n の直後）
        let mut start: Option<usize> = None;
        if result.starts_with(&header) {
            start = Some(0);
        } else if let Some(pos) = result.find(&format!("\n{}", header)) {
            start = Some(pos);
        }
        let start = match start {
            Some(s) => s,
            None => break,
        };
        found = true;
        let section_start = if result[start..].starts_with('\n') {
            start + 1
        } else {
            start
        };
        let after_header = section_start + header.len();
        // 次の '[' までがセクション範囲
        let end = match result[after_header..].find('[') {
            Some(p) => after_header + p,
            None => result.len(),
        };
        result.replace_range(start..end, "");
    }
    // \n{3,} を \n\n に潰して trim
    let mut collapsed = String::with_capacity(result.len());
    let mut nl_run = 0usize;
    for c in result.chars() {
        if c == '\n' {
            nl_run += 1;
            if nl_run <= 2 {
                collapsed.push(c);
            }
        } else {
            nl_run = 0;
            collapsed.push(c);
        }
    }
    (collapsed.trim().to_string(), found)
}

/// 取得したトークンを rclone.conf のセクションとして書き込む
fn rc_write_token_to_config(
    remote_name: &str,
    type_: &str,
    token: &Value,
) -> Result<(), String> {
    let token_str = match token {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let content = rc_read_conf();
    let (content, _found) = rc_remove_section(&content, remote_name);
    let mut section = format!("\n[{}]\ntype = {}", remote_name, type_);
    let mut drive_id_token: Option<String> = None;
    if type_ == "drive" {
        section.push_str("\nscope = drive");
    } else if type_ == "onedrive" {
        section.push_str("\ndrive_type = personal");
        // drive_id は非同期で取得して追記する（トークンをシェルに渡さない）
        let token_obj: Option<Value> = match token {
            Value::String(s) => serde_json::from_str(s).ok(),
            other => Some(other.clone()),
        };
        if let Some(obj) = token_obj {
            if let Some(at) = obj.get("access_token").and_then(|v| v.as_str()) {
                if !at.is_empty()
                    && at.chars().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '+' | '/' | '=')
                    })
                {
                    drive_id_token = Some(at.to_string());
                }
            }
        }
    }
    section.push_str(&format!("\ntoken = {}", token_str));
    let sep = if content.trim().is_empty() { "" } else { "\n" };
    rc_write_conf(&format!("{}{}{}", content.trim(), sep, section))?;
    if let Some(access_token) = drive_id_token {
        let remote_name = remote_name.to_string();
        tokio::spawn(async move {
            if let Some(drive_id) = rc_fetch_drive_id(&access_token).await {
                if drive_id.is_empty()
                    || !drive_id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '!' | '.' | '_' | '-'))
                {
                    return;
                }
                let cur = rc_read_conf();
                if cur.contains(&format!("drive_id = {}", drive_id)) {
                    return;
                }
                // [name] セクション内の "\ntoken = " の直前に drive_id を挿入
                let header = format!("[{}]", remote_name);
                if let Some(hpos) = cur.find(&header) {
                    let after = &cur[hpos..];
                    // セクション範囲は次の '[' まで
                    let section_end = after[header.len()..]
                        .find('[')
                        .map(|p| hpos + header.len() + p)
                        .unwrap_or(cur.len());
                    if let Some(tpos) = cur[hpos..section_end].find("\ntoken = ") {
                        let insert_at = hpos + tpos;
                        let mut next = cur.clone();
                        next.insert_str(insert_at, &format!("\ndrive_id = {}", drive_id));
                        let _ = fs::write(RC_CONF_PATH, next);
                    }
                }
            }
        });
    }
    Ok(())
}

struct RcShResult {
    ok: bool,
    data: String,
    #[allow(dead_code)]
    error: String,
}

async fn rc_sh(cmd: &str, args: &[String], timeout_ms: u64) -> RcShResult {
    match exec_env(cmd, args, &[], None, timeout_ms).await {
        Ok(r) => RcShResult {
            ok: true,
            data: r.stdout.trim().to_string(),
            error: String::new(),
        },
        Err(e) => RcShResult {
            ok: false,
            data: String::new(),
            error: format!("{}{}", e.stderr, e.message).trim().to_string(),
        },
    }
}

/// rclone authorize のリダイレクトは 127.0.0.1:53682 に来るため、
/// ブラウザから SSH トンネルを張れるよう root のパスワード認証を一時的に有効化する
async fn rc_setup_ssh() -> Value {
    let pw = format!("selfex{}", 100000 + (rand_u64() % 900000));
    // 原本は echo "root:pw" | chpasswd。パスワードをプロセス引数に載せないよう
    // chpasswd の標準入力で渡す（動作は同じ）。
    let _ = exec_env(
        "chpasswd",
        &[],
        &[],
        Some(format!("root:{}\n", pw)),
        10000,
    )
    .await;
    let conf = "/etc/ssh/sshd_config.d/60-cloudimg-settings.conf";
    let script = format!(
        "if [ -f {conf} ]; then sed -i 's/^#*PasswordAuthentication.*/PasswordAuthentication yes/' {conf}; grep -q '^KbdInteractiveAuthentication yes$' {conf} || echo 'KbdInteractiveAuthentication yes' >> {conf}; grep -q '^PermitRootLogin yes$' {conf} || echo 'PermitRootLogin yes' >> {conf}; fi",
        conf = conf
    );
    rc_sh("bash", &["-c".to_string(), script], 8000).await;
    rc_sh(
        "bash",
        &[
            "-c".to_string(),
            "systemctl restart sshd 2>/dev/null || systemctl restart ssh".to_string(),
        ],
        15000,
    )
    .await;
    let h = rc_sh(
        "bash",
        &[
            "-c".to_string(),
            "hostname -I | awk '{print $1}'".to_string(),
        ],
        5000,
    )
    .await;
    json!({
        "success": true,
        "password": pw,
        "hostname": if h.ok { h.data } else { String::new() },
    })
}

async fn rc_teardown_ssh() -> Value {
    let conf = "/etc/ssh/sshd_config.d/60-cloudimg-settings.conf";
    rc_sh(
        "bash",
        &[
            "-c".to_string(),
            "passwd -d root 2>/dev/null; true".to_string(),
        ],
        5000,
    )
    .await;
    let script = format!(
        "if [ -f {conf} ]; then sed -i 's/^PasswordAuthentication yes/PasswordAuthentication no/' {conf}; sed -i '/^KbdInteractiveAuthentication yes$/d' {conf}; fi",
        conf = conf
    );
    rc_sh("bash", &["-c".to_string(), script], 8000).await;
    rc_sh(
        "bash",
        &[
            "-c".to_string(),
            "systemctl restart sshd 2>/dev/null || systemctl restart ssh".to_string(),
        ],
        15000,
    )
    .await;
    json!({ "success": true })
}

/* ── rclone 設定 API ── */

async fn rclone_config_get(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let mut v = rc_status().await;
    if let Value::Object(ref mut m) = v {
        let mut out = Map::new();
        out.insert("success".to_string(), json!(true));
        for (k, val) in m.iter() {
            out.insert(k.clone(), val.clone());
        }
        v = Value::Object(out);
    }
    json_resp(v)
}

async fn rclone_config_post(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let mut cfg = rc_load();
    if let Some(v) = body.get("sources") {
        cfg.sources = bk_norm_sources(Some(v));
    }
    if let Some(Value::String(r)) = body.get("remote") {
        cfg.remote = r.trim().to_string();
    }
    if let Some(v) = body.get("remotePath") {
        match rc_norm_remote_path(Some(v)) {
            Some(p) => cfg.remote_path = p,
            None => return send_err(400, "転送先パスが不正です"),
        }
    }
    if let Some(v) = body.get("deleteExtra") {
        cfg.delete_extra = js_truthy(Some(v));
    }
    if let Some(Value::Object(w)) = body.get("watch") {
        // バックアップパネルと同じ挙動: スケジュールが更新されたら自動で監視ON
        cfg.watch = merge_watch(&cfg.watch, w);
    }
    if let Some(err) = rc_validate(&st.cfg, &cfg, false) {
        return send_err(400, err);
    }
    if let Err(m) = rc_save(&cfg) {
        return send_err(500, m);
    }
    rc_set_watch(st.cfg.clone(), cfg.watch.enabled);
    json_resp(json!({ "success": true, "watching": cfg.watch.enabled }))
}

async fn rclone_sources_add(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let rel = js_str(body.get("path")).trim().trim_matches('/').to_string();
    if rel.is_empty() {
        return send_err(400, "フォルダを指定してください");
    }
    if let Some(err) = bk_check_source_dir(&st.cfg, &rel) {
        return send_err(400, err);
    }
    let mut cfg = rc_load();
    let mut list: Vec<Value> = cfg.sources.iter().map(|s| json!(s)).collect();
    list.push(json!(rel));
    cfg.sources = bk_norm_sources(Some(&Value::Array(list)));
    if let Err(m) = rc_save(&cfg) {
        return send_err(500, m);
    }
    json_resp(json!({ "success": true, "sources": cfg.sources }))
}

async fn rclone_sources_remove(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let rel = js_str(body.get("path")).trim().trim_matches('/').to_string();
    let mut cfg = rc_load();
    cfg.sources.retain(|s| s != &rel);
    if let Err(m) = rc_save(&cfg) {
        return send_err(500, m);
    }
    json_resp(json!({ "success": true, "sources": cfg.sources }))
}

async fn rclone_run(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    if !rc_run_async(st.cfg.clone(), "manual") {
        return send_err(409, "rclone 転送がすでに実行中です");
    }
    json_resp(json!({ "success": true, "started": true }))
}

async fn rclone_status(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    let mut v = rc_status().await;
    if let Value::Object(ref mut m) = v {
        let mut out = Map::new();
        out.insert("success".to_string(), json!(true));
        for (k, val) in m.iter() {
            out.insert(k.clone(), val.clone());
        }
        v = Value::Object(out);
    }
    json_resp(v)
}

async fn rclone_watch(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let enabled = js_truthy(body.get("enabled"));
    let mut cfg = rc_load();
    cfg.watch.enabled = enabled;
    if let Err(m) = rc_save(&cfg) {
        return send_err(500, m);
    }
    let watching = rc_set_watch(st.cfg.clone(), enabled);
    json_resp(json!({ "success": true, "watching": watching }))
}

/* ── リモート（クラウドアカウント）API ── */

async fn rclone_remotes_get(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    json_resp(json!({
        "success": true,
        "remotes": rc_parse_remotes().iter().map(|r| json!({ "name": r.name, "type": r.type_ })).collect::<Vec<_>>(),
    }))
}

async fn rclone_remotes_post(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let name = js_str(body.get("name")).trim().to_string();
    let type_ = js_str(body.get("type")).trim().to_string();
    if name.is_empty() || type_.is_empty() {
        return send_err(400, "名前とタイプは必須です");
    }
    if !rc_valid_remote_name(&name) {
        return send_err(
            400,
            "名前は英数字、ハイフン、アンダースコアのみ使用できます",
        );
    }
    if !RC_REMOTE_TYPES.contains(&type_.as_str()) {
        return send_err(400, "サポートされていないタイプです");
    }
    if rc_parse_remotes().iter().any(|r| r.name == name) {
        return send_err(400, format!("「{}」は既に存在します", name));
    }
    let cur = rc_read_conf();
    let content = if cur.trim().is_empty() {
        format!("[{}]\ntype = {}", name, type_)
    } else {
        format!("{}\n[{}]\ntype = {}", cur.trim(), name, type_)
    };
    if let Err(m) = rc_write_conf(&content) {
        return send_err(500, m);
    }
    json_resp(json!({ "success": true, "name": name, "type": type_ }))
}

async fn rclone_remotes_delete(
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    set_cfg(st.cfg.clone());
    if !rc_valid_remote_name(&name) {
        return send_err(400, "名前が不正です");
    }
    let content = rc_read_conf();
    let (content, found) = rc_remove_section(&content, &name);
    if !found {
        return send_err(404, format!("「{}」が見つかりません", name));
    }
    if let Err(m) = rc_write_conf(&content) {
        return send_err(500, m);
    }
    // 削除したリモートを転送先にしていた場合は設定もクリアする
    let mut cfg = rc_load();
    if cfg.remote == name {
        cfg.remote = String::new();
        let _ = rc_save(&cfg);
    }
    json_resp(json!({ "success": true }))
}

async fn rclone_remotes_test(
    State(st): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    set_cfg(st.cfg.clone());
    if !rc_valid_remote_name(&name) {
        return send_err(400, "名前が不正です");
    }
    let result = rc_rclone_sync(
        &[
            "lsf".to_string(),
            format!("{}:", name),
            "--max-depth".to_string(),
            "1".to_string(),
            "--dirs-only".to_string(),
        ],
        0,
    )
    .await;
    if result.ok {
        let folders: Vec<String> = if result.data.is_empty() {
            Vec::new()
        } else {
            result
                .data
                .split('\n')
                .filter(|l| !l.is_empty())
                .map(|l| l.strip_suffix('/').unwrap_or(l).to_string())
                .collect()
        };
        json_resp(json!({ "success": true, "folders": folders }))
    } else {
        json_resp(json!({ "success": false, "error": result.error }))
    }
}

async fn rclone_target_check(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    if !has_cmd("rclone") {
        return json_resp(json!({
            "success": false,
            "error": format!("rclone が見つかりません ({})", pkg_install_hint("rclone")),
        }));
    }
    let body = body_obj(&body);
    let cfg = rc_load();
    let name = match body.get("remote") {
        Some(Value::String(r)) if !r.trim().is_empty() => r.trim().to_string(),
        _ => cfg.remote.clone(),
    };
    // 原本: ('remotePath' in body) ? body.remotePath : cfg.remotePath
    let rp = if body.contains_key("remotePath") {
        rc_norm_remote_path(body.get("remotePath"))
    } else {
        rc_norm_remote_path(Some(&Value::String(cfg.remote_path.clone())))
    };
    if name.is_empty() {
        return json_resp(json!({
            "success": false,
            "error": "転送先のリモートを選択してください",
        }));
    }
    if !rc_valid_remote_name(&name) {
        return json_resp(json!({ "success": false, "error": "リモート名が不正です" }));
    }
    if !rc_parse_remotes().iter().any(|r| r.name == name) {
        return json_resp(json!({
            "success": false,
            "error": format!("リモートが見つかりません: {}", name),
        }));
    }
    let rp = match rp {
        Some(p) => p,
        None => {
            return json_resp(json!({
                "success": false,
                "error": "転送先パスが不正です",
            }))
        }
    };
    let dest = if rp.is_empty() {
        format!("{}:", name)
    } else {
        format!("{}:{}", name, rp)
    };
    let mk = rc_rclone_sync(&["mkdir".to_string(), dest.clone()], 0).await;
    if !mk.ok {
        return json_resp(json!({
            "success": false,
            "error": format!("転送先を確認できません: {}", mk.error),
        }));
    }
    let ls = rc_rclone_sync(
        &[
            "lsf".to_string(),
            dest.clone(),
            "--max-depth".to_string(),
            "1".to_string(),
            "--dirs-only".to_string(),
        ],
        0,
    )
    .await;
    if !ls.ok {
        return json_resp(json!({
            "success": false,
            "error": format!("転送先を確認できません: {}", ls.error),
        }));
    }
    json_resp(json!({
        "success": true,
        "message": format!("転送先OK: {}", dest),
        "dest": dest,
    }))
}

/* ── OAuth 認証 API（rclone authorize。rcloneGUI と同一フロー） ── */

fn extract_auth_url(text: &str) -> Option<String> {
    // /(https?:\/\/[^\s"']+\/auth\?state=[^\s"'])/
    let mut search_from = 0usize;
    loop {
        let rest = &text[search_from..];
        let http_pos = rest.find("http://").map(|p| (p, 7));
        let https_pos = rest.find("https://").map(|p| (p, 8));
        let (pos, _len) = match (http_pos, https_pos) {
            (Some(a), Some(b)) => {
                if a.0 <= b.0 {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        let start = search_from + pos;
        let token: String = text[start..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect();
        if token.contains("/auth?state=") {
            let url = token
                .strip_suffix('"')
                .or_else(|| token.strip_suffix('\''))
                .unwrap_or(&token)
                .to_string();
            return Some(url);
        }
        search_from = start + 4;
        if search_from >= text.len() {
            return None;
        }
    }
}

async fn rclone_auth_start(State(st): State<AppState>, body: Bytes) -> Response {
    set_cfg(st.cfg.clone());
    let body = body_obj(&body);
    let type_ = js_str(body.get("type")).trim().to_string();
    let remote_name = js_str(body.get("remoteName")).trim().to_string();
    if !RC_REMOTE_TYPES.contains(&type_.as_str()) {
        return send_err(400, "サポートされていないタイプです");
    }
    if !remote_name.is_empty() && !rc_valid_remote_name(&remote_name) {
        return send_err(400, "リモート名が不正です");
    }
    if !has_cmd("rclone") {
        return send_err(
            400,
            format!("rclone が見つかりません ({})", pkg_install_hint("rclone")),
        );
    }

    // 前回の rclone authorize が残っていれば片付ける。
    // 自分で起動した分は確実に、取りこぼしは先頭が rclone のものだけに絞って掃除する
    // （広いパターンだと無関係なプロセスまで巻き込むため）
    let pids: Vec<u32> = {
        let mut g = lock();
        std::mem::take(&mut g.rc_auth_pids)
    };
    for pid in pids {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    // 取りこぼし対策の pkill は、直後に起動する authorize を巻き込まないよう同期で完了させる
    let _ = std::process::Command::new("pkill")
        .args(["-9", "-f", "^[/a-zA-Z0-9._-]*rclone authorize"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let session_id = format!("auth_{}", now_ms());
    let mut command = tokio::process::Command::new("rclone");
    command
        .args(["authorize", &type_, "--auth-no-open-browser"])
        .env("RCLONE_CONFIG", RC_CONF_PATH)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(false);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return send_err(500, e.to_string()),
    };
    let pid = child.id();
    {
        let mut g = lock();
        if let Some(pid) = pid {
            g.rc_auth_pids.push(pid);
        }
        g.rc_auth_sessions.insert(
            session_id.clone(),
            AuthSession {
                type_: type_.clone(),
                remote_name: remote_name.clone(),
                token: None,
                done: false,
                auth_url: String::new(),
                success: false,
                write_error: None,
            },
        );
    }

    // stderr から authUrl を拾う
    if let Some(mut stderr) = child.stderr.take() {
        let sid = session_id.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut acc = String::new();
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if let Some(url) = extract_auth_url(&acc) {
                            let mut g = lock();
                            if let Some(session) = g.rc_auth_sessions.get_mut(&sid) {
                                if session.auth_url.is_empty() {
                                    session.auth_url = url;
                                }
                            }
                            break;
                        }
                        if acc.len() > 65536 {
                            acc = slice_tail(&acc, 32768);
                        }
                    }
                }
            }
        });
    }
    // stdout はトークン JSON を含むため保持する（ログには出さない）
    let stdout_handle = child.stdout.take().map(|mut stdout| {
        tokio::spawn(async move {
            let mut acc = String::new();
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
                }
            }
            acc
        })
    });

    let sid = session_id.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        let code = status
            .ok()
            .and_then(|s| s.code())
            .map(|c| c.to_string())
            .unwrap_or_else(|| "null".to_string());
        let raw = match stdout_handle {
            Some(h) => h.await.unwrap_or_default(),
            None => String::new(),
        };
        eprintln!("[rclone auth {}] authorize closed code={}", sid, code);
        // rclone authorize は "Paste the following..." の後に JSON を出力する
        let mut token: Option<Value> = None;
        let trimmed = raw.trim();
        if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
            if end > start {
                token = serde_json::from_str::<Value>(&trimmed[start..=end]).ok();
            }
        }
        let (type_, remote_name, has_token) = {
            let mut g = lock();
            if let Some(pid) = pid {
                g.rc_auth_pids.retain(|p| *p != pid);
            }
            match g.rc_auth_sessions.get_mut(&sid) {
                Some(session) => {
                    session.token = token.clone();
                    session.done = true;
                    (
                        session.type_.clone(),
                        session.remote_name.clone(),
                        token.is_some(),
                    )
                }
                None => (String::new(), String::new(), false),
            }
        };
        if has_token {
            let name = if remote_name.is_empty() {
                format!("remote_{}", now_ms())
            } else {
                remote_name
            };
            let write_result =
                rc_write_token_to_config(&name, &type_, token.as_ref().unwrap());
            {
                let mut g = lock();
                if let Some(session) = g.rc_auth_sessions.get_mut(&sid) {
                    match write_result {
                        Ok(()) => session.success = true,
                        Err(m) => session.write_error = Some(m),
                    }
                }
            }
            // ポーリング側が成功を確実に取得できるよう、少し保持してから破棄する
            let sid2 = sid.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60000)).await;
                lock().rc_auth_sessions.remove(&sid2);
            });
        }
    });

    // 認証タイムアウトでセッションとプロセスを破棄する
    let sid = session_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(RC_AUTH_TIMEOUT_MS)).await;
        let existed = {
            let mut g = lock();
            g.rc_auth_sessions.remove(&sid).is_some()
        };
        if existed {
            if let Some(pid) = pid {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
    });

    json_resp(json!({
        "success": true,
        "sessionId": session_id,
        "authUrl": Value::Null,
    }))
}

async fn rclone_auth_poll(
    State(st): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    set_cfg(st.cfg.clone());
    let session = lock().rc_auth_sessions.get(&session_id).cloned();
    match session {
        None => json_resp(json!({
            "success": true,
            "done": true,
            "authOk": false,
            "error": "セッションが見つかりません",
        })),
        Some(session) => {
            if session.success || (session.done && session.token.is_some()) {
                json_resp(json!({ "success": true, "done": true, "authOk": true }))
            } else if session.done && session.token.is_none() {
                json_resp(json!({
                    "success": true,
                    "done": true,
                    "authOk": false,
                    "error": session.write_error.unwrap_or_else(|| "トークン取得に失敗しました".to_string()),
                }))
            } else {
                json_resp(json!({
                    "success": true,
                    "done": false,
                    "authOk": false,
                    "authUrl": if session.auth_url.is_empty() { Value::Null } else { json!(session.auth_url) },
                }))
            }
        }
    }
}

/// rcloneGUI と同じ一時SSH（OAuth リダイレクト用トンネル）
async fn rclone_ssh_setup(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    json_resp(rc_setup_ssh().await)
}

async fn rclone_ssh_teardown(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    json_resp(rc_teardown_ssh().await)
}

/* ── ジョブ履歴 API ── */

async fn rclone_jobs_get(State(st): State<AppState>) -> Response {
    set_cfg(st.cfg.clone());
    json_resp(json!({ "success": true, "jobs": rc_list_jobs() }))
}

async fn rclone_jobs_delete(
    State(st): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    set_cfg(st.cfg.clone());
    if !rc_valid_job_id(&id) {
        return send_err(400, "ジョブIDが不正です");
    }
    let f = rc_job_path(&id);
    if !f.exists() {
        return send_err(404, "ジョブが見つかりません");
    }
    match fs::remove_file(&f) {
        Ok(()) => json_resp(json!({ "success": true })),
        Err(e) => send_err(500, e.to_string()),
    }
}

/* ── 起動時処理・ルート ── */

/// 起動時の bkLastRun / rcLastRun 復元、rcEnsureDirs、bkEnsureWatch / rcEnsureWatch の開始。
/// （原本3929行付近と4077-4078行相当。タイマーは tokio::spawn）
pub fn boot(cfg: Arc<Config>) {
    set_cfg(cfg.clone());
    // 起動時に前回の実行結果をメモリへ1回だけ復元する（bkLoad は副作用なしのためここで行う）
    lock().bk_last_run = bk_load().last_run;
    // rclone も同様に復元し、設定ディレクトリを用意する
    lock().rc_last_run = rc_load().last_run;
    rc_ensure_dirs();
    if tokio::runtime::Handle::try_current().is_ok() {
        bk_ensure_watch(cfg.clone());
        rc_ensure_watch(cfg);
    }
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/samba/folders", get(samba_folders))
        .route("/api/samba/status", get(samba_status))
        .route("/api/samba/install", get(samba_install))
        .route("/api/samba/start", post(samba_start))
        .route("/api/samba/stop", post(samba_stop))
        .route("/api/samba/autostart", post(samba_autostart))
        .route(
            "/api/backup/config",
            get(backup_config_get).post(backup_config_post),
        )
        .route("/api/backup/sources/add", post(backup_sources_add))
        .route("/api/backup/sources/remove", post(backup_sources_remove))
        .route("/api/backup/run", post(backup_run))
        .route("/api/backup/status", get(backup_status))
        .route("/api/backup/watch", post(backup_watch))
        .route("/api/backup/ssh-test", post(backup_ssh_test))
        .route(
            "/api/backup/ssh-knownhost/reset",
            post(backup_ssh_knownhost_reset),
        )
        .route("/api/backup/sshpass/install", post(backup_sshpass_install))
        .route("/api/backup/target-check", post(backup_target_check))
        .route(
            "/api/rclone/config",
            get(rclone_config_get).post(rclone_config_post),
        )
        .route("/api/rclone/sources/add", post(rclone_sources_add))
        .route("/api/rclone/sources/remove", post(rclone_sources_remove))
        .route("/api/rclone/run", post(rclone_run))
        .route("/api/rclone/status", get(rclone_status))
        .route("/api/rclone/watch", post(rclone_watch))
        .route(
            "/api/rclone/remotes",
            get(rclone_remotes_get).post(rclone_remotes_post),
        )
        .route("/api/rclone/remotes/{name}", delete(rclone_remotes_delete))
        .route("/api/rclone/remotes/{name}/test", post(rclone_remotes_test))
        .route("/api/rclone/target-check", post(rclone_target_check))
        .route("/api/rclone/auth/start", post(rclone_auth_start))
        .route(
            "/api/rclone/auth/poll/{session_id}",
            get(rclone_auth_poll),
        )
        .route("/api/rclone/ssh/setup", post(rclone_ssh_setup))
        .route("/api/rclone/ssh/teardown", post(rclone_ssh_teardown))
        .route("/api/rclone/jobs", get(rclone_jobs_get))
        .route("/api/rclone/jobs/{id}", delete(rclone_jobs_delete))
}
