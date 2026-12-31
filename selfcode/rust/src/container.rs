// コンテナ連携 (Incus / Docker) と再起動・アップデート。server.js の該当部と互換。

use crate::*;
use axum::{body::Bytes, extract::State, Json};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

// OpenCode Desktop (.deb 等) の /usr/bin/opencode は GUI アプリ (Rune 製) で CLI TUI ではない。
// 同名バイナリを CLI と誤認すると「opencode」ボタンが GUI を起動してしまい、ターミナルに
// "rune: no GPU: ..." というエラーが出る。--version の出力で判別する
// (CLI: "opencode v2.x.y" / Desktop: "opencode-rune 2.x.y (stable)")。
// 判定できない場合は従来どおり CLI として扱う（isOpencodeDesktopBin 相当）。
fn is_opencode_desktop_bin(bin: &Path) -> bool {
    use std::collections::HashMap;
    use std::io::Read;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let mut key = bin.to_string_lossy().to_string();
    if let Ok(m) = std::fs::metadata(bin) {
        let mtime_ms = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        key = format!("{}|{}|{}", key, mtime_ms, m.len());
    }
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache.lock().unwrap().get(&key) {
        return *v;
    }
    let mut result = false;
    let spawned = std::process::Command::new(bin)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = spawned {
        let mut stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(out) = stdout.as_mut() {
                let _ = out.read_to_end(&mut buf);
            }
            buf
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5000);
        let mut finished = false;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    finished = true;
                    break;
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        if finished {
            if let Ok(buf) = reader.join() {
                result = String::from_utf8_lossy(&buf).to_lowercase().contains("rune");
            }
        }
    }
    cache.lock().unwrap().insert(key, result);
    result
}

// 実行バイナリを PATH と既知の絶対パスから探す（findBin 相当）。
// systemd サービスでは PATH に /snap/bin が含まれないことがあるため、
// snap 版 incus なども見つけられるようにする。
pub fn find_bin(st: &Shared, name: &str, path_str: Option<&str>, extra_home: Option<&str>) -> Option<String> {
    // opencode については Desktop の GUI バイナリを CLI として扱わない
    // (Desktop のみの場合は「未インストール」扱いになり、CLI の導入フローに進む)
    let is_opencode_name = Path::new(name).file_name().map(|n| n == "opencode").unwrap_or(false);
    // 絶対パス指定はその実体を確認する
    if name.starts_with('/') {
        let p = Path::new(name);
        return if is_executable(p) && !(is_opencode_name && is_opencode_desktop_bin(p)) {
            Some(name.to_string())
        } else {
            None
        };
    }
    let path_env = path_str.map(|s| s.to_string()).unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    let mut candidates: Vec<PathBuf> = path_env
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(name))
        .collect();
    let homes: Vec<String> = [Some(home_dir().to_string_lossy().to_string()), extra_home.map(|s| s.to_string())]
        .into_iter()
        .flatten()
        .collect();
    match name {
        "incus" => candidates.extend(["/snap/bin/incus", "/usr/bin/incus", "/usr/local/bin/incus"].iter().map(PathBuf::from)),
        "docker" => candidates.extend(["/usr/bin/docker", "/usr/local/bin/docker", "/snap/bin/docker"].iter().map(PathBuf::from)),
        "opencode" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".opencode/bin/opencode"));
            }
            candidates.push(PathBuf::from("/usr/local/bin/opencode"));
        }
        "agy" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".local/bin/agy"));
            }
            candidates.extend(["/usr/local/bin/agy", "/usr/bin/agy"].iter().map(PathBuf::from));
        }
        "copilot" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".local/bin/copilot"));
            }
            candidates.extend(["/usr/local/bin/copilot", "/usr/bin/copilot"].iter().map(PathBuf::from));
        }
        "kilo" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".kilo/bin/kilo"));
                candidates.push(Path::new(h).join(".local/bin/kilo"));
            }
            candidates.extend(["/usr/local/bin/kilo", "/usr/bin/kilo"].iter().map(PathBuf::from));
        }
        "beacon" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".local/bin/beacon"));
            }
            candidates.push(PathBuf::from("/usr/local/bin/beacon"));
            candidates.push(st.cfg.beacon_bin_dir.join("beacon"));
            candidates.push(PathBuf::from("/opt/beacon/bin/beacon"));
            candidates.push(PathBuf::from("/usr/bin/beacon"));
        }
        "hermes" => {
            for h in &homes {
                candidates.push(Path::new(h).join(".local/bin/hermes"));
                candidates.push(Path::new(h).join(".hermes/bin/hermes"));
            }
            candidates.extend(["/usr/local/bin/hermes", "/usr/bin/hermes"].iter().map(PathBuf::from));
        }
        _ => {}
    }
    candidates
        .into_iter()
        .find(|c| is_executable(c) && !(is_opencode_name && is_opencode_desktop_bin(c)))
        .map(|c| c.to_string_lossy().to_string())
}

