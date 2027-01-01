use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
}

pub struct Config {
    pub port: u16,
    pub base_dir: PathBuf, // templates/static/novnc のある配置先
    pub primary_home: PathBuf,
    pub workspace: PathBuf,
    pub app_dir: PathBuf,
    pub vm_dir: PathBuf,
}

pub fn env_or(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub fn primary_home() -> PathBuf {
    if let Some(h) = env_or("CACHY_PRIMARY_HOME") {
        return PathBuf::from(h);
    }
    // uid 1000 のホームを /etc/passwd から解決する (root 実行対策)
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 6 && f[2] == "1000" {
                return PathBuf::from(f[5]);
            }
        }
    }
    PathBuf::from(env_or("HOME").unwrap_or_else(|| "/root".into()))
}

pub struct CmdOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub async fn run(cmd: &str, args: &[&str]) -> CmdOut {
    run_timeout(cmd, args, 120_000).await
}

pub async fn run_timeout(cmd: &str, args: &[&str], timeout_ms: u64) -> CmdOut {
    let child = tokio::process::Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            return CmdOut {
                code: -1,
                stdout: String::new(),
                stderr: format!("{}: {}", cmd, e),
            }
        }
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms.max(1)), child.wait_with_output()).await {
        Ok(Ok(out)) => CmdOut {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        },
        Ok(Err(e)) => CmdOut { code: -1, stdout: String::new(), stderr: e.to_string() },
        Err(_) => CmdOut {
            code: -1,
            stdout: String::new(),
            stderr: format!("Command timed out: {} {}", cmd, args.join(" ")),
        },
    }
}

/// virsh -c qemu:///system の実行。失敗時は stderr を含む Err。
pub async fn virsh(args: &[&str]) -> Result<String, String> {
    let mut full: Vec<&str> = vec!["-c", "qemu:///system"];
    full.extend_from_slice(args);
    let out = run("virsh", &full).await;
    if out.code == 0 {
        Ok(out.stdout)
    } else {
        Err(out.stderr.trim().to_string())
    }
}

pub fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub fn json_ok(v: Value) -> Response {
    Json(v).into_response()
}

/// Flask の flash 相当。テンプレート側 get_flashed_messages(with_categories=true) 互換。
static FLASHES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub fn flash(msg: &str, category: &str) {
    if let Ok(mut f) = FLASHES.lock() {
        f.push((category.to_string(), msg.to_string()));
    }
}

fn take_flashes() -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(mut f) = FLASHES.lock() {
        for (cat, msg) in f.drain(..) {
            out.push(json!([cat, msg]));
        }
    }
    out
}

/// サイドバー用 VM 一覧 (2 秒キャッシュ)。base.html が sidebar_vms を使う。
static SIDEBAR: Mutex<(f64, Vec<Value>)> = Mutex::new((0.0, Vec::new()));

pub async fn sidebar_vms() -> Vec<Value> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if let Ok(c) = SIDEBAR.lock() {
        if now - c.0 < 2.0 {
            return c.1.clone();
        }
    }
    let vms = crate::vm::list_vms().await.unwrap_or_default();
    if let Ok(mut c) = SIDEBAR.lock() {
        c.0 = now;
        c.1 = vms.clone();
    }
    vms
}

/// Jinja2 テンプレート (templates/) を minijinja で描画する。
/// url_for / get_flashed_messages は Flask 互換の関数として提供する。
tokio::task_local! {
    pub static REQUEST_PATH: String;
}

pub async fn render(cfg: &Config, name: &str, mut ctx: Value) -> Response {
    if let Value::Object(ref mut map) = ctx {
        map.insert("sidebar_vms".into(), json!(sidebar_vms().await));
        // Flask の request.endpoint / request.path 互換 (base.html の active 判定用)
        let path = REQUEST_PATH.try_with(|p| p.clone()).unwrap_or_default();
        let endpoint = match path.as_str() {
            "/" => "index",
            "/vm/create" => "vm_create",
            _ => "",
        };
        map.entry("request".to_string())
            .or_insert_with(|| json!({ "endpoint": endpoint, "path": path }));
    }
    let templates_dir = cfg.base_dir.join("templates");
    let mut env = minijinja::Environment::new();
    env.set_loader(minijinja::path_loader(&templates_dir));
    // url_for の戻り値は Flask と同様にエスケープしない ("/" が &#x2f; になると
    // CSS/JS が読み込めず画面が白くなるため safe 文字列で返す)。
    env.add_function("url_for", |endpoint: String, kwargs: minijinja::value::Kwargs| {
        let url = match endpoint.as_str() {
            "index" => "/".to_string(),
            "static" => {
                let filename: String = kwargs.get("filename").unwrap_or_default();
                format!("/static/{}", filename)
            }
            other => format!("/{}", other),
        };
        minijinja::Value::from_safe_string(url)
    });
    env.add_filter("tojson", |v: minijinja::Value| {
        minijinja::Value::from_safe_string(
            serde_json::to_string(&v).unwrap_or_else(|_| "null".to_string()),
        )
    });
    env.add_function("get_flashed_messages", |kwargs: minijinja::value::Kwargs| {
        let _ = kwargs;
        minijinja::Value::from_serialize(take_flashes())
    });
    match env.get_template(name).and_then(|t| t.render(&ctx)) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            eprintln!("template render error {}: {:#}", name, e);
            (StatusCode::INTERNAL_SERVER_ERROR, format!("template error: {}", e)).into_response()
        }
    }
}

pub type FormMap = HashMap<String, Vec<String>>;

pub fn form_get<'a>(form: &'a FormMap, key: &str) -> Option<&'a str> {
    form.get(key).and_then(|v| v.first()).map(|s| s.as_str())
}

pub fn form_get_or<'a>(form: &'a FormMap, key: &str, default: &'a str) -> &'a str {
    form_get(form, key).unwrap_or(default)
}

pub fn parse_form(body: &[u8]) -> FormMap {
    let mut map: FormMap = HashMap::new();
    for pair in String::from_utf8_lossy(body).split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.entry(url_decode(k)).or_default().push(url_decode(v));
    }
    map
}

pub fn url_decode(s: &str) -> String {
    let bytes = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(n) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// roxmltree で子孫要素をタグ名で探す補助。
pub fn find_descendant<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<roxmltree::Node<'a, 'a>> {
    node.descendants().find(|n| n.has_tag_name(tag))
}

pub fn find_all_descendants<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Vec<roxmltree::Node<'a, 'a>> {
    node.descendants().filter(|n| n.has_tag_name(tag)).collect()
}

pub fn child<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|n| n.has_tag_name(tag))
}

pub fn attr(node: roxmltree::Node, name: &str) -> String {
    node.attribute(name).unwrap_or("").to_string()
}

pub fn detect_distro() -> &'static str {
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default().to_lowercase();
    if os.contains("arch") || os.contains("cachyos") || os.contains("manjaro") {
        "arch"
    } else if os.contains("debian") || os.contains("ubuntu") {
        "debian"
    } else {
        "unknown"
    }
}

pub fn file_exists(p: &Path) -> bool {
    p.exists()
}
