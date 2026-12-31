use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
}

pub struct Config {
    pub port: u16,
    pub oo_port: u16,
    pub web_port: u16,
    pub root_dir: PathBuf,
    pub onlyoffice_url: String,
    pub onlyoffice_secret: String,
    pub public_url: String,
    pub base_dir: PathBuf,
    pub server_dir: PathBuf,
    pub public_dir: PathBuf,
    pub version: String,
}

pub struct ShOutput {
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug)]
pub struct ShError {
    pub stdout: String,
    pub stderr: String,
    pub message: String,
}

impl std::fmt::Display for ShError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for ShError {}

pub async fn sh(cmd: &str, args: &[&str], timeout_ms: u64) -> Result<ShOutput, ShError> {
    sh_env(cmd, args, timeout_ms, None, None).await
}

pub async fn sh_env(
    cmd: &str,
    args: &[&str],
    timeout_ms: u64,
    cwd: Option<&Path>,
    envs: Option<&[(String, String)]>,
) -> Result<ShOutput, ShError> {
    let mut c = tokio::process::Command::new(cmd);
    c.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    if let Some(envs) = envs {
        for (k, v) in envs {
            c.env(k, v);
        }
    }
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
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(ShOutput { stdout, stderr })
    } else {
        Err(ShError {
            message: format!(
                "Command failed: {} {} ({})",
                cmd,
                args.join(" "),
                out.status
            ),
            stdout,
            stderr,
        })
    }
}

pub fn send_err(status: u16, msg: impl Into<String>) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (code, Json(json!({"success": false, "error": msg.into()}))).into_response()
}

pub fn safe_resolve(cfg: &Config, p: &str) -> Result<PathBuf, (u16, String)> {
    let abs = normalize_join(&cfg.root_dir, p);
    let rel = pathdiff(&cfg.root_dir, &abs);
    if rel == ".." || rel.starts_with("../") {
        return Err((400, "Invalid path".to_string()));
    }
    Ok(abs)
}

pub fn normalize_join(root: &Path, p: &str) -> PathBuf {
    let cand = if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        root.join(p)
    };
    let mut out = PathBuf::new();
    for comp in cand.components() {
        use std::path::Component::*;
        match comp {
            RootDir => out.push("/"),
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            Normal(s) => out.push(s),
            Prefix(_) => {}
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

pub fn pathdiff(root: &Path, abs: &Path) -> String {
    match abs.strip_prefix(root) {
        Ok(r) => r.to_string_lossy().replace('\\', "/"),
        Err(_) => {
            // root の外: 先頭が一致する分を除き ../ を付ける簡易版
            let rc: Vec<_> = root.components().collect();
            let ac: Vec<_> = abs.components().collect();
            let mut i = 0;
            while i < rc.len() && i < ac.len() && rc[i] == ac[i] {
                i += 1;
            }
            let mut parts: Vec<String> = (0..(rc.len() - i)).map(|_| "..".to_string()).collect();
            for c in &ac[i..] {
                parts.push(c.as_os_str().to_string_lossy().to_string());
            }
            parts.join("/")
        }
    }
}

pub fn to_rel(cfg: &Config, abs: &Path) -> String {
    pathdiff(&cfg.root_dir, abs)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn os_is_arch() -> bool {
    if let Ok(txt) = std::fs::read_to_string("/etc/os-release") {
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k == "ID" || k == "ID_LIKE" {
                    let v = v.trim().trim_matches('"').to_lowercase();
                    if v.split_whitespace().any(|w| w == "arch" || w == "cachyos") {
                        return true;
                    }
                }
            }
        }
    }
    Path::new("/usr/bin/pacman").exists()
}

pub async fn pkg_install(pkgs: &[&str], timeout_ms: u64) -> Result<(), ShError> {
    if os_is_arch() {
        let mut args: Vec<&str> = vec!["-S", "--needed", "--noconfirm"];
        args.extend(pkgs.iter().copied());
        sh("pacman", &args, timeout_ms).await?;
    } else {
        sh("apt-get", &["update"], 600_000).await?;
        let cmd = format!(
            "DEBIAN_FRONTEND=noninteractive apt-get install -y {}",
            pkgs.join(" ")
        );
        sh("bash", &["-c", &cmd], timeout_ms).await?;
    }
    Ok(())
}

pub fn pkg_install_hint(pkg: &str) -> String {
    if os_is_arch() {
        format!("sudo pacman -S {}", pkg)
    } else {
        format!("sudo apt install {}", pkg)
    }
}

/// 既存 server.js（生成物）から設定値を読む。値は呼び出し側でログに出さないこと。
pub fn read_legacy_server_js(server_dir: &Path) -> LegacySettings {
    let mut s = LegacySettings::default();
    let Ok(src) = std::fs::read_to_string(server_dir.join("server.js")) else {
        return s;
    };
    let grab = |re_pat: &str| -> Option<String> {
        // 簡易抽出: パターンは "KEY || 'VALUE'" 形式
        let idx = src.find(re_pat)?;
        let rest = &src[idx + re_pat.len()..];
        let end = rest.find('\'')?;
        Some(rest[..end].to_string())
    };
    s.port = grab("process.env.PORT || '").and_then(|v| v.parse().ok());
    s.oo_port = grab("process.env.ONLYOFFICE_PORT || '").and_then(|v| v.parse().ok());
    s.root_dir = grab("process.env.ROOT_DIR || '");
    s.onlyoffice_secret = grab("process.env.ONLYOFFICE_SECRET || '");
    s
}

#[derive(Default)]
pub struct LegacySettings {
    pub port: Option<u16>,
    pub oo_port: Option<u16>,
    pub root_dir: Option<String>,
    pub onlyoffice_secret: Option<String>,
}

pub fn env_or(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}