pub fn container_bin(st: &Shared, runtime: &str) -> String {
    let name = if runtime == "docker" { "docker" } else { "incus" };
    find_bin(st, name, None, None).unwrap_or_else(|| name.to_string())
}

pub fn container_exec_args(st: &Shared, runtime: &str, name: &str, tty: bool) -> Vec<String> {
    let beacon = format!("BEACON_DATA_DIR={}", st.cfg.beacon_data_dir.display());
    if runtime == "docker" {
        let mut a = vec!["exec".to_string()];
        if tty {
            a.push("-it".to_string());
        } else {
            a.push("-i".to_string());
        }
        a.extend(["-w".into(), "/".into(), "-e".into(), beacon, name.to_string()]);
        a
    } else {
        let mut a = vec!["exec".to_string()];
        if tty {
            a.push("-t".to_string());
        }
        a.extend(["--cwd".into(), "/".into(), "--env".into(), beacon, name.to_string(), "--".into()]);
        a
    }
}

// コンテナ内でコマンドを実行して完了を待つ（runContainer 相当）
pub async fn run_container(
    st: &Shared,
    cmd_args: &[&str],
    timeout_ms: u64,
    input: Option<Vec<u8>>,
) -> ApiResult<CmdOut> {
    let ctx = st.container().ok_or_else(|| ApiError::msg("no container selected"))?;
    run_container_in(st, &ctx, cmd_args, timeout_ms, input).await
}

pub async fn run_container_in(
    st: &Shared,
    ctx: &ContainerCtx,
    cmd_args: &[&str],
    timeout_ms: u64,
    input: Option<Vec<u8>>,
) -> ApiResult<CmdOut> {
    let bin = container_bin(st, &ctx.runtime);
    let mut args = container_exec_args(st, &ctx.runtime, &ctx.name, false);
    args.extend(cmd_args.iter().map(|s| s.to_string()));
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let r = run_out(&bin, &arg_refs, timeout_ms, None, None, input).await?;
    if r.code != 0 {
        let msg = r.err().trim().to_string();
        return Err(ApiError::msg(if msg.is_empty() {
            format!("exit code {}", r.code)
        } else {
            msg
        }));
    }
    Ok(r)
}

