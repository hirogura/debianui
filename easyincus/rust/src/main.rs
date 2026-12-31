//! EasyIncus サーバー Rust版。Node版 server.js と API・環境変数・保存形式互換。
//! フロント (public/) は外置きで、ディスク上のファイルをそのまま配信する。
mod terminal;

use axum::{
    body::Body,
    extract::{Query, State, WebSocketUpgrade},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

type Err = String;
type Res<T> = Result<T, Err>;

// ---------- 設定 ----------
#[derive(Clone)]
struct Config {
    port: u16,
    host: String,
    app_dir: PathBuf,
    #[allow(dead_code)]
    workspace: PathBuf,
    pool_dir: PathBuf,
    data_dir: PathBuf,
    ctn_data_dir: PathBuf,
    container_data_dir: String,
    container_ctn_data_dir: String,
}

fn primary_home() -> PathBuf {
    if let Ok(out) = std::process::Command::new("getent")
        .args(["passwd", "1000"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(home) = text.trim().split(':').nth(5) {
            if !home.is_empty() {
                return PathBuf::from(home);
            }
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".to_string()))
}

fn resolve_app_dir() -> PathBuf {
    if let Ok(d) = std::env::var("EASYINCUS_DIR") {
        return PathBuf::from(d);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()));
    if let Some(d) = &exe_dir {
        if d.join("public").is_dir() {
            return d.clone();
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("public").is_dir() {
            return cwd;
        }
    }
    exe_dir.unwrap_or_else(|| PathBuf::from("."))
}

impl Config {
    fn load() -> Self {
        let workspace = std::env::var("CACHY_WORKSPACE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| primary_home().join("workspace"));
        let pool_dir = std::env::var("INCUS_POOL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| workspace.join("easyincus").join("incus-pool"));
        let data_dir = std::env::var("LXD_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| workspace.join("lxd-data"));
        // 過去資産のため共有フォルダは lxd-data と ctndata の両方を使う。
        let ctn_data_dir = std::env::var("CTN_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| workspace.join("ctndata"));
        let container_data_dir = std::env::var("LXD_CONTAINER_DATA_DIR")
            .unwrap_or_else(|_| data_dir.to_string_lossy().into_owned());
        let container_ctn_data_dir = std::env::var("CTN_CONTAINER_DATA_DIR")
            .unwrap_or_else(|_| ctn_data_dir.to_string_lossy().into_owned());
        Config {
            port: std::env::var("PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3329),
            host: std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string()),
            app_dir: resolve_app_dir(),
            workspace,
            pool_dir,
            data_dir,
            ctn_data_dir,
            container_data_dir,
            container_ctn_data_dir,
        }
    }
    fn active_pool_dir(&self) -> PathBuf {
        if self.pool_dir.exists() {
            self.pool_dir.clone()
        } else {
            PathBuf::from("/opt/lxd-pool")
        }
    }
    fn active_data_dir(&self) -> PathBuf {
        if self.data_dir.exists() {
            self.data_dir.clone()
        } else {
            PathBuf::from("/opt/lxd-data")
        }
    }
    fn active_ctn_data_dir(&self) -> PathBuf {
        if self.ctn_data_dir.exists() {
            self.ctn_data_dir.clone()
        } else {
            PathBuf::from("/opt/ctndata")
        }
    }
    fn apps_file(&self) -> PathBuf {
        self.app_dir.join("apps.json")
    }
    fn dtv_state_file(&self) -> PathBuf {
        self.app_dir.join("dtv.json")
    }
}

// ---------- 状態 ----------
#[derive(Clone)]
struct AppState {
    cfg: Arc<Config>,
    terminals: terminal::Terminals,
    prompt_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    cached_images: Arc<Mutex<Option<Vec<Value>>>>,
}

// ---------- コマンド実行 ----------
/// ログ送信先。SSE の log イベントへ message 文字列を流す。
type LogTx = mpsc::UnboundedSender<String>;

fn log_line(tx: &Option<LogTx>, msg: impl Into<String>) {
    if let Some(tx) = tx {
        let _ = tx.send(msg.into());
    }
}

/// チャンクを改行区切りで log へ流す (Node版 streamToLog 相当)。
struct LineLogger {
    buf: String,
    prefix: String,
    tx: Option<LogTx>,
}
impl LineLogger {
    fn new(tx: Option<LogTx>, prefix: &str) -> Self {
        LineLogger {
            buf: String::new(),
            prefix: prefix.to_string(),
            tx,
        }
    }
    fn feed(&mut self, chunk: &str) {
        self.buf.push_str(chunk);
        while let Some(idx) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=idx).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if !line.trim().is_empty() {
                log_line(&self.tx, format!("{}{}", self.prefix, line));
            }
        }
    }
}

struct RunOut {
    stdout: String,
}

/// Node版 run() 相当。失敗時は stderr (無ければ終了コード) をエラーにする。
async fn run(
    cmd: &str,
    args: &[&str],
    timeout_ms: u64,
    on_data: Option<mpsc::UnboundedSender<String>>,
    env: Option<&HashMap<String, String>>,
) -> Res<RunOut> {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(env) = env {
        for (k, v) in env {
            command.env(k, v);
        }
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<(bool, String)>();
    let tx1 = chunk_tx.clone();
    let out_task = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match out_pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx1.send((true, String::from_utf8_lossy(&buf[..n]).into_owned()));
                }
            }
        }
    });
    let err_task = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match err_pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = chunk_tx.send((false, String::from_utf8_lossy(&buf[..n]).into_owned()));
                }
            }
        }
    });
    let collect = async {
        let mut stdout = String::new();
        let mut stderr = String::new();
        while let Some((is_out, chunk)) = chunk_rx.recv().await {
            if let Some(tx) = &on_data {
                let _ = tx.send(chunk.clone());
            }
            if is_out {
                stdout.push_str(&chunk);
            } else {
                stderr.push_str(&chunk);
            }
        }
        (stdout, stderr)
    };
    let result = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let (stdout, stderr) = collect.await;
        let status = child.wait().await.map_err(|e| e.to_string())?;
        Ok::<_, Err>((stdout, stderr, status))
    })
    .await;
    out_task.abort();
    err_task.abort();
    match result {
        Err(_) => {
            let _ = child.kill().await;
            Err("Command timed out".to_string())
        }
        Ok(Err(e)) => Err(e),
        Ok(Ok((stdout, stderr, status))) => {
            if status.success() {
                Ok(RunOut {
                    stdout: stdout.trim().to_string(),
                })
            } else {
                let msg = stderr.trim().to_string();
                Err(if msg.is_empty() {
                    format!(
                        "Command failed with exit code {}",
                        status.code().unwrap_or(-1)
                    )
                } else {
                    msg
                })
            }
        }
    }
}

/// run() + 出力を1行ずつ log へ流す。
async fn run_logged(
    cmd: &str,
    args: &[&str],
    timeout_ms: u64,
    log: &Option<LogTx>,
    prefix: &str,
    env: Option<&HashMap<String, String>>,
) -> Res<RunOut> {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let mut logger = LineLogger::new(log.clone(), prefix);
    let log_task = tokio::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            logger.feed(&chunk);
        }
    });
    let result = run(cmd, args, timeout_ms, Some(tx), env).await;
    let _ = log_task.await;
    result
}

async fn incus(args: &[&str]) -> Res<RunOut> {
    run("incus", args, 120000, None, None).await
}

async fn incus_api(method: &str, api_path: &str, body: Option<&Value>) -> Res<Value> {
    let mut args: Vec<String> = vec![
        "query".into(),
        "--wait".into(),
        "-X".into(),
        method.into(),
    ];
    if let Some(b) = body {
        args.push("--data".into());
        args.push(b.to_string());
    }
    args.push(api_path.to_string());
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let out = run("incus", &arg_refs, 120000, None, None).await?;
    if out.stdout.is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&out.stdout).map_err(|e| e.to_string())
    }
}

async fn incus_get_instance(name: &str) -> Res<Value> {
    let path = format!("/1.0/instances/{}?recursion=1", name);
    let out = run(
        "incus",
        &["query", "--wait", "--raw", &path],
        120000,
        None,
        None,
    )
    .await?;
    let data: Value = serde_json::from_str(&out.stdout).map_err(|e| e.to_string())?;
    Ok(data.get("metadata").cloned().unwrap_or(data))
}

async fn incus_update_instance(name: &str, update_fields: Map<String, Value>) -> Res<()> {
    let inst = incus_get_instance(name).await?;
    let mut payload = Map::new();
    payload.insert(
        "devices".into(),
        inst.get("devices").cloned().unwrap_or(json!({})),
    );
    payload.insert(
        "config".into(),
        inst.get("config").cloned().unwrap_or(json!({})),
    );
    payload.insert(
        "profiles".into(),
        inst.get("profiles").cloned().unwrap_or(json!(["default"])),
    );
    payload.insert(
        "description".into(),
        inst.get("description").cloned().unwrap_or(json!("")),
    );
    payload.insert(
        "ephemeral".into(),
        inst.get("ephemeral").cloned().unwrap_or(json!(false)),
    );
    payload.insert(
        "stateful".into(),
        inst.get("stateful").cloned().unwrap_or(json!(false)),
    );
    for (k, v) in update_fields {
        payload.insert(k, v);
    }
    let path = format!("/1.0/instances/{}", name);
    let data = Value::Object(payload).to_string();
    run(
        "incus",
        &["query", "--wait", "-X", "PUT", "--data", &data, &path],
        120000,
        None,
        None,
    )
    .await?;
    Ok(())
}

async fn incus_exec(
    name: &str,
    script: &str,
    timeout_ms: u64,
    log: &Option<LogTx>,
    prefix: &str,
    env: Option<&HashMap<String, String>>,
) -> Res<RunOut> {
    let mut args: Vec<String> = vec!["exec".into(), name.into()];
    if let Some(env) = env {
        for (k, v) in env {
            args.push("--env".into());
            args.push(format!("{}={}", k, v));
        }
    }
    args.push("--".into());
    args.push("bash".into());
    args.push("-euo".into());
    args.push("pipefail".into());
    args.push("-c".into());
    args.push(script.to_string());
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if log.is_some() {
        run_logged("incus", &arg_refs, timeout_ms, log, prefix, None).await
    } else {
        run("incus", &arg_refs, timeout_ms, None, None).await
    }
}