pub async fn list_containers(st: &Shared) -> Value {
    let mut result = Vec::new();
    let mut errors = Vec::new();
    if let Some(incus) = find_bin(st, "incus", None, None) {
        match run_cmd(&incus, &["list", "--format", "json"], 15000).await {
            Ok(out) => {
                let arr: Value = serde_json::from_slice(&out).unwrap_or(json!([]));
                if let Some(items) = arr.as_array() {
                    for c in items {
                        if c.get("status").and_then(|v| v.as_str()) == Some("Running") {
                            result.push(json!({"name": c.get("name"), "runtime": "incus"}));
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("Incus: {}", e.message)),
        }
    } else {
        errors.push("Incus: incus コマンドが見つかりません（PATH に /snap/bin を追加するか、Incus をインストールしてください）".to_string());
    }
    if let Some(docker) = find_bin(st, "docker", None, None) {
        match run_cmd(&docker, &["ps", "--format", "{{.Names}}"], 8000).await {
            Ok(out) => {
                for line in String::from_utf8_lossy(&out).lines() {
                    let n = line.trim();
                    if !n.is_empty() {
                        result.push(json!({"name": n, "runtime": "docker"}));
                    }
                }
            }
            Err(e) => errors.push(format!("Docker: {}", e.message)),
        }
    }
    json!({"containers": result, "errors": errors})
}

pub async fn container_tree(st: &Shared, rel_dir: &str, show_hidden: bool) -> ApiResult<Value> {
    let dir = if rel_dir.is_empty() { "/" } else { rel_dir };
    let r = run_container(st, &["ls", "-1Ap", dir], 30000, None).await?;
    let hidden = hidden_names();
    let mut entries = Vec::new();
    for line in r.out().lines() {
        if line.is_empty() {
            continue;
        }
        let is_dir = line.ends_with('/');
        let name = if is_dir { &line[..line.len() - 1] } else { line };
        if !show_hidden && (name.starts_with('.') || hidden.contains(name)) {
            continue;
        }
        entries.push(json!({
            "name": name,
            "type": if is_dir { "dir" } else { "file" },
            "path": if rel_dir.is_empty() { name.to_string() } else { format!("{}/{}", rel_dir, name) },
        }));
    }
    entries.sort_by(|a, b| {
        let (ta, tb) = (a["type"].as_str().unwrap_or(""), b["type"].as_str().unwrap_or(""));
        if ta == tb {
            a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or(""))
        } else if ta == "dir" {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    });
    Ok(json!({"path": rel_dir, "entries": entries}))
}

pub async fn list(State(st): State<Shared>) -> Json<Value> {
    Json(list_containers(&st).await)
}

pub async fn select(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let name = js_string(&b["name"]);
    let runtime_raw = js_string(&b["runtime"]);
    // 旧フロント互換: "lxd" は "incus" として扱う
    let runtime = if runtime_raw == "lxd" { "incus".to_string() } else { runtime_raw };
    if name.is_empty() || (runtime != "incus" && runtime != "docker") {
        return Err(ApiError::new(400, "name and runtime required"));
    }
    let containers = list_containers(&st).await;
    let found = containers["containers"]
        .as_array()
        .map(|a| {
            a.iter().any(|c| {
                c["name"].as_str() == Some(&name) && c["runtime"].as_str() == Some(&runtime)
            })
        })
        .unwrap_or(false);
    if !found {
        return Err(ApiError::new(404, "コンテナが見つからないか、稼働していません"));
    }
    *st.container.lock().unwrap() = Some(ContainerCtx {
        name: name.clone(),
        runtime: runtime.clone(),
        shell: "sh".to_string(),
    });
    if let Ok(r) = run_container(&st, &["sh", "-c", "command -v bash"], 8000, None).await {
        if !r.out().trim().is_empty() {
            if let Some(c) = st.container.lock().unwrap().as_mut() {
                c.shell = "bash -l".to_string();
            }
        }
    }
    terminal::kill_all(&st);
    Ok(Json(json!({"ok": true, "container": {"name": name, "runtime": runtime}})))
}

pub async fn exit(State(st): State<Shared>) -> Json<Value> {
    *st.container.lock().unwrap() = None;
    terminal::kill_all(&st);
    Json(json!({"ok": true}))
}

pub async fn restart(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    println!("[selfcode] restart requested: {}", st.cfg.restart_cmd);
    let r = run_out("sh", &["-c", &st.cfg.restart_cmd], 120000, None, None, None).await?;
    if r.code != 0 {
        return Err(ApiError::msg(format!(
            "再起動に失敗しました (exit {}): {}",
            r.code,
            format!("{}{}", r.out(), r.err()).trim()
        )));
    }
    Ok(Json(json!({"ok": true})))
}

pub async fn update(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let force = b["force"].as_bool().unwrap_or(false);
    println!("[selfcode] update requested{}", if force { " (force)" } else { "" });
    let url = env_or(
        "SELFCODE_UPDATE_URL",
        "https://raw.githubusercontent.com/hirogura/selfcode/main/install-selfcode.sh",
    );
    let script = format!(
        "set -e\ngit config --global --add safe.directory '{}' >/dev/null 2>&1 || true\nupdate_tmp=\"$(mktemp /tmp/selfcode-install-XXXXXX.sh)\"\ntrap 'rm -f \"$update_tmp\"' EXIT\ncurl -fsSL {} -o \"$update_tmp\"\nbash \"$update_tmp\"{}\n",
        st.cfg.exe_dir.display(),
        shq(&url),
        if force { " --force" } else { "" }
    );
    match run_cmd("bash", &["-c", &script], st.cfg.update_timeout_ms).await {
        Ok(out) => {
            let log = String::from_utf8_lossy(&out).trim().to_string();
            println!("[selfcode] update finished");
            Ok(Json(json!({"ok": true, "log": log, "force": force})))
        }
        Err(e) => {
            let msg = e.message;
            let lower = msg.to_lowercase();
            let need_force = !force
                && (lower.contains("would be overwritten")
                    || lower.contains("local changes")
                    || lower.contains("stash them")
                    || lower.contains("your local changes"));
            Err(ApiError {
                status: axum::http::StatusCode::from_u16(if need_force { 409 } else { 500 }).unwrap(),
                message: format!("アップデートに失敗しました: {}", msg),
                extra: json!({"needForce": need_force}),
            })
        }
    }
}