// ---------- インスタンス情報 ----------
fn has_tailscale_ip(inst: &Value) -> bool {
    let addrs = inst
        .pointer("/state/network/tailscale0/addresses")
        .and_then(|v| v.as_array());
    match addrs {
        Some(list) => list.iter().any(|a| {
            a.get("family").and_then(|v| v.as_str()) == Some("inet")
                && a.get("address")
                    .and_then(|v| v.as_str())
                    .map(|addr| {
                        let parts: Vec<&str> = addr.split('.').collect();
                        parts.len() == 4
                            && parts[0] == "100"
                            && parts[1]
                                .parse::<u32>()
                                .map(|n| (64..=127).contains(&n))
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
        }),
        None => false,
    }
}

fn has_docker_bridge(inst: &Value) -> bool {
    inst.pointer("/state/network/docker0").is_some()
}

async fn get_instances() -> Res<Vec<Value>> {
    let out = incus(&["list", "--format", "json"]).await?;
    let raw: Vec<Value> = serde_json::from_str(&out.stdout).map_err(|e| e.to_string())?;
    Ok(raw
        .iter()
        .map(|c| {
            let cfg = c.get("config").cloned().unwrap_or(json!({}));
            let running = c.get("status").and_then(|v| v.as_str()) == Some("Running");
            let state = c.get("state").filter(|s| !s.is_null()).map(|s| {
                json!({
                    "status": s.get("status").cloned().unwrap_or(Value::Null),
                    "pid": s.get("pid").cloned().unwrap_or(Value::Null),
                    "memory": s.get("memory").cloned().unwrap_or(Value::Null),
                    "disk": s.get("disk").cloned().unwrap_or(Value::Null),
                    "cpu": s.get("cpu").cloned().unwrap_or(Value::Null),
                    "network": s.get("network").cloned().unwrap_or(Value::Null),
                })
            });
            json!({
                "name": c.get("name").cloned().unwrap_or(Value::Null),
                "status": c.get("status").cloned().unwrap_or(Value::Null),
                "ephemeral": c.get("ephemeral").cloned().unwrap_or(Value::Null),
                "type": c.get("type").cloned().unwrap_or(Value::Null),
                "architecture": c.get("architecture").cloned().unwrap_or(Value::Null),
                "created_at": c.get("created_at").cloned().unwrap_or(Value::Null),
                "profiles": c.get("profiles").cloned().unwrap_or(Value::Null),
                "devices": c.get("devices").cloned().unwrap_or(json!({})),
                "security": {
                    "nesting": cfg.get("security.nesting").and_then(|v| v.as_str()) == Some("true"),
                    "privileged": cfg.get("security.privileged").and_then(|v| v.as_str()) == Some("true"),
                },
                "state": state,
                "snapshots": c.get("snapshots").cloned().unwrap_or(json!([])),
                "tailscale": running && has_tailscale_ip(c),
                "docker": running && has_docker_bridge(c),
            })
        })
        .collect())
}

async fn get_instance(name: &str) -> Res<Value> {
    get_instances()
        .await?
        .into_iter()
        .find(|i| i.get("name").and_then(|v| v.as_str()) == Some(name))
        .ok_or_else(|| "Instance not found".to_string())
}

async fn get_docker_containers() -> Vec<String> {
    match get_instances().await {
        Ok(list) => list
            .iter()
            .filter(|i| {
                i.get("status").and_then(|v| v.as_str()) == Some("Running")
                    && i.get("docker").and_then(|v| v.as_bool()) == Some(true)
            })
            .filter_map(|i| i.get("name").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

async fn wait_status(name: &str, want: &str, timeout_sec: u64) -> bool {
    for _ in 0..timeout_sec {
        if let Ok(out) = incus(&["info", name]).await {
            if out
                .stdout
                .lines()
                .any(|l| l.trim_start().starts_with("Status:") && l.contains(want))
            {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    false
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn cleanup_orphan_btrfs_snapshots(cfg: &Config, name: &str, log: &Option<LogTx>) -> Vec<String> {
    if !valid_name(name) {
        return Vec::new();
    }
    let dir = cfg
        .active_pool_dir()
        .join("containers-snapshots")
        .join(name);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if !entry_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
        {
            continue;
        }
        let full = dir.join(&entry_name);
        match std::process::Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(&full)
            .output()
        {
            Ok(out) if out.status.success() => {
                removed.push(entry_name.clone());
                log_line(log, format!("孤立スナップショット {} を削除しました", entry_name));
            }
            Ok(out) => {
                log_line(
                    log,
                    format!(
                        "WARNING: 孤立スナップショット {} の削除に失敗: {}",
                        entry_name,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                );
            }
            Err(e) => {
                log_line(
                    log,
                    format!(
                        "WARNING: 孤立スナップショット {} の削除に失敗: {}",
                        entry_name, e
                    ),
                );
            }
        }
    }
    removed
}

async fn delete_instance(cfg: &Config, name: &str) -> Res<()> {
    if !valid_name(name) {
        return Err("コンテナ名が不正です".to_string());
    }
    if let Err(e) = incus(&["stop", name, "--force"]).await {
        let lower = e.to_lowercase();
        if !lower.contains("already stopped") && !lower.contains("not running") {
            return Err(e);
        }
    }
    wait_status(name, "STOPPED", 15).await;
    match incus_api("GET", &format!("/1.0/instances/{}/snapshots", name), None).await {
        Ok(snaps) => {
            let list = snaps
                .get("metadata")
                .cloned()
                .unwrap_or(snaps)
                .as_array()
                .cloned()
                .unwrap_or_default();
            for s in list {
                let snap_name = match &s {
                    Value::String(v) => v.rsplit('/').next().unwrap_or("").to_string(),
                    _ => s
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .rsplit('/')
                        .next()
                        .unwrap_or("")
                        .to_string(),
                };
                if snap_name.is_empty() {
                    continue;
                }
                incus(&["delete", &format!("{}/{}", name, snap_name)]).await?;
            }
        }
        Err(e) => {
            let lower = e.to_lowercase();
            if !lower.contains("not found") {
                return Err(e);
            }
        }
    }
    match incus(&["delete", name]).await {
        Ok(_) => Ok(()),
        Err(e) => {
            if e.to_lowercase().contains("has snapshots") {
                let removed = cleanup_orphan_btrfs_snapshots(cfg, name, &None);
                if !removed.is_empty() {
                    incus(&["delete", name]).await?;
                    return Ok(());
                }
                return Err(format!(
                    "{}（スナップショットが残っているため削除できません。UI のスナップショット欄を確認するか、ホストで btrfs subvolume list {} を確認してください）",
                    e,
                    cfg.active_pool_dir().display()
                ));
            }
            Err(e)
        }
    }
}

// ---------- イメージ ----------
const UBUNTU_VERSIONS: [&str; 7] = ["26.04", "25.10", "25.04", "24.04", "22.04", "20.04", "18.04"];
const DEBIAN_VERSIONS: [&str; 3] = ["trixie", "bookworm", "bullseye"];

fn default_images() -> Vec<Value> {
    let mut images: Vec<Value> = UBUNTU_VERSIONS
        .iter()
        .map(|ver| {
            let major: i64 = ver.split('.').next().unwrap_or("0").parse().unwrap_or(0);
            let is_lts = ver.ends_with(".04") && major % 2 == 0;
            json!({
                "alias": format!("images:ubuntu/{}", ver),
                "description": format!("Ubuntu {}{}", ver, if is_lts { " LTS" } else { "" }),
            })
        })
        .collect();
    images.extend(DEBIAN_VERSIONS.iter().map(|ver| {
        json!({
            "alias": format!("images:debian/{}", ver),
            "description": format!("Debian {}", ver),
        })
    }));
    images
}

async fn refresh_images(state: &AppState) -> Res<Vec<Value>> {
    // Incus の標準リモート images: (images.linuxcontainers.org) から
    // debian / ubuntu の通常版 alias (debian/trixie, ubuntu/24.04 等) を取得する。
    // リモート取得に失敗したら既定候補リストを使う (Node版と同じ)。
    let out = match run(
        "incus",
        &["image", "list", "images:", "--format", "json"],
        180000,
        None,
        None,
    )
    .await
    {
        Ok(out) => out,
        Err(_) => return Ok(default_images()),
    };
    let raw: Vec<Value> = match serde_json::from_str(&out.stdout) {
        Ok(raw) => raw,
        Err(_) => return Ok(default_images()),
    };
    let mut seen = HashSet::new();
    let mut images = Vec::new();
    for img in &raw {
        if img.get("architecture").and_then(|v| v.as_str()) != Some("x86_64") {
            continue;
        }
        for alias in img
            .get("aliases")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = alias
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // ^(debian|ubuntu)/[^/]+$ のみ
            let is_target = match name.split_once('/') {
                Some((os, rest)) => {
                    (os == "debian" || os == "ubuntu") && !rest.is_empty() && !rest.contains('/')
                }
                None => false,
            };
            if !is_target || seen.contains(&name) {
                continue;
            }
            seen.insert(name.clone());
            let desc = img
                .pointer("/properties/description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace(" (release)", "")
                .trim()
                .to_string();
            images.push(json!({
                "alias": format!("images:{}", name),
                "description": if desc.is_empty() { name.clone() } else { desc },
            }));
        }
    }
    fn version_key(alias: &str) -> Vec<i64> {
        alias
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    }
    images.sort_by(|a, b| {
        let va = version_key(a.get("alias").and_then(|v| v.as_str()).unwrap_or(""));
        let vb = version_key(b.get("alias").and_then(|v| v.as_str()).unwrap_or(""));
        vb.cmp(&va)
    });
    let images = if images.is_empty() {
        default_images()
    } else {
        images
    };
    *state.cached_images.lock().unwrap() = Some(images.clone());
    Ok(images)
}

// ---------- インスタンス作成 ----------
async fn wait_network_ready(name: &str, timeout_sec: u64) -> (bool, u64) {
    for i in 1..=timeout_sec {
        if incus_exec(
            name,
            "curl -fsSL --max-time 3 https://get.docker.com -o /dev/null",
            5000,
            &None,
            "  ",
            None,
        )
        .await
        .is_ok()
        {
            return (true, i);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    (false, timeout_sec)
}

async fn check_host_veth(log: &Option<LogTx>) -> Res<()> {
    let out = run("uname", &["-r"], 120000, None, None).await?;
    let kver = out.stdout;
    if !Path::new(&format!("/lib/modules/{}", kver)).exists() {
        return Err(format!(
            "ホストのカーネル ({}) 用モジュールが見つかりません。カーネル更新後に再起動していない可能性があります。ホストを再起動 (sudo reboot) してから再試行してください。",
            kver
        ));
    }
    let pid = std::process::id();
    let a = format!("ev{}a", pid);
    let b = format!("ev{}b", pid);
    match run(
        "ip",
        &["link", "add", &a, "type", "veth", "peer", "name", &b],
        15000,
        None,
        None,
    )
    .await
    {
        Ok(_) => {
            let _ = run("ip", &["link", "del", &a], 15000, None, None).await;
        }
        Err(e) => {
            if e.to_lowercase().contains("unknown device type") {
                return Err(
                    "ホストで veth を作成できません (Unknown device type)。カーネル更新後の再起動が必要な可能性があります。ホストを再起動 (sudo reboot) してから再試行してください。"
                        .to_string(),
                );
            }
            log_line(log, format!("WARNING: veth 事前確認をスキップします: {}", e));
        }
    }
    Ok(())
}

async fn tailscale_auth_up(name: &str, authkey: &str, log: &Option<LogTx>) -> Res<()> {
    let script = [
        "systemctl enable --now tailscaled",
        "for i in $(seq 1 30); do systemctl is-active --quiet tailscaled && break; sleep 1; done",
        "tailscale up --authkey=\"$TS_AUTHKEY\"",
        "echo \"Tailscale IP: $(tailscale ip -4 | head -n1)\"",
    ]
    .join("\n");
    let env = HashMap::from([("TS_AUTHKEY".to_string(), authkey.to_string())]);
    incus_exec(name, &script, 180000, log, "  ", Some(&env)).await?;
    Ok(())
}

async fn tailscale_login_up(name: &str, log: &Option<LogTx>) -> Res<()> {
    let script = [
        "systemctl enable --now tailscaled",
        "for i in $(seq 1 30); do systemctl is-active --quiet tailscaled && break; sleep 1; done",
        "tailscale up",
        "echo \"Tailscale IP: $(tailscale ip -4 | head -n1)\"",
    ]
    .join("\n");
    incus_exec(name, &script, 900000, log, "  ", None).await?;
    Ok(())
}

struct CreateOpts {
    name: String,
    image: String,
    update: bool,
    tailscale: bool,
    docker: bool,
    mount: bool,
    tailscale_authkey: String,
    snap_tailscale_ok: bool,
}

/// 対話プロンプト。SSE 経由で prompt イベントを送り、応答を待つ。
/// 非ストリーム呼び出しでは None。
type PromptFn = Option<
    Arc<
        dyn Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>
            + Send
            + Sync,
    >,
>;

async fn create_instance(
    cfg: &Config,
    opts: &CreateOpts,
    log: &Option<LogTx>,
    prompt: &PromptFn,
) -> Res<String> {
    let name = &opts.name;
    let image = &opts.image;
    // apt 系ゲスト (Ubuntu/Debian) は同じ初期設定で扱う: ^(images:)?(ubuntu|debian)[:/]
    let is_apt = {
        let rest = image.strip_prefix("images:").unwrap_or(image);
        ["ubuntu:", "ubuntu/", "debian:", "debian/"]
            .iter()
            .any(|p| rest.starts_with(p))
    };

    log_line(log, "ホストのネットワーク機能(veth)を確認中...");
    check_host_veth(log).await?;
    log_line(log, "ホストのネットワーク機能(veth)を確認しました");
    log_line(log, format!("incus launch {} {}", image, name));
    run_logged(
        "incus",
        &["launch", image, name],
        300000,
        log,
        "  ",
        None,
    )
    .await?;
    log_line(log, "コンテナを起動中...");
    wait_status(name, "RUNNING", 30).await;
    log_line(log, "起動完了");

    if is_apt && opts.mount {
        log_line(log, format!("{} マウント設定中...", cfg.container_data_dir));
        if let Err(e) = incus(&["stop", name]).await {
            if !e.to_lowercase().contains("already stopped") {
                return Err(e);
            }
        }
        let source = format!("source={}", cfg.active_data_dir().display());
        let path_arg = format!("path={}", cfg.container_data_dir);
        // デバイス名 opt-lxd-data は既存コンテナとの互換のため変更しない。
        incus(&[
            "config", "device", "add", name, "opt-lxd-data", "disk", &source, &path_arg,
        ])
        .await?;
        // ctndata も同じくマウントする (過去資産の共有フォルダ)。
        let _ = std::fs::create_dir_all(cfg.active_ctn_data_dir());
        let ctn_source = format!("source={}", cfg.active_ctn_data_dir().display());
        let ctn_path_arg = format!("path={}", cfg.container_ctn_data_dir);
        incus(&[
            "config",
            "device",
            "add",
            name,
            "opt-ctndata",
            "disk",
            &ctn_source,
            &ctn_path_arg,
        ])
        .await?;
        incus(&["config", "set", name, "raw.idmap", "both 1000 1000"]).await?;
        let backup_dir = cfg.active_data_dir().join("konomitv-backup");
        let _ = std::fs::create_dir_all(&backup_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&backup_dir, std::fs::Permissions::from_mode(0o777));
        }
        incus(&["start", name]).await?;
        wait_status(name, "RUNNING", 30).await;
        let link_script = format!(
            "[ -e /opt/lxd-data ] && [ ! -L /opt/lxd-data ] && rmdir /opt/lxd-data 2>/dev/null || true; [ -e /opt/lxd-data ] || ln -sfn {} /opt/lxd-data",
            cfg.container_data_dir
        );
        let _ = incus_exec(name, &link_script, 15000, &None, "  ", None).await;
        // コンテナ内の旧パス (/opt/ctndata) を参照するアプリとの互換シンボリックリンク。
        let ctn_link_script = format!(
            "[ -e /opt/ctndata ] && [ ! -L /opt/ctndata ] && rmdir /opt/ctndata 2>/dev/null || true; [ -e /opt/ctndata ] || ln -sfn {} /opt/ctndata",
            cfg.container_ctn_data_dir
        );
        let _ = incus_exec(name, &ctn_link_script, 15000, &None, "  ", None).await;
        match incus_exec(
            name,
            &format!(
                "stat -c \"%U:%G %a\" {} 2>&1 || echo \"確認失敗\"",
                cfg.container_data_dir
            ),
            120000,
            &None,
            "  ",
            None,
        )
        .await
        {
            Ok(out) => log_line(log, format!("{} 確認: {}", cfg.container_data_dir, out.stdout)),
            Err(e) => log_line(
                log,
                format!("{} 確認できませんでした: {}", cfg.container_data_dir, e),
            ),
        }
        log_line(log, "マウント設定完了");
    }

    if is_apt && (opts.update || opts.tailscale || opts.docker) {
        log_line(log, "ネットワーク疎通(DNS解決)を確認中...");
        let (ok, waited) = wait_network_ready(name, 30).await;
        if ok {
            log_line(log, format!("ネットワーク疎通を確認しました ({}秒)", waited));
        } else {
            log_line(log, format!("WARNING: ネットワーク疎通が{}秒以内に確認できませんでした（続行しますが、update/tailscale/dockerが失敗する可能性があります）", waited));
        }
    }

    if is_apt && opts.update {
        log_line(log, "apt-get update && upgrade 実行中...");
        match incus_exec(
            name,
            "apt-get update && apt-get upgrade -y",
            600000,
            log,
            "  ",
            None,
        )
        .await
        {
            Ok(_) => log_line(log, "アップデート完了"),
            Err(e) => log_line(
                log,
                format!("WARNING: アップデートに失敗しました（作成は継続します）: {}", e),
            ),
        }
        log_line(log, "タイムゾーンを JST (Asia/Tokyo) に設定中...");
        match incus_exec(
            name,
            "sudo timedatectl set-timezone Asia/Tokyo",
            60000,
            log,
            "  ",
            None,
        )
        .await
        {
            Ok(_) => log_line(log, "タイムゾーン設定完了"),
            Err(e) => log_line(
                log,
                format!("WARNING: タイムゾーン設定に失敗しました（作成は継続します）: {}", e),
            ),
        }
    }

    if is_apt && opts.tailscale {
        log_line(log, "Tailscale インストール中...");
        match incus_exec(
            name,
            "curl -fsSL https://tailscale.com/install.sh | sh -s -- --no-autostart",
            300000,
            log,
            "  ",
            None,
        )
        .await
        {
            Ok(_) => log_line(log, "Tailscale インストール完了"),
            Err(e) => log_line(
                log,
                format!(
                    "WARNING: Tailscale インストールに失敗しました（作成は継続します）: {}",
                    e
                ),
            ),
        }
        if !opts.tailscale_authkey.is_empty() {
            let mut authkey = opts.tailscale_authkey.clone();
            loop {
                log_line(log, "Tailscale 認証中 (authkey)...");
                match tailscale_auth_up(name, &authkey, log).await {
                    Ok(_) => {
                        log_line(log, "Tailscale 認証完了");
                        break;
                    }
                    Err(e) => {
                        log_line(log, format!("WARNING: Tailscale 認証に失敗しました: {}", e));
                        let prompt = match prompt {
                            Some(p) => p,
                            None => {
                                log_line(log, "対応を選択できないため、認証をスキップして作成を継続します");
                                break;
                            }
                        };
                        let answer = prompt(json!({
                            "kind": "tailscale-auth-failed",
                            "message": format!("Tailscale の認証に失敗しました: {}", e),
                            "options": [
                                {"value": "newauthkey", "label": "別の authkey を使用"},
                                {"value": "loginup", "label": "通常の tailscale up で認証"},
                                {"value": "skip", "label": "スキップ"},
                            ],
                        }))
                        .await;
                        match answer.get("choice").and_then(|v| v.as_str()) {
                            Some("newauthkey") => {
                                let new_key = answer
                                    .get("authkey")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                if new_key.is_empty() {
                                    log_line(log, "authkey が入力されなかったためスキップします");
                                    break;
                                }
                                authkey = new_key;
                                log_line(log, "別の authkey で再試行します...");
                                continue;
                            }
                            Some("loginup") => {
                                log_line(log, "通常の tailscale up 認証を開始します。ログに表示される URL をブラウザで開いて認証してください...");
                                match tailscale_login_up(name, log).await {
                                    Ok(_) => log_line(log, "Tailscale 認証完了"),
                                    Err(e2) => log_line(
                                        log,
                                        format!(
                                            "WARNING: tailscale up 認証に失敗しました（作成は継続します）: {}",
                                            e2
                                        ),
                                    ),
                                }
                                break;
                            }
                            _ => {
                                log_line(log, "Tailscale 認証をスキップします（作成は継続します）");
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if is_apt && opts.docker {
        log_line(log, "Docker インストール準備中 (security.nesting)...");
        if let Err(e) = incus(&["stop", name]).await {
            if !e.to_lowercase().contains("already stopped") {
                return Err(e);
            }
        }
        incus(&["config", "set", name, "security.nesting", "true"]).await?;
        incus(&[
            "config",
            "set",
            name,
            "security.syscalls.intercept.mknod",
            "true",
        ])
        .await?;
        incus(&[
            "config",
            "set",
            name,
            "security.syscalls.intercept.setxattr",
            "true",
        ])
        .await?;
        incus(&["start", name]).await?;
        wait_status(name, "RUNNING", 30).await;
        log_line(log, "ネットワーク疎通(DNS解決)を再確認中...");
        let (ok, waited) = wait_network_ready(name, 30).await;
        if ok {
            log_line(log, format!("ネットワーク疎通を確認しました ({}秒)", waited));
        } else {
            log_line(
                log,
                format!(
                    "WARNING: ネットワーク疎通が{}秒以内に確認できませんでした（続行します）",
                    waited
                ),
            );
        }
        let docker_result = async {
            log_line(log, "Docker インストール中 (curl -fsSL https://get.docker.com | sh)...");
            incus_exec(
                name,
                "export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1; curl -fsSL https://get.docker.com | sh",
                600000,
                log,
                "  ",
                None,
            )
            .await?;
            log_line(log, "Docker ディレクトリ設定中...");
            incus_exec(
                name,
                "mkdir -p /opt/docker && if getent group docker >/dev/null 2>&1; then chown -R root:docker /opt/docker && chmod -R 775 /opt/docker; else chown -R root:root /opt/docker && chmod -R 755 /opt/docker; fi",
                300000,
                log,
                "  ",
                None,
            )
            .await?;
            Ok::<_, Err>(())
        }
        .await;
        match docker_result {
            Ok(_) => log_line(log, "Docker インストール完了"),
            Err(e) => log_line(
                log,
                format!(
                    "WARNING: Docker インストールに失敗しました（インスタンス作成は継続します）: {}",
                    e
                ),
            ),
        }
    }

    if opts.snap_tailscale_ok {
        log_line(
            log,
            "スナップショット「TailscaleOK」を作成するためコンテナを停止中...",
        );
        if let Err(e) = incus(&["stop", name]).await {
            if !e.to_lowercase().contains("already stopped") {
                return Err(e);
            }
        }
        wait_status(name, "STOPPED", 30).await;
        match incus(&["snapshot", name, "TailscaleOK", "--reuse"]).await {
            Ok(_) => log_line(log, "スナップショット「TailscaleOK」を作成しました"),
            Err(e) => log_line(
                log,
                format!(
                    "WARNING: スナップショット「TailscaleOK」の作成に失敗しました（作成は継続します）: {}",
                    e
                ),
            ),
        }
        match incus(&["start", name]).await {
            Ok(_) => {
                wait_status(name, "RUNNING", 30).await;
                log_line(log, "コンテナを起動しました");
            }
            Err(e) => {
                log_line(
                    log,
                    format!("WARNING: スナップショット後の起動に失敗しました: {}", e),
                );
                return Err(e);
            }
        }
    }

    let mut features = Vec::new();
    if is_apt && opts.update {
        features.push("update");
    }
    if is_apt && opts.tailscale {
        features.push(if opts.tailscale_authkey.is_empty() {
            "tailscale"
        } else {
            "tailscale(auth)"
        });
    }
    if is_apt && opts.docker {
        features.push("docker");
    }
    if is_apt && opts.mount {
        features.push("mount");
    }
    if opts.snap_tailscale_ok {
        features.push("snap:TailscaleOK");
    }
    Ok(format!(
        "Instance {} created ({}{})",
        name,
        image,
        if features.is_empty() {
            String::new()
        } else {
            format!(" + {}", features.join(" + "))
        }
    ))
}

fn create_opts_from(body: &Value) -> CreateOpts {
    CreateOpts {
        name: body
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        image: body
            .get("image")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        update: body.get("update").and_then(|v| v.as_bool()).unwrap_or(false),
        tailscale: body
            .get("tailscale")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        docker: body.get("docker").and_then(|v| v.as_bool()).unwrap_or(false),
        mount: body.get("mount").and_then(|v| v.as_bool()).unwrap_or(false),
        tailscale_authkey: body
            .get("tailscaleAuthkey")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .replace(['\r', '\n'], "")
            .trim()
            .to_string(),
        snap_tailscale_ok: body
            .get("snapTailscaleOK")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

// ---------- アプリ一覧 ----------
fn app_registry(cfg: &Config) -> Map<String, Value> {
    let text = include_str!("apps-registry.json")
        .replace("${CONTAINER_DATA_DIR}", &cfg.container_data_dir);
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn read_apps(cfg: &Config) -> Map<String, Value> {
    std::fs::read_to_string(cfg.apps_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_apps(cfg: &Config, apps: &Map<String, Value>) {
    let text = serde_json::to_string_pretty(&Value::Object(apps.clone())).unwrap_or_default();
    let _ = std::fs::write(cfg.apps_file(), text + "\n");
}

async fn is_app_installed(name: &str, cfg: &Value) -> bool {
    let mut checks = Vec::new();
    if let Some(dir) = cfg.get("installDir").and_then(|v| v.as_str()) {
        checks.push(format!("test -d {}", dir));
    }
    if let Some(service) = cfg.get("service").and_then(|v| v.as_str()) {
        checks.push(format!("test -f /etc/systemd/system/{}.service", service));
    }
    if checks.is_empty() {
        return false;
    }
    incus_exec(name, &checks.join("\n"), 15000, &None, "  ", None)
        .await
        .is_ok()
}

async fn get_tailscale_dns_name(name: &str) -> String {
    match incus_exec(name, "tailscale status --json", 15000, &None, "  ", None).await {
        Ok(out) => serde_json::from_str::<Value>(&out.stdout)
            .ok()
            .and_then(|ts| {
                ts.pointer("/Self/DNSName")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim_end_matches('.').to_string())
            })
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

async fn apps_list(cfg: &Config) -> Res<Value> {
    let registry = app_registry(cfg);
    let mut apps = read_apps(cfg);
    let instance_names: HashSet<String> = get_instances()
        .await
        .map(|list| {
            list.iter()
                .filter_map(|i| i.get("name").and_then(|v| v.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut dirty = false;
    for app_id in registry.keys() {
        let before: Vec<Value> = apps
            .get(app_id)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let after: Vec<Value> = before
            .iter()
            .filter(|c| {
                c.as_str()
                    .map(|s| instance_names.contains(s))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if after.len() != before.len() {
            apps.insert(app_id.clone(), Value::Array(after));
            dirty = true;
        }
    }
    if dirty {
        write_apps(cfg, &apps);
    }
    let mut result = Vec::new();
    for (app_id, app_cfg) in &registry {
        let mut containers = Vec::new();
        for c in apps
            .get(app_id)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = c.as_str().unwrap_or("").to_string();
            let inst = get_instance(&name).await.ok();
            let running = inst
                .as_ref()
                .map(|i| i.get("status").and_then(|v| v.as_str()) == Some("Running"))
                .unwrap_or(false);
            let installed = if running {
                Some(is_app_installed(&name, app_cfg).await)
            } else {
                None
            };
            let dns = if running && installed == Some(true) {
                get_tailscale_dns_name(&name).await
            } else {
                String::new()
            };
            let port = app_cfg.get("port").cloned().unwrap_or(Value::Null);
            containers.push(json!({
                "container": name,
                "running": running,
                "installed": installed,
                "url": if dns.is_empty() { Value::Null } else { json!(format!("https://{}:{}/", dns, port)) },
            }));
        }
        result.push(json!({
            "id": app_id,
            "label": app_cfg.get("label").cloned().unwrap_or(Value::Null),
            "requiresDocker": app_cfg.get("requiresDocker").and_then(|v| v.as_bool()).unwrap_or(false),
            "containers": containers,
        }));
    }
    Ok(json!({
        "apps": result,
        "dockerContainers": get_docker_containers().await,
    }))
}

// ---------- KonomiTV (DTV) ----------
const DTV_REPO_URL: &str = "https://github.com/hirogura/mirakc-edcb-konomitv.git";
const DTV_MANAGE_URL: &str =
    "https://raw.githubusercontent.com/hirogura/mirakc-edcb-konomitv/main/install-dtv-manage.sh";
const DTV_AWK_STAGE1: &str = "index($0,\"# 2. コンテナ名の入力\")==1{exit}\n{print}";
const DTV_AWK_STAGE2: &str = "index($0,\"# 1. チューナードライバのインストール\")==1{skip=1}\nindex($0,\"# 2. コンテナ名の入力\")==1{skip=0}\nskip!=1{print}";

fn dtv_runner_b64() -> String {
    let runner = [
        "#!/bin/bash",
        "set -euo pipefail",
        "mapfile -t DTV_QUEUE < \"$DTV_ANSWERS\"",
        "DTV_QIDX=0",
        "read() {",
        "  local var=\"\"",
        "  while [ $# -gt 0 ]; do",
        "    case \"$1\" in",
        "      -*p*) shift; shift ;;",
        "      -*) shift ;;",
        "      *) var=\"$1\"; break ;;",
        "    esac",
        "  done",
        "  if [ \"$DTV_QIDX\" -ge \"${#DTV_QUEUE[@]}\" ]; then return 1; fi",
        "  printf -v \"$var\" '%s' \"${DTV_QUEUE[$DTV_QIDX]}\"",
        "  DTV_QIDX=$((DTV_QIDX + 1))",
        "}",
        ". \"$DTV_STAGE\"",
        "exit 0",
    ]
    .join("\n");
    STANDARD.encode(runner)
}

fn read_dtv_state(cfg: &Config) -> Map<String, Value> {
    std::fs::read_to_string(cfg.dtv_state_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_dtv_state(cfg: &Config, st: &Map<String, Value>) {
    let text = serde_json::to_string_pretty(&Value::Object(st.clone())).unwrap_or_default();
    let _ = std::fs::write(cfg.dtv_state_file(), text + "\n");
}

fn dtv_driver_script() -> String {
    [
        "set -euo pipefail".to_string(),
        "[ -d /snap/bin ] && export PATH=\"/snap/bin:$PATH\"".to_string(),
        // tuner-lxd.sh 等の外部スクリプトは lxc コマンド前提のため incus への互換シムを通す
        "SHIM=$(mktemp -d /tmp/easyincus-shim.XXXXXXXX); ln -s \"$(command -v incus)\" \"$SHIM/lxc\"; export PATH=\"$SHIM:$PATH\"".to_string(),
        "DTV_DIR=\"${HOME:-/root}/dtv\"".to_string(),
        "if [ -d \"$DTV_DIR/.git\" ]; then".to_string(),
        "  echo \"既存のリポジトリを最新化中...\"".to_string(),
        "  git -C \"$DTV_DIR\" fetch origin main".to_string(),
        "  git -C \"$DTV_DIR\" reset --hard origin/main".to_string(),
        "else".to_string(),
        format!("  git clone {} \"$DTV_DIR\"", DTV_REPO_URL),
        "fi".to_string(),
        "cd \"$DTV_DIR\"".to_string(),
        "if command -v pacman >/dev/null 2>&1; then".to_string(),
        "  DTV_SCRIPT=\"tuner-lxd-cachyos.sh\"".to_string(),
        "elif command -v apt-get >/dev/null 2>&1; then".to_string(),
        "  DTV_SCRIPT=\"tuner-lxd.sh\"".to_string(),
        "else".to_string(),
        "  echo \"ERROR: pacman / apt-get のどちらも無いため px4_drv を導入できません。\"".to_string(),
        "  exit 1".to_string(),
        "fi".to_string(),
        "echo \"使用スクリプト: $DTV_SCRIPT\"".to_string(),
        "test -f \"$DTV_SCRIPT\" || { echo \"ERROR: $DTV_SCRIPT がリポジトリに見つかりません\"; exit 1; }".to_string(),
        "STAGE=$(mktemp /tmp/easyincus-dtv-stage1.XXXXXXXX.sh)".to_string(),
        "RUNNER=$(mktemp /tmp/easyincus-dtv-runner.XXXXXXXX.sh)".to_string(),
        "ANSWERS=$(mktemp /tmp/easyincus-dtv-answer.XXXXXXXX.txt)".to_string(),
        "chmod 600 \"$ANSWERS\"".to_string(),
        "trap 'rm -f \"$STAGE\" \"$RUNNER\" \"$ANSWERS\"' EXIT".to_string(),
        format!("awk '{}' \"$DTV_SCRIPT\" > \"$STAGE\"", DTV_AWK_STAGE1),
        "grep -q px4_drv \"$STAGE\" || { echo \"ERROR: $DTV_SCRIPT からドライバ部分を抽出できませんでした\"; exit 1; }".to_string(),
        "if grep -q \"コンテナ名を入力\" \"$STAGE\"; then echo \"ERROR: $DTV_SCRIPT の分割に失敗しました\"; exit 1; fi".to_string(),
        format!("echo {} | base64 -d > \"$RUNNER\"", dtv_runner_b64()),
        "printf 'y\\ny\\ny\\n' > \"$ANSWERS\"".to_string(),
        "echo \"--- $DTV_SCRIPT のドライバ部分を実行 ---\"".to_string(),
        "DTV_ANSWERS=\"$ANSWERS\" DTV_STAGE=\"$STAGE\" bash \"$RUNNER\" < /dev/null".to_string(),
        "echo \"px4_drv ドライバのインストールが完了しました\"".to_string(),
    ]
    .join("\n")
}

fn dtv_container_script(cfg: &Config) -> String {
    [
        "set -euo pipefail".to_string(),
        "[ -d /snap/bin ] && export PATH=\"/snap/bin:$PATH\"".to_string(),
        // tuner-lxd.sh 等の外部スクリプトは lxc コマンド前提のため incus への互換シムを通す
        "SHIM=$(mktemp -d /tmp/easyincus-shim.XXXXXXXX); ln -s \"$(command -v incus)\" \"$SHIM/lxc\"; export PATH=\"$SHIM:$PATH\"".to_string(),
        "DTV_DIR=\"${HOME:-/root}/dtv\"".to_string(),
        "if command -v pacman >/dev/null 2>&1; then".to_string(),
        "  DTV_SCRIPT=\"tuner-lxd-cachyos.sh\"".to_string(),
        "elif command -v apt-get >/dev/null 2>&1; then".to_string(),
        "  DTV_SCRIPT=\"tuner-lxd.sh\"".to_string(),
        "else".to_string(),
        "  echo \"ERROR: pacman / apt-get のどちらも無いためコンテナ作成スクリプトを実行できません。\"".to_string(),
        "  exit 1".to_string(),
        "fi".to_string(),
        "[ -f \"$DTV_DIR/$DTV_SCRIPT\" ] || DTV_SCRIPT=\"tuner-lxd.sh\"".to_string(),
        "[ -f \"$DTV_DIR/$DTV_SCRIPT\" ] || DTV_SCRIPT=\"tuner-lxd-cachyos.sh\"".to_string(),
        "if [ ! -f \"$DTV_DIR/$DTV_SCRIPT\" ]; then".to_string(),
        "  echo \"ERROR: $DTV_DIR に tuner-lxd.sh / tuner-lxd-cachyos.sh が見つかりません。先に「px4_drvインストール」を実行してください。\"".to_string(),
        "  exit 1".to_string(),
        "fi".to_string(),
        "echo \"使用スクリプト: $DTV_SCRIPT\"".to_string(),
        "cd \"$DTV_DIR\"".to_string(),
        "KVER=\"$(uname -r)\"".to_string(),
        "if [ ! -d \"/lib/modules/$KVER\" ]; then".to_string(),
        "  echo \"ERROR: 実行中カーネル ($KVER) 用のモジュールが見つかりません。カーネル更新後に再起動していない可能性があります。ホストを再起動 (sudo reboot) してから再試行してください。\"".to_string(),
        "  exit 1".to_string(),
        "fi".to_string(),
        "STAGE=$(mktemp /tmp/easyincus-dtv-stage2.XXXXXXXX.sh)".to_string(),
        "RUNNER=$(mktemp /tmp/easyincus-dtv-runner.XXXXXXXX.sh)".to_string(),
        "ANSWERS=$(mktemp /tmp/easyincus-dtv-answer.XXXXXXXX.txt)".to_string(),
        "chmod 600 \"$ANSWERS\"".to_string(),
        "trap 'rm -f \"$STAGE\" \"$RUNNER\" \"$ANSWERS\"' EXIT".to_string(),
        format!("awk '{}' \"$DTV_SCRIPT\" > \"$STAGE\"", DTV_AWK_STAGE2),
        "grep -q \"コンテナ名を入力\" \"$STAGE\" || { echo \"ERROR: $DTV_SCRIPT からコンテナ作成部分を抽出できませんでした\"; exit 1; }".to_string(),
        "if grep -q \"# 1. チューナードライバのインストール\" \"$STAGE\"; then echo \"ERROR: $DTV_SCRIPT の分割に失敗しました\"; exit 1; fi".to_string(),
        format!("echo {} | base64 -d > \"$RUNNER\"", dtv_runner_b64()),
        "{".to_string(),
        "  printf '%s\\n' \"$DTV_NAME\"".to_string(),
        "  printf '%s\\n' \"$DTV_USEKEY\"".to_string(),
        "  if [ \"$DTV_USEKEY\" = \"y\" ]; then printf '%s\\n' \"$DTV_AUTHKEY\"; fi".to_string(),
        "  printf '%s\\n' \"$DTV_SNAPTS\" \"$DTV_USB\" \"$DTV_SNAPTUNER\" n".to_string(),
        "} > \"$ANSWERS\"".to_string(),
        "echo \"--- コンテナ作成・マウント・Tailscale・スナップショット設定 ---\"".to_string(),
        "DTV_ANSWERS=\"$ANSWERS\" DTV_STAGE=\"$STAGE\" bash \"$RUNNER\" < /dev/null".to_string(),
        format!(
            "chmod 777 {}/konomitv-backup 2>/dev/null || true",
            cfg.container_data_dir
        ),
        "echo \"コンテナ作成ステップが完了しました\"".to_string(),
    ]
    .join("\n")
}

// ---------- HTTP ----------
fn is_cross_site(headers: &HeaderMap) -> bool {
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let origin_host = origin
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("");
        if origin_host != host {
            return true;
        }
    }
    headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        == Some("cross-site")
}

fn json_response(code: u16, obj: Value) -> Response {
    (
        StatusCode::from_u16(code).unwrap_or(StatusCode::OK),
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        obj.to_string(),
    )
        .into_response()
}

fn err_response(code: u16, msg: impl Into<String>) -> Response {
    json_response(code, json!({ "error": msg.into() }))
}

/// SSE レスポンス。task が log/done/error/prompt イベントを送る。
fn sse_response<F, Fut>(task: F) -> Response
where
    F: FnOnce(mpsc::UnboundedSender<(String, Value)>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(task(tx));
    let stream = futures_util::stream::unfold(
        (rx, true),
        |(mut rx, first)| async move {
            if first {
                return Some((
                    Ok::<_, std::io::Error>(":\n\n".to_string()),
                    (rx, false),
                ));
            }
            match rx.recv().await {
                Some((evt, data)) => Some((
                    Ok(format!("event: {}\ndata: {}\n\n", evt, data)),
                    (rx, false),
                )),
                None => None,
            }
        },
    );
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// SSE タスク用ヘルパー: log イベント送信チャネルを作る。
fn sse_log_channel(
    tx: &mpsc::UnboundedSender<(String, Value)>,
) -> (LogTx, tokio::task::JoinHandle<()>) {
    let (log_tx, mut log_rx) = mpsc::unbounded_channel::<String>();
    let tx = tx.clone();
    let handle = tokio::spawn(async move {
        while let Some(msg) = log_rx.recv().await {
            let _ = tx.send(("log".to_string(), json!({ "message": msg })));
        }
    });
    (log_tx, handle)
}

async fn read_body_json(body: Body, max_bytes: usize) -> Res<Value> {
    let bytes = axum::body::to_bytes(body, max_bytes + 1)
        .await
        .map_err(|e| e.to_string())?;
    if bytes.len() > max_bytes {
        return Err("Request body too large".to_string());
    }
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn segments(path: &str) -> Vec<String> {
    path.trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn body_str(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

async fn dispatch(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let cfg = state.cfg.clone();
    if method != Method::GET && is_cross_site(&headers) {
        return err_response(403, "クロスサイトからの操作は許可されていません");
    }
    let path = uri.path().to_string();
    let seg = segments(&path);
    let seg_ref: Vec<&str> = seg.iter().map(|s| s.as_str()).collect();

    // 静的配信（フロント外置き）
    if path == "/" || path == "/index.html" {
        return match std::fs::read_to_string(cfg.app_dir.join("public").join("index.html")) {
            Ok(html) => (
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                html,
            )
                .into_response(),
            Err(e) => err_response(500, e.to_string()),
        };
    }
    if path == "/favicon.svg" {
        return match std::fs::read_to_string(cfg.app_dir.join("public").join("favicon.svg")) {
            Ok(svg) => ([(header::CONTENT_TYPE, "image/svg+xml")], svg).into_response(),
            Err(e) => err_response(500, e.to_string()),
        };
    }

    match (method.clone(), seg_ref.as_slice()) {
        (Method::GET, ["api", "instances"]) => match get_instances().await {
            Ok(list) => json_response(200, Value::Array(list)),
            Err(e) => err_response(500, e),
        },
        (Method::POST, ["api", "instances", name, action])
            if ["start", "stop", "restart", "delete"].contains(action) =>
        {
            let name = name.to_string();
            let action = action.to_string();
            let result = if action == "delete" {
                delete_instance(&cfg, &name).await
            } else if action == "stop" {
                incus(&["stop", &name]).await.map(|_| ())
            } else {
                incus(&[&action, &name]).await.map(|_| ())
            };
            match result {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("{} completed for {}", action, name)}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", "create"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let opts = create_opts_from(&body);
            if opts.name.is_empty() || opts.image.is_empty() {
                return err_response(400, "name and image are required");
            }
            match create_instance(&cfg, &opts, &None, &None).await {
                Ok(msg) => json_response(200, json!({"ok": true, "message": msg})),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", "create", "respond"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let prompt_id = body_str(&body, "promptId");
            let waiter = state.prompt_waiters.lock().unwrap().remove(&prompt_id);
            match waiter {
                None => err_response(
                    404,
                    "プロンプトが見つかりません（タイムアウトまたは応答済み）",
                ),
                Some(tx) => {
                    let _ = tx.send(json!({
                        "choice": if body_str(&body, "choice").is_empty() { "skip".to_string() } else { body_str(&body, "choice") },
                        "authkey": body_str(&body, "authkey").replace(['\r', '\n'], "").trim().to_string(),
                    }));
                    json_response(200, json!({"ok": true}))
                }
            }
        }
        (Method::POST, ["api", "instances", "create", "stream"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => {
                    return sse_response(move |tx| async move {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    })
                }
            };
            let opts = create_opts_from(&body);
            let waiters = state.prompt_waiters.clone();
            sse_response(move |tx| async move {
                if opts.name.is_empty() || opts.image.is_empty() {
                    let _ = tx.send((
                        "error".to_string(),
                        json!({"error": "name and image are required"}),
                    ));
                    return;
                }
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                log_line(&log, format!("=== {} の作成を開始 ===", opts.name));
                // 対話プロンプト: prompt イベント送信→応答待ち（30分/切断で skip）
                let prompt_tx = tx.clone();
                let prompt_waiters = waiters.clone();
                let prompt: PromptFn = Some(Arc::new(move |payload: Value| {
                    let tx = prompt_tx.clone();
                    let waiters = prompt_waiters.clone();
                    Box::pin(async move {
                        let prompt_id = format!(
                            "{:x}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_nanos())
                                .unwrap_or(0)
                                ^ (std::process::id() as u128) << 64
                        );
                        let (answer_tx, answer_rx) = oneshot::channel::<Value>();
                        waiters
                            .lock()
                            .unwrap()
                            .insert(prompt_id.clone(), answer_tx);
                        let mut event = payload.as_object().cloned().unwrap_or_default();
                        event.insert("promptId".into(), json!(prompt_id));
                        let _ = tx.send(("prompt".to_string(), Value::Object(event)));
                        let answer = tokio::select! {
                            a = answer_rx => a.unwrap_or_else(|_| json!({"choice": "skip", "closed": true})),
                            _ = tokio::time::sleep(Duration::from_millis(1800000)) => {
                                waiters.lock().unwrap().remove(&prompt_id);
                                json!({"choice": "skip", "timedOut": true})
                            }
                            _ = tx.closed() => {
                                waiters.lock().unwrap().remove(&prompt_id);
                                json!({"choice": "skip", "closed": true})
                            }
                        };
                        answer
                    })
                }));
                let result = create_instance(&cfg, &opts, &log, &prompt).await;
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(msg) => {
                        let _ = tx.send(("done".to_string(), json!({"message": msg})));
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::POST, ["api", "instances", src, "clone"]) => {
            let src = src.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let new_name = body_str(&body, "newName").trim().to_string();
            if new_name.is_empty() {
                return err_response(400, "newName is required");
            }
            if !valid_name(&new_name) {
                return err_response(400, "newName は英数字と - _ のみ使用できます");
            }
            let result = async {
                incus(&["copy", &src, &new_name, "--stateless"]).await?;
                incus(&["config", "set", &new_name, "raw.idmap", "both 1000 1000"]).await?;
                incus(&["start", &new_name]).await?;
                Ok::<_, Err>(())
            }
            .await;
            match result {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("Cloned {} to {}", src, new_name)}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::GET, ["api", "instances", name, "snapshots"]) => {
            match get_instance(name).await {
                Ok(inst) => {
                    let snaps: Vec<Value> = inst
                        .get("snapshots")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|s| {
                            json!({
                                "name": s.get("name").cloned().unwrap_or(Value::Null),
                                "created_at": s.get("created_at").cloned().unwrap_or(Value::Null),
                                "size": s.get("size").cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect();
                    json_response(200, Value::Array(snaps))
                }
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", name, "snapshots"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let comment = body_str(&body, "comment");
            let safe: String = comment
                .trim()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(32)
                .collect();
            let now = chrono_like_now();
            let snap = format!(
                "snap-{}{}",
                now,
                if safe.is_empty() {
                    String::new()
                } else {
                    format!("-{}", safe)
                }
            );
            match incus(&["snapshot", &name, &snap]).await {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("Snapshot {} created", snap), "name": snap}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", inst, "snapshots", snap, "restore"]) => {
            let inst = inst.to_string();
            let snap = snap.to_string();
            let result = async {
                let snap_raw =
                    incus_api("GET", &format!("/1.0/instances/{}/snapshots/{}", inst, snap), None)
                        .await?;
                let snap_meta = snap_raw.get("metadata").cloned().unwrap_or(snap_raw);
                let snap_devices = snap_meta.get("devices").cloned().unwrap_or(json!({}));
                let snap_config = snap_meta.get("config").cloned().unwrap_or(json!({}));
                let was_running = incus(&["info", &inst])
                    .await
                    .map(|o| {
                        o.stdout
                            .lines()
                            .any(|l| l.trim_start().starts_with("Status:") && l.contains("RUNNING"))
                    })
                    .unwrap_or(false);
                if was_running {
                    incus(&["stop", &inst, "--force"]).await?;
                }
                incus(&["restore", &inst, &snap]).await?;
                let current = incus_get_instance(&inst).await?;
                let cur_devices = current.get("devices").cloned().unwrap_or(json!({}));
                let cur_config = current.get("config").cloned().unwrap_or(json!({}));
                if snap_devices != cur_devices || snap_config != cur_config {
                    let mut fields = Map::new();
                    fields.insert("devices".into(), snap_devices);
                    fields.insert("config".into(), snap_config);
                    incus_update_instance(&inst, fields).await?;
                }
                if was_running {
                    incus(&["start", &inst]).await?;
                }
                Ok::<_, Err>(())
            }
            .await;
            match result {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("Restored {} from {}", inst, snap)}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::DELETE, ["api", "instances", inst, "snapshots", snap]) => {
            match incus(&["delete", &format!("{}/{}", inst, snap)]).await {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("Deleted snapshot {}", snap)}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::GET, ["api", "images"]) => {
            let cached = state.cached_images.lock().unwrap().clone();
            json_response(
                200,
                json!({
                    "images": cached.clone().unwrap_or_else(default_images),
                    "cached": cached.is_some(),
                }),
            )
        }
        (Method::POST, ["api", "images", "refresh"]) => match refresh_images(&state).await {
            Ok(images) => json_response(200, json!({"images": images})),
            Err(e) => err_response(500, e),
        },
        (Method::GET, ["api", "gpus"]) => {
            let mut gpus: Vec<Value> = Vec::new();
            if let Ok(resources) = incus_api("GET", "/1.0/resources?recursion=1", None).await {
                for gpu in resources
                    .get("gpu")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                {
                    let pci = gpu
                        .get("pci_address")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if pci.is_empty() {
                        continue;
                    }
                    let vendor = gpu.get("vendor").and_then(|v| v.as_str()).unwrap_or("");
                    let product = gpu.get("product").and_then(|v| v.as_str()).unwrap_or("");
                    gpus.push(json!({
                        "pci": pci,
                        "desc": format!("{} {}", vendor, product).trim().to_string(),
                        "vendor": vendor,
                        "product": product,
                        "driver": gpu.get("driver").cloned().unwrap_or(json!("")),
                        "driverVersion": gpu.get("driver_version").cloned().unwrap_or(json!("")),
                        "numaNode": gpu.get("numa_node").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
            if gpus.is_empty() {
                match run("lspci", &["-Dnn"], 120000, None, None).await {
                    Ok(out) => {
                        for line in out.stdout.lines() {
                            let lower = line.to_lowercase();
                            if !(lower.contains("vga compatible controller")
                                || lower.contains("3d controller")
                                || lower.contains("display controller"))
                            {
                                continue;
                            }
                            let mut parts = line.splitn(2, char::is_whitespace);
                            if let (Some(pci), Some(desc)) = (parts.next(), parts.next()) {
                                if pci.len() == 12 && pci.contains(':') {
                                    gpus.push(json!({
                                        "pci": pci,
                                        "desc": desc.trim(),
                                        "vendor": "",
                                        "product": "",
                                        "driver": "",
                                        "driverVersion": "",
                                    }));
                                }
                            }
                        }
                        json_response(200, json!({"gpus": gpus}))
                    }
                    Err(e) => err_response(500, e),
                }
            } else {
                json_response(200, json!({"gpus": gpus}))
            }
        }
        (Method::POST, ["api", "instances", name, "gpu", "add"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let pci = body_str(&body, "pci");
            if pci.is_empty() {
                return err_response(400, "pci address is required");
            }
            let result = async {
                let inst = incus_get_instance(&name).await?;
                let mut devices = inst
                    .get("devices")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let mut n = 0;
                while devices.contains_key(&format!("gpu{}", n)) {
                    n += 1;
                }
                let dev_name = format!("gpu{}", n);
                devices.insert(
                    dev_name.clone(),
                    json!({"type": "gpu", "gputype": "physical", "pci": pci}),
                );
                let mut fields = Map::new();
                fields.insert("devices".into(), Value::Object(devices));
                incus_update_instance(&name, fields).await?;
                Ok::<_, Err>(dev_name)
            }
            .await;
            match result {
                Ok(dev_name) => json_response(
                    200,
                    json!({"ok": true, "message": format!("GPU {} added as {}", pci, dev_name), "deviceName": dev_name}),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", name, "gpu", "remove"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let device_name = body_str(&body, "deviceName");
            if device_name.is_empty() {
                return err_response(400, "deviceName is required");
            }
            let result = async {
                let inst = incus_get_instance(&name).await?;
                let mut devices = inst
                    .get("devices")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                if devices.remove(&device_name).is_none() {
                    return Err(format!("Device {} not found", device_name));
                }
                let mut fields = Map::new();
                fields.insert("devices".into(), Value::Object(devices));
                incus_update_instance(&name, fields).await?;
                Ok::<_, Err>(())
            }
            .await;
            match result {
                Ok(_) => json_response(
                    200,
                    json!({"ok": true, "message": format!("GPU device {} removed", device_name)}),
                ),
                Err(e) => {
                    let code = if e.contains("not found") { 400 } else { 500 };
                    err_response(code, e)
                }
            }
        }
        (Method::POST, ["api", "instances", name, "mount", "add"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let normalize = |p: &str| {
                let s = p.trim().to_string();
                if s.len() > 1 {
                    s.trim_end_matches('/').to_string()
                } else {
                    s
                }
            };
            let source = normalize(&body_str(&body, "source"));
            let target_path = normalize(&body_str(&body, "path"));
            if !source.starts_with('/') || !target_path.starts_with('/') {
                return err_response(
                    400,
                    "source/path は / から始まる絶対パスで指定してください",
                );
            }
            if target_path == "/" {
                return err_response(400, "コンテナ側パスに / (ルート) は指定できません");
            }
            let device_name_in = body_str(&body, "deviceName").trim().to_string();
            let result = async {
                let was_running = incus(&["info", &name])
                    .await
                    .map(|o| {
                        o.stdout
                            .lines()
                            .any(|l| l.trim_start().starts_with("Status:") && l.contains("RUNNING"))
                    })
                    .unwrap_or(false);
                let mut stopped_by_us = false;
                if was_running {
                    match incus(&["stop", &name]).await {
                        Ok(_) => stopped_by_us = true,
                        Err(e) => {
                            if !e.to_lowercase().contains("already stopped") {
                                return Err(e);
                            }
                        }
                    }
                }
                let inst = incus_get_instance(&name).await?;
                let mut devices = inst
                    .get("devices")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let mut dev_name = device_name_in.clone();
                if !dev_name.is_empty() && !devices.contains_key(&dev_name) {
                    dev_name = String::new();
                }
                if dev_name.is_empty() {
                    let base_raw: String = target_path
                        .trim_start_matches('/')
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                                c
                            } else {
                                '-'
                            }
                        })
                        .collect();
                    let base = base_raw.trim_matches(['-', '.']).to_string();
                    let base = if base.is_empty() {
                        "disk".to_string()
                    } else {
                        base
                    };
                    dev_name = base.clone();
                    let mut n = 2;
                    while devices.contains_key(&dev_name) {
                        dev_name = format!("{}{}", base, n);
                        n += 1;
                    }
                }
                devices.insert(
                    dev_name.clone(),
                    json!({"type": "disk", "source": source, "path": target_path}),
                );
                let config = inst.get("config").cloned().unwrap_or(json!({}));
                let mut idmap_lines: Vec<String> = config
                    .get("raw.idmap")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .lines()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let has_1000 = idmap_lines
                    .iter()
                    .any(|l| l.split_whitespace().filter(|p| *p == "1000").count() >= 2);
                if !has_1000 {
                    idmap_lines.push("both 1000 1000".to_string());
                    incus(&["config", "set", &name, "raw.idmap", &idmap_lines.join("\n")]).await?;
                }
                let mut fields = Map::new();
                fields.insert("devices".into(), Value::Object(devices));
                incus_update_instance(&name, fields).await?;
                if stopped_by_us {
                    incus(&["start", &name]).await?;
                    wait_status(&name, "RUNNING", 30).await;
                }
                Ok::<_, Err>((dev_name, if stopped_by_us { false } else { was_running }))
            }
            .await;
            match result {
                Ok((dev_name, running)) => json_response(
                    200,
                    json!({
                        "ok": true,
                        "message": format!("{} → {} をデバイス {} として設定しました", source, target_path, dev_name),
                        "deviceName": dev_name,
                        "running": running,
                    }),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "instances", name, "mount", "remove"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let device_name = body_str(&body, "deviceName");
            if device_name.is_empty() {
                return err_response(400, "deviceName is required");
            }
            let result = async {
                let was_running = incus(&["info", &name])
                    .await
                    .map(|o| {
                        o.stdout
                            .lines()
                            .any(|l| l.trim_start().starts_with("Status:") && l.contains("RUNNING"))
                    })
                    .unwrap_or(false);
                let inst = incus_get_instance(&name).await?;
                let mut devices = inst
                    .get("devices")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let is_disk = devices
                    .get(&device_name)
                    .and_then(|d| d.get("type"))
                    .and_then(|v| v.as_str())
                    == Some("disk");
                if !is_disk {
                    return Err(format!("Disk device {} not found", device_name));
                }
                devices.remove(&device_name);
                let mut fields = Map::new();
                fields.insert("devices".into(), Value::Object(devices));
                incus_update_instance(&name, fields).await?;
                Ok::<_, Err>(was_running)
            }
            .await;
            match result {
                Ok(running) => json_response(
                    200,
                    json!({"ok": true, "message": format!("マウントデバイス {} を取り外しました", device_name), "running": running}),
                ),
                Err(e) => {
                    let code = if e.contains("not found") { 404 } else { 500 };
                    err_response(code, e)
                }
            }
        }
        (Method::GET, ["api", "apps"]) => match apps_list(&cfg).await {
            Ok(v) => json_response(200, v),
            Err(e) => err_response(500, e),
        },
        (Method::POST, ["api", "apps", app_id, action])
            if ["register", "unregister"].contains(action) =>
        {
            let app_id = app_id.to_string();
            let action = action.to_string();
            let registry = app_registry(&cfg);
            let app_cfg = match registry.get(&app_id) {
                Some(c) => c.clone(),
                None => return err_response(404, format!("Unknown app: {}", app_id)),
            };
            let label = app_cfg
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let container = body_str(&body, "container");
            if container.is_empty() {
                return err_response(400, "container is required");
            }
            if action == "register" {
                if let Err(e) = get_instance(&container).await {
                    return err_response(500, e);
                }
                let mut apps = read_apps(&cfg);
                let mut list: Vec<Value> = apps
                    .get(&app_id)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if !list.iter().any(|c| c.as_str() == Some(container.as_str())) {
                    list.push(json!(container));
                }
                apps.insert(app_id, Value::Array(list));
                write_apps(&cfg, &apps);
                json_response(
                    200,
                    json!({"ok": true, "message": format!("{} を {} に登録しました", container, label)}),
                )
            } else {
                let mut apps = read_apps(&cfg);
                let before: Vec<Value> = apps
                    .get(&app_id)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let after: Vec<Value> = before
                    .iter()
                    .filter(|c| c.as_str() != Some(container.as_str()))
                    .cloned()
                    .collect();
                if after.len() == before.len() {
                    return err_response(
                        404,
                        format!("{} は {} に登録されていません", container, label),
                    );
                }
                apps.insert(app_id, Value::Array(after));
                write_apps(&cfg, &apps);
                json_response(
                    200,
                    json!({"ok": true, "message": format!("{} を {} から解除しました", container, label)}),
                )
            }
        }
        (Method::POST, ["api", "apps", app_id, "install", "stream"]) => {
            let app_id = app_id.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => {
                    return sse_response(move |tx| async move {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    })
                }
            };
            let container = body_str(&body, "container");
            sse_response(move |tx| async move {
                let registry = app_registry(&cfg);
                let app_cfg = match registry.get(&app_id) {
                    Some(c) => c.clone(),
                    None => {
                        let _ = tx.send((
                            "error".to_string(),
                            json!({"error": format!("Unknown app: {}", app_id)}),
                        ));
                        return;
                    }
                };
                if container.is_empty() {
                    let _ = tx.send((
                        "error".to_string(),
                        json!({"error": "container is required"}),
                    ));
                    return;
                }
                if let Err(e) = get_instance(&container).await {
                    let _ = tx.send(("error".to_string(), json!({"error": e})));
                    return;
                }
                let label = app_cfg
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                log_line(
                    &log,
                    format!("=== {} へ {} をインストール開始 ===", container, label),
                );
                let cmds: Vec<String> = app_cfg
                    .get("installCmds")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|c| c.as_str().map(|s| s.to_string()))
                    .collect();
                for c in &cmds {
                    log_line(&log, format!("$ {}", c));
                }
                // 多くのアプリが git clone / curl 前提のため、不足していれば先に入れる
                // (素の Ubuntu/Debian イメージには git が無いことがある)。
                let prereq = [
                    "missing=\"\"",
                    "command -v git >/dev/null 2>&1 || missing=\"$missing git\"",
                    "command -v curl >/dev/null 2>&1 || missing=\"$missing curl\"",
                    "if [ -n \"$missing\" ]; then echo \"前提パッケージをインストールします:$missing\"; if command -v apt-get >/dev/null 2>&1; then apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $missing ca-certificates; elif command -v pacman >/dev/null 2>&1; then pacman -Sy --noconfirm $missing ca-certificates; fi; fi",
                ]
                .join("\n");
                let install_script = format!("{}\n{}", prereq, cmds.join("\n"));
                let result = incus_exec(
                    &container,
                    &install_script,
                    1800000,
                    &log,
                    "  ",
                    None,
                )
                .await;
                let installed = if result.is_ok() {
                    is_app_installed(&container, &app_cfg).await
                } else {
                    false
                };
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(_) => {
                        let install_dir = app_cfg
                            .get("installDir")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let _ = tx.send((
                            "done".to_string(),
                            json!({"message": if installed {
                                format!("{} のインストールが完了しました", label)
                            } else {
                                format!("スクリプトは終了しましたが {} が見つかりません", install_dir)
                            }}),
                        ));
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::GET, ["api", "dtv", "status"]) => {
            let st = read_dtv_state(&cfg);
            let name = st
                .get("container")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let mut exists = false;
            let mut manage_installed = false;
            if let Some(name) = &name {
                if let Ok(inst) = get_instance(name).await {
                    exists = true;
                    if inst.get("status").and_then(|v| v.as_str()) == Some("Running") {
                        manage_installed = incus_exec(
                            name,
                            "test -d /opt/dtv-manage",
                            15000,
                            &None,
                            "  ",
                            None,
                        )
                        .await
                        .is_ok();
                    }
                }
            }
            json_response(
                200,
                json!({"container": name, "exists": exists, "manageInstalled": manage_installed}),
            )
        }
        (Method::POST, ["api", "dtv", "container", "select"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let name = body_str(&body, "container").trim().to_string();
            if !valid_name(&name) {
                return err_response(400, "コンテナ名が不正です");
            }
            if get_instance(&name).await.is_err() {
                return err_response(404, format!("インスタンス {} が見つかりません", name));
            }
            let mut st = read_dtv_state(&cfg);
            let prev = st
                .get("container")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            st.insert("container".into(), json!(name));
            write_dtv_state(&cfg, &st);
            let message = match &prev {
                Some(p) if p == &name => format!("対象コンテナはすでに {} です", name),
                Some(p) => format!("対象コンテナを {} から {} に変更しました", p, name),
                None => format!("対象コンテナを {} に変更しました", name),
            };
            json_response(200, json!({"ok": true, "message": message, "container": name}))
        }
        (Method::POST, ["api", "dtv", "driver", "stream"]) => sse_response(move |tx| async move {
            let (log_tx, log_handle) = sse_log_channel(&tx);
            let log = Some(log_tx);
            log_line(
                &log,
                "=== KonomiTV セットアップ (1/4): px4_drv ドライバのインストール ===",
            );
            let script = dtv_driver_script();
            let result = run_logged("bash", &["-c", &script], 1800000, &log, "  ", None).await;
            drop(log);
            let _ = log_handle.await;
            match result {
                Ok(_) => {
                    let _ = tx.send((
                        "done".to_string(),
                        json!({"message": "ドライバインストール完了 — 続いて「コンテナ作成」を実行してください"}),
                    ));
                }
                Err(e) => {
                    let _ = tx.send(("error".to_string(), json!({"error": e})));
                }
            }
        }),
        (Method::POST, ["api", "dtv", "container", "stream"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => {
                    return sse_response(move |tx| async move {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    })
                }
            };
            sse_response(move |tx| async move {
                let name = body_str(&body, "name").trim().to_string();
                let use_authkey = body
                    .get("useAuthkey")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let authkey = body_str(&body, "authkey")
                    .replace(['\r', '\n'], "")
                    .trim()
                    .to_string();
                let yn = |key: &str| {
                    if body.get(key).and_then(|v| v.as_bool()) == Some(false) {
                        "n"
                    } else {
                        "y"
                    }
                };
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                let result = async {
                    if !valid_name(&name) {
                        return Err("コンテナ名が不正です（英数字と - _ のみ使用可）".to_string());
                    }
                    if use_authkey && authkey.is_empty() {
                        return Err("Tailscale の authkey が入力されていません".to_string());
                    }
                    log_line(
                        &log,
                        format!("=== KonomiTV セットアップ (2/4): コンテナ '{}' の作成 ===", name),
                    );
                    let script = dtv_container_script(&cfg);
                    let env = HashMap::from([
                        ("DTV_NAME".to_string(), name.clone()),
                        (
                            "DTV_USEKEY".to_string(),
                            if use_authkey { "y" } else { "n" }.to_string(),
                        ),
                        ("DTV_AUTHKEY".to_string(), authkey.clone()),
                        ("DTV_SNAPTS".to_string(), yn("snapTailscale").to_string()),
                        ("DTV_USB".to_string(), yn("usbPassthrough").to_string()),
                        ("DTV_SNAPTUNER".to_string(), yn("snapTuner").to_string()),
                    ]);
                    run_logged("bash", &["-c", &script], 3600000, &log, "", Some(&env)).await?;
                    log_line(&log, "タイムゾーンを JST (Asia/Tokyo) に設定中...");
                    match incus_exec(
                        &name,
                        "sudo timedatectl set-timezone Asia/Tokyo",
                        60000,
                        &log,
                        "",
                        None,
                    )
                    .await
                    {
                        Ok(_) => log_line(&log, "タイムゾーン設定完了"),
                        Err(e) => log_line(
                            &log,
                            format!(
                                "WARNING: タイムゾーン設定に失敗しました（作成は継続します）: {}",
                                e
                            ),
                        ),
                    }
                    let mut st = read_dtv_state(&cfg);
                    st.insert("container".into(), json!(name));
                    write_dtv_state(&cfg, &st);
                    Ok::<_, Err>(name.clone())
                }
                .await;
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(name) => {
                        let _ = tx.send((
                            "done".to_string(),
                            json!({"message": format!("コンテナ '{}' の作成完了 — 続いて「アプリインストール」を実行してください", name)}),
                        ));
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::POST, ["api", "dtv", "manage", "stream"]) => {
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => {
                    return sse_response(move |tx| async move {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    })
                }
            };
            sse_response(move |tx| async move {
                let st = read_dtv_state(&cfg);
                let container = {
                    let from_body = body_str(&body, "container").trim().to_string();
                    if !from_body.is_empty() {
                        from_body
                    } else {
                        st.get("container")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string()
                    }
                };
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                let result = async {
                    if container.is_empty() {
                        return Err(
                            "対象コンテナが不明です。先に「コンテナ作成」を実行してください。"
                                .to_string(),
                        );
                    }
                    let inst = get_instance(&container).await?;
                    if inst.get("status").and_then(|v| v.as_str()) != Some("Running") {
                        return Err(format!("コンテナ {} が停止しています", container));
                    }
                    log_line(&log, format!("=== KonomiTV セットアップ (4/4): {} に DTV管理ダッシュボードをインストール ===", container));
                    let cmd = format!("bash <(curl -fsSL {})", DTV_MANAGE_URL);
                    log_line(
                        &log,
                        format!("$ incus exec {} -- bash -c \"{}\"", container, cmd),
                    );
                    incus_exec(&container, &cmd, 1800000, &log, "  ", None).await?;
                    Ok::<_, Err>(container.clone())
                }
                .await;
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(container) => {
                        let _ = tx.send((
                            "done".to_string(),
                            json!({"message": format!("DTV管理ダッシュボードのインストール完了 — 「DTV管理」ボタンが http://{}/ へのリンクに変わりました", container)}),
                        ));
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::POST, ["api", "dtv", "backup", "import"]) => {
            // 大容量でもメモリに載せないよう /tmp の一時ファイルへストリーミング受信する。
            let tmp_path = format!(
                "/tmp/konomitv-backup-import-{}-{:x}.tar.gz",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0),
                std::process::id()
            );
            let receive = async {
                let mut file = tokio::fs::File::create(&tmp_path)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut stream = body.into_data_stream();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| e.to_string())?;
                    file.write_all(&chunk).await.map_err(|e| e.to_string())?;
                }
                file.flush().await.map_err(|e| e.to_string())?;
                Ok::<_, Err>(())
            }
            .await;
            sse_response(move |tx| async move {
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                let result = async {
                    receive?;
                    log_line(&log, "=== KonomiTV バックアップをインポート ===");
                    log_line(&log, "アップロードを受信しました。展開を開始します...");
                    let script = [
                        "set -euo pipefail".to_string(),
                        format!("TMP={:?}", tmp_path),
                        "STAGE=$(mktemp -d /tmp/konomitv-stage.XXXXXXXX)".to_string(),
                        "trap 'rm -rf \"$STAGE\" \"$TMP\"' EXIT".to_string(),
                        "tar -tzf \"$TMP\" >/dev/null".to_string(),
                        "if tar -tzf \"$TMP\" | grep -qE \"(^/|(^|/)\\.\\.(/|$))\"; then echo \"ERROR: 不正なパスが含まれているため中止します\"; exit 1; fi".to_string(),
                        "tar -xzf \"$TMP\" -C \"$STAGE\"".to_string(),
                        "if [ -z \"$(ls -A \"$STAGE\")\" ]; then echo \"ERROR: バックアップデータが含まれていません\"; exit 1; fi".to_string(),
                        "if [ -d \"$STAGE/konomitv-backup\" ] && [ \"$(ls -A \"$STAGE\" | wc -l)\" = 1 ]; then SRC=\"$STAGE/konomitv-backup\"; else SRC=\"$STAGE\"; fi".to_string(),
                        format!("echo \"既存の {}/konomitv-backup を上書きします...\"", cfg.container_data_dir),
                        format!("rm -rf {}/konomitv-backup", cfg.container_data_dir),
                        format!("mkdir -p {}/konomitv-backup", cfg.container_data_dir),
                        format!("cp -a \"$SRC\"/. {}/konomitv-backup/", cfg.container_data_dir),
                        format!("chmod 777 {}/konomitv-backup", cfg.container_data_dir),
                        format!("chown -R 1000000:1000000 {}/konomitv-backup", cfg.container_data_dir),
                        format!("echo \"インポート完了: {}/konomitv-backup\"", cfg.container_data_dir),
                    ]
                    .join("\n");
                    run_logged("bash", &["-c", &script], 1800000, &log, "  ", None).await?;
                    Ok::<_, Err>(())
                }
                .await;
                let _ = std::fs::remove_file(&tmp_path);
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(_) => {
                        let _ = tx.send((
                            "done".to_string(),
                            json!({"message": "バックアップのインポートが完了しました"}),
                        ));
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::POST, ["api", "instances", name, "security"]) => {
            let name = name.to_string();
            let body = match read_body_json(body, 1000000).await {
                Ok(b) => b,
                Err(e) => return err_response(500, e),
            };
            let incus_key = match body_str(&body, "key").as_str() {
                "nesting" => "security.nesting",
                "privileged" => "security.privileged",
                _ => return err_response(400, "key must be one of: nesting, privileged"),
            };
            let enabled = match body.get("enabled").and_then(|v| v.as_bool()) {
                Some(b) => b,
                None => return err_response(400, "enabled must be a boolean"),
            };
            let was_running = incus(&["info", &name])
                .await
                .map(|o| {
                    o.stdout
                        .lines()
                        .any(|l| l.trim_start().starts_with("Status:") && l.contains("RUNNING"))
                })
                .unwrap_or(false);
            let result = if enabled {
                incus(&["config", "set", &name, incus_key, "true"]).await
            } else {
                incus(&["config", "unset", &name, incus_key]).await
            };
            match result {
                Ok(_) => json_response(
                    200,
                    json!({
                        "ok": true,
                        "message": format!("{} {} for {}", incus_key, if enabled { "allowed" } else { "denied" }, name),
                        "running": was_running,
                    }),
                ),
                Err(e) => err_response(500, e),
            }
        }
        (Method::POST, ["api", "server", "update", "stream"]) => {
            sse_response(move |tx| async move {
                let (log_tx, log_handle) = sse_log_channel(&tx);
                let log = Some(log_tx);
                // 本体ソースの更新は debian-UI 側の「反映」(sync-easyincus.sh) で行う。
                // ここでは同梱 incus-setup.sh の再実行 (--skip-pool) と依存更新だけを行う。
                log_line(&log, "Incus セットアップを再実行中...");
                let app_dir = cfg.app_dir.to_string_lossy().into_owned();
                let script = [
                    "set -euo pipefail".to_string(),
                    format!("bash '{}/incus-setup.sh' --skip-pool", app_dir),
                    format!(
                        "cd '{}' && npm install-scripts approve node-pty >/dev/null 2>&1 || true",
                        app_dir
                    ),
                    format!(
                        "cd '{}' && npm install --omit=dev --no-audit --no-fund",
                        app_dir
                    ),
                ]
                .join("\n");
                let result = run_logged("bash", &["-c", &script], 1800000, &log, "", None).await;
                drop(log);
                let _ = log_handle.await;
                match result {
                    Ok(_) => {
                        let _ = tx.send((
                            "done".to_string(),
                            json!({"message": "アップデート完了 — EasyIncus サービスを再起動します"}),
                        ));
                        tokio::spawn(async {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            let _ = std::process::Command::new("systemctl")
                                .args(["restart", "easy-incus"])
                                .spawn();
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(("error".to_string(), json!({"error": e})));
                    }
                }
            })
        }
        (Method::POST, ["api", "server", "reboot"]) => {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = std::process::Command::new("systemctl")
                    .args(["restart", "easy-incus"])
                    .spawn();
            });
            json_response(
                200,
                json!({"ok": true, "message": "EasyIncus service restart scheduled"}),
            )
        }
        (Method::POST, ["api", "terminal", "reset", rest @ ..]) => {
            let joined = rest.join("/");
            let inst_name = percent_decode(&joined);
            let count = terminal::reset_sessions(&state.terminals, &inst_name);
            if count > 0 {
                json_response(
                    200,
                    json!({"ok": true, "message": format!("Terminal session for {} has been reset", inst_name)}),
                )
            } else {
                json_response(
                    200,
                    json!({"ok": true, "message": format!("No active session for {}", inst_name)}),
                )
            }
        }
        (Method::GET, ["api", "terminals"]) => {
            json_response(200, terminal::list_sessions(&state.terminals))
        }
        _ => err_response(404, "Not found"),
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && (bytes[i + 1] as char).is_ascii_hexdigit()
            && (bytes[i + 2] as char).is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("0");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'%'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Node版の `new Date().toISOString().slice(0,19)` 相当（UTC）。
fn chrono_like_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil from days (Howard Hinnant algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}-{:02}-{:02}",
        y, m, d, h, mi, s
    )
}

#[derive(serde::Deserialize)]
struct WsQuery {
    instance: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
    run: Option<String>,
}

async fn ws_handler(
    State(state): State<AppState>,
    Query(q): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if is_cross_site(&headers) {
        return err_response(403, "クロスサイトからの操作は許可されていません");
    }
    let instance = match q.instance {
        Some(i) if !i.is_empty() => i,
        _ => return err_response(400, "instance is required"),
    };
    let cols = q.cols.unwrap_or(80);
    let rows = q.rows.unwrap_or(24);
    let run_cmd = q.run.and_then(|r| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(r.trim_end_matches('='))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    });
    let terminals = state.terminals.clone();
    ws.on_upgrade(move |socket| {
        terminal::handle_socket(socket, terminals, instance, cols, rows, run_cmd)
    })
}

#[tokio::main]
async fn main() {
    let cfg = Arc::new(Config::load());
    let state = AppState {
        cfg: cfg.clone(),
        terminals: terminal::new_terminals(),
        prompt_waiters: Arc::new(Mutex::new(HashMap::new())),
        cached_images: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
        .route("/terminal", get(ws_handler))
        .fallback(dispatch)
        .with_state(state);
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind failed");
    println!(
        "Easy Incus UI running on http://{} (Tailscale Serve経由でのみ外部公開)",
        addr
    );
    axum::serve(listener, app).await.expect("server error");
}
