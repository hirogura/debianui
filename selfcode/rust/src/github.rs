// GitHub 連携。設定はサーバー側 JSON に保存し、トークンをブラウザに返さない。

use crate::container::*;
use crate::*;
use axum::{body::Bytes, extract::{Path as AxumPath, State}, Json};
use serde_json::{json, Value};
use std::path::Path;

pub fn default_cfg() -> Value {
    json!({
        "active": 0,
        "settings": [
            {"username": "", "token": "", "repos": []},
            {"username": "", "token": "", "repos": []}
        ]
    })
}

fn normalize(d: &Value) -> Value {
    let mk = |x: &Value| -> Value {
        let mut o = json!({
            "username": js_string(&x["username"]),
            "token": js_string(&x["token"]),
            "repos": if x["repos"].is_array() { x["repos"].clone() } else { json!([]) },
        });
        if !x["commitName"].is_null() {
            o["commitName"] = json!(js_string(&x["commitName"]));
        }
        if !x["commitEmail"].is_null() {
            o["commitEmail"] = json!(js_string(&x["commitEmail"]));
        }
        o
    };
    let mut settings = vec![
        mk(&d["settings"][0]),
        mk(&d["settings"][1]),
    ];
    if !d["settings"].is_array()
        && (!js_string(&d["username"]).is_empty()
            || !js_string(&d["token"]).is_empty()
            || d["repos"].as_array().map(|a| !a.is_empty()).unwrap_or(false))
    {
        settings[0] = mk(d);
    }
    let active = match d["active"].as_i64() {
        Some(0) => 0,
        Some(1) => 1,
        _ => 0,
    };
    json!({"active": active, "settings": settings})
}

pub async fn load_config(st: &Shared) {
    if let Ok(raw) = tokio::fs::read(st.cfg.github_config()).await {
        if let Ok(d) = serde_json::from_slice::<Value>(&raw) {
            *st.github.lock().unwrap() = normalize(&d);
        }
    }
}

async fn save_config(st: &Shared) -> ApiResult<()> {
    let file = st.cfg.github_config();
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let data = serde_json::to_string_pretty(&*st.github.lock().unwrap()).unwrap();
    tokio::fs::write(&file, data).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn cur(st: &Shared) -> Value {
    let cfg = st.github.lock().unwrap();
    let active = cfg["active"].as_u64().unwrap_or(0) as usize;
    cfg["settings"][active].clone()
}

fn update_cur<F: FnOnce(&mut Value)>(st: &Shared, f: F) {
    let mut cfg = st.github.lock().unwrap();
    let active = cfg["active"].as_u64().unwrap_or(0) as usize;
    f(&mut cfg["settings"][active]);
}

async fn gh_api(st: &Shared, path: &str) -> ApiResult<Value> {
    let c = cur(st);
    let token = js_string(&c["token"]);
    if token.is_empty() {
        return Err(ApiError::new(400, "GitHub トークンが設定されていません"));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| ApiError::msg(e.to_string()))?;
    let res = client
        .get(format!("https://api.github.com{}", path))
        .header("authorization", format!("Bearer {}", token))
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "selfcode")
        .header("x-github-api-version", "2022-11-28")
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("GitHub API に接続できません: {}", e)))?;
    let status = res.status().as_u16();
    let data: Value = res.json().await.unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let msg = data["message"].as_str().map(|s| s.to_string()).unwrap_or_else(|| format!("GitHub API {}", status));
        return Err(ApiError::new(status, msg));
    }
    Ok(data)
}

fn git_auth_args(st: &Shared, url: &str) -> Vec<String> {
    let c = cur(st);
    let token = js_string(&c["token"]);
    if token.is_empty() || !url.contains("github.com") {
        return Vec::new();
    }
    use base64::Engine;
    let user = {
        let u = js_string(&c["username"]);
        if u.is_empty() { "x-access-token".to_string() } else { u }
    };
    let auth = format!(
        "basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", user, token))
    );
    vec![
        "-c".into(),
        "credential.helper=".into(),
        "-c".into(),
        "core.askPass=true".into(),
        "-c".into(),
        format!("http.extraheader=AUTHORIZATION: {}", auth),
    ]
}

fn git_bin(st: &Shared) -> String {
    if let Some(f) = find_bin(st, "git", None, None) {
        return f;
    }
    for c in ["/usr/bin/git", "/usr/local/bin/git", "/snap/bin/git", "/opt/homebrew/bin/git"] {
        if Path::new(c).exists() {
            return c.to_string();
        }
    }
    "git".to_string()
}

pub struct GitOut {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

async fn run_git_spawn(st: &Shared, cwd: &Path, args: &[String], timeout_ms: u64) -> GitOut {
    let mut full: Vec<String> = vec!["-c".into(), "safe.directory=*".into()];
    full.extend(args.iter().cloned());
    let refs: Vec<&str> = full.iter().map(|s| s.as_str()).collect();
    let mut env = process_env();
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("GIT_ASKPASS".into(), "true".into());
    match run_out(&git_bin(st), &refs, timeout_ms, Some(&env), Some(cwd), None).await {
        Ok(r) => GitOut { code: r.code, stdout: r.out(), stderr: r.err() },
        Err(e) => {
            let msg = if e.message.contains("No such file") {
                "git コマンドが見つかりません。サーバー側で git をインストールするか、PATH を確認してください".to_string()
            } else {
                e.message
            };
            GitOut { code: -1, stdout: String::new(), stderr: msg }
        }
    }
}

async fn run_git_in_container(st: &Shared, args: &[String], timeout_ms: u64) -> GitOut {
    let Some(ctx) = st.container() else {
        return GitOut { code: -1, stdout: String::new(), stderr: "no container selected".into() };
    };
    let mut full: Vec<String> = container_exec_args(st, &ctx.runtime, &ctx.name, false);
    full.push("git".into());
    full.push("-c".into());
    full.push("safe.directory=*".into());
    full.extend(args.iter().cloned());
    let refs: Vec<&str> = full.iter().map(|s| s.as_str()).collect();
    match run_out(&container_bin(st, &ctx.runtime), &refs, timeout_ms, None, None, None).await {
        Ok(r) => GitOut { code: r.code, stdout: r.out(), stderr: r.err() },
        Err(e) => GitOut { code: -1, stdout: String::new(), stderr: e.message },
    }
}

async fn git_origin_url(st: &Shared, rel_dir: &str) -> String {
    let args: Vec<String> = ["-C", rel_dir, "config", "--get", "remote.origin.url"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if st.container().is_some() {
        run_git_in_container(st, &args, 10000).await.stdout.trim().to_string()
    } else {
        match st.cfg.resolve_rel(rel_dir) {
            Ok(dir) => {
                let a: Vec<String> = ["config", "--get", "remote.origin.url"].iter().map(|s| s.to_string()).collect();
                run_git_spawn(st, &dir, &a, 10000).await.stdout.trim().to_string()
            }
            Err(_) => String::new(),
        }
    }
}

async fn run_git(st: &Shared, rel_dir: &str, args: &[&str], timeout_ms: u64) -> GitOut {
    let origin = git_origin_url(st, rel_dir).await;
    let auth = git_auth_args(st, &origin);
    if st.container().is_some() {
        let mut full = auth;
        full.push("-C".into());
        full.push(rel_dir.to_string());
        full.extend(args.iter().map(|s| s.to_string()));
        run_git_in_container(st, &full, timeout_ms).await
    } else {
        match st.cfg.resolve_rel(rel_dir) {
            Ok(dir) => {
                let mut full = auth;
                full.extend(args.iter().map(|s| s.to_string()));
                run_git_spawn(st, &dir, &full, timeout_ms).await
            }
            Err(e) => GitOut { code: -1, stdout: String::new(), stderr: e.message },
        }
    }
}

fn parse_status_file_line(line: &str) -> Value {
    let mut f = if line.len() > 3 { line[3..].to_string() } else { String::new() };
    if let Some(i) = f.find(" -> ") {
        f = f[i + 4..].to_string();
    }
    if f.starts_with('"') && f.ends_with('"') && f.len() >= 2 {
        if let Ok(v) = serde_json::from_str::<Value>(&f) {
            if let Some(s) = v.as_str() {
                f = s.to_string();
            }
        } else {
            f = f[1..f.len() - 1].to_string();
        }
    }
    let code = line.get(..2).unwrap_or("").trim();
    json!({"code": if code.is_empty() { "?" } else { code }, "path": f})
}

async fn repo_git_status(st: &Shared, rel_dir: &str) -> ApiResult<Value> {
    let r = run_git(st, rel_dir, &["status", "-sb"], 30000).await;
    if r.code != 0 {
        let msg = if !r.stderr.trim().is_empty() { r.stderr.trim() } else if !r.stdout.trim().is_empty() { r.stdout.trim() } else { "git status failed" };
        return Err(ApiError::msg(msg.to_string()));
    }
    let mut branch = String::new();
    let (mut ahead, mut behind) = (0i64, 0i64);
    let mut files = Vec::new();
    for (i, line) in r.stdout.lines().enumerate() {
        if i == 0 {
            let first = line.trim();
            if let Some(rest0) = first.strip_prefix("## ") {
                let mut rest = rest0.to_string();
                if let Some(b) = rest
                    .strip_prefix("No commits yet on ")
                    .or_else(|| rest.strip_prefix("Initial commit on "))
                {
                    branch = b.split_whitespace().next().unwrap_or("").to_string();
                    rest = String::new();
                } else if let Some(idx) = rest.find("...") {
                    branch = rest[..idx].trim().to_string();
                    rest = rest[idx + 3..].to_string();
                } else {
                    branch = rest.split_whitespace().next().unwrap_or(&rest).to_string();
                    rest = String::new();
                }
                if let (Some(s), Some(e)) = (rest.rfind('['), rest.rfind(']')) {
                    if e > s {
                        for part in rest[s + 1..e].split(',') {
                            let p = part.trim();
                            if let Some(n) = p.strip_prefix("ahead ") {
                                ahead = n.parse().unwrap_or(0);
                            }
                            if let Some(n) = p.strip_prefix("behind ") {
                                behind = n.parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
        } else if !line.trim().is_empty() {
            files.push(parse_status_file_line(line.trim_end()));
        }
    }
    let dirty = files.len();
    Ok(json!({"branch": branch, "ahead": ahead, "behind": behind, "dirty": dirty, "files": files}))
}

async fn remote_default_branch(st: &Shared, rel_dir: &str) -> String {
    let r = run_git(st, rel_dir, &["ls-remote", "--symref", "origin", "HEAD"], 30000).await;
    if r.code != 0 {
        return String::new();
    }
    for line in r.stdout.lines() {
        if let Some(rest) = line.strip_prefix("ref:") {
            let rest = rest.trim();
            if let Some(b) = rest.strip_prefix("refs/heads/") {
                return b.split_whitespace().next().unwrap_or("").to_string();
            }
        }
    }
    String::new()
}

fn parse_delete_merged(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        for prefix in ["Would delete branch ", "Deleted branch "] {
            if let Some(rest) = line.trim().strip_prefix(prefix) {
                if let Some((name, _)) = rest.split_once(" (was ") {
                    out.push(name.trim_end_matches('.').to_string());
                }
            }
        }
    }
    out
}

fn delete_merged_unsupported(r: &GitOut) -> bool {
    let t = format!("{}\n{}", r.stdout, r.stderr).to_lowercase();
    t.contains("unknown option")
        || t.contains("delete-merged")
        || t.contains("not a valid")
        || t.contains("not a git")
        || t.contains("invalid")
}

fn repo_id() -> String {
    format!("r-{}-{:08x}", to_base36_pub(now_ms()), rand_u32())
}

fn to_base36_pub(n: i64) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut s = Vec::new();
    let mut n = n;
    while n > 0 {
        s.push(digits[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

fn sanitize_rel(p: &str) -> ApiResult<()> {
    if p.split('/').any(|x| x == "..") {
        return Err(ApiError::new(400, "パスに .. は使えません"));
    }
    Ok(())
}

fn find_repo(st: &Shared, id: &str) -> Option<Value> {
    cur(st)["repos"]
        .as_array()
        .and_then(|a| a.iter().find(|r| r["id"].as_str() == Some(id)).cloned())
}

// ================= ルート =================

pub async fn status(State(st): State<Shared>) -> Json<Value> {
    let cfg = st.github.lock().unwrap().clone();
    let c = cur(&st);
    Json(json!({
        "configured": !js_string(&c["username"]).is_empty() && !js_string(&c["token"]).is_empty(),
        "username": if js_string(&c["username"]).is_empty() { Value::Null } else { c["username"].clone() },
        "hasToken": !js_string(&c["token"]).is_empty(),
        "repos": c["repos"].as_array().map(|a| a.iter().map(|r| json!({
            "id": r["id"], "name": r["name"], "path": r["path"], "url": r["url"]
        })).collect::<Vec<_>>()).unwrap_or_default(),
        "active": cfg["active"],
        "profiles": cfg["settings"].as_array().map(|a| a.iter().map(|s| json!({
            "configured": !js_string(&s["username"]).is_empty() && !js_string(&s["token"]).is_empty(),
            "username": if js_string(&s["username"]).is_empty() { Value::Null } else { s["username"].clone() },
            "hasToken": !js_string(&s["token"]).is_empty(),
            "reposCount": s["repos"].as_array().map(|r| r.len()).unwrap_or(0),
        })).collect::<Vec<_>>()).unwrap_or_default(),
    }))
}

pub async fn settings_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let username = js_string(&b["username"]).trim().to_string();
    let mut token = js_string(&b["token"]).trim().to_string();
    if token.is_empty() {
        token = js_string(&cur(&st)["token"]);
    }
    if username.is_empty() {
        return Err(ApiError::new(400, "ユーザー名を入力してください"));
    }
    if token.is_empty() {
        return Err(ApiError::new(400, "トークンを入力してください"));
    }
    update_cur(&st, |c| {
        c["username"] = json!(username);
        c["token"] = json!(token);
    });
    save_config(&st).await?;
    let (user, verify_err) = match gh_api(&st, "/user").await {
        Ok(u) => (Some(u), Value::Null),
        Err(e) => (None, json!(e.message)),
    };
    Ok(Json(json!({
        "ok": true,
        "configured": true,
        "verified": user.is_some(),
        "user": user.as_ref().map(|u| json!({"login": u["login"], "name": u["name"]})),
        "error": verify_err,
        "active": st.github.lock().unwrap()["active"],
    })))
}

pub async fn settings_active(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let index = b["index"].as_i64().unwrap_or(0);
    if index != 0 && index != 1 {
        return Err(ApiError::new(400, "index は 0 または 1 を指定してください"));
    }
    st.github.lock().unwrap()["active"] = json!(index);
    save_config(&st).await?;
    let c = cur(&st);
    let (mut commit_applied, mut commit_error) = (Value::Null, Value::Null);
    if !c["commitName"].is_null() || !c["commitEmail"].is_null() {
        let name = js_string(&c["commitName"]);
        let email = js_string(&c["commitEmail"]);
        run_git_config_set(&st, "user.name", &name).await;
        run_git_config_set(&st, "user.email", &email).await;
        commit_applied = json!({"name": name, "email": email, "target": git_config_target(&st)});
        let _ = &mut commit_error;
    }
    Ok(Json(json!({
        "ok": true,
        "active": index,
        "configured": !js_string(&c["username"]).is_empty() && !js_string(&c["token"]).is_empty(),
        "username": if js_string(&c["username"]).is_empty() { Value::Null } else { c["username"].clone() },
        "hasToken": !js_string(&c["token"]).is_empty(),
        "commitApplied": commit_applied,
        "commitApplyError": commit_error,
    })))
}

pub async fn settings_delete(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    update_cur(&st, |c| {
        c["username"] = json!("");
        c["token"] = json!("");
    });
    save_config(&st).await?;
    Ok(Json(json!({
        "ok": true,
        "configured": false,
        "active": st.github.lock().unwrap()["active"],
    })))
}

fn git_config_target(st: &Shared) -> String {
    st.container()
        .map(|c| format!("コンテナ「{}」", c.name))
        .unwrap_or_else(|| "ホスト".to_string())
}

async fn run_git_config_get(st: &Shared, key: &str) -> String {
    if st.container().is_some() {
        let r = run_git_in_container(st, &["config".into(), "--global".into(), key.into()], 10000).await;
        if r.code == 0 {
            return r.stdout.trim().to_string();
        }
        return String::new();
    }
    let mut env = process_env();
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    match run_out("git", &["config", "--global", key], 10000, Some(&env), None, None).await {
        Ok(r) if r.code == 0 => r.out().trim().to_string(),
        _ => String::new(),
    }
}

async fn run_git_config_set(st: &Shared, key: &str, value: &str) {
    if st.container().is_some() {
        let args: Vec<String> = if value.is_empty() {
            vec!["config".into(), "--global".into(), "--unset".into(), key.into()]
        } else {
            vec!["config".into(), "--global".into(), key.into(), value.into()]
        };
        let _ = run_git_in_container(st, &args, 10000).await;
        return;
    }
    let mut env = process_env();
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    if value.is_empty() {
        let _ = run_out("git", &["config", "--global", "--unset", key], 10000, Some(&env), None, None).await;
    } else {
        let _ = run_out("git", &["config", "--global", key, value], 10000, Some(&env), None, None).await;
    }
}

pub async fn git_config_get(State(st): State<Shared>) -> Json<Value> {
    let c = cur(&st);
    if !c["commitName"].is_null() || !c["commitEmail"].is_null() {
        return Json(json!({
            "name": js_string(&c["commitName"]),
            "email": js_string(&c["commitEmail"]),
            "target": git_config_target(&st),
        }));
    }
    Json(json!({
        "name": run_git_config_get(&st, "user.name").await,
        "email": run_git_config_get(&st, "user.email").await,
        "target": git_config_target(&st),
    }))
}

pub async fn git_config_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let name = js_string(&b["name"]).trim().to_string();
    let email = js_string(&b["email"]).trim().to_string();
    run_git_config_set(&st, "user.name", &name).await;
    run_git_config_set(&st, "user.email", &email).await;
    update_cur(&st, |c| {
        c["commitName"] = json!(name);
        c["commitEmail"] = json!(email);
    });
    save_config(&st).await?;
    Ok(Json(json!({"ok": true, "name": name, "email": email, "target": git_config_target(&st)})))
}

pub async fn git_config_list(State(st): State<Shared>) -> Json<Value> {
    let r = if st.container().is_some() {
        run_git_in_container(&st, &["config".into(), "--global".into(), "--list".into()], 10000).await
    } else {
        run_git_spawn(
            &st,
            &st.cfg.root.clone(),
            &["config".into(), "--global".into(), "--list".into()],
            10000,
        )
        .await
    };
    Json(json!({
        "ok": r.code == 0,
        "target": git_config_target(&st),
        "output": format!("{}{}", r.stdout, r.stderr).trim(),
    }))
}

struct TargetUser {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
}

fn list_git_target_users() -> Vec<TargetUser> {
    let mut users = Vec::new();
    for parts in passwd_entries() {
        if parts.len() < 7 {
            continue;
        }
        let (name, home, shell) = (&parts[0], &parts[5], &parts[6]);
        let (Ok(uid), Ok(gid)) = (parts[2].parse::<u32>(), parts[3].parse::<u32>()) else { continue };
        if name.is_empty() || home.is_empty() {
            continue;
        }
        let is_root = uid == 0 && name == "root";
        let is_real = (1000..65534).contains(&uid);
        if !is_root && !is_real {
            continue;
        }
        if shell.contains("nologin") || shell == "/bin/false" {
            continue;
        }
        users.push(TargetUser { name: name.clone(), uid, gid, home: home.clone() });
    }
    users
}

pub async fn git_config_apply_all(State(st): State<Shared>, body: Bytes) -> Json<Value> {
    let b = body_json(&body);
    let name = js_string(&b["name"]).trim().to_string();
    let email = js_string(&b["email"]).trim().to_string();
    let mut results = Vec::new();
    for u in list_git_target_users() {
        results.push(apply_git_config_to_user(&st, &u, &name, &email).await);
    }
    let ok = results.iter().all(|r| r["ok"].as_bool().unwrap_or(false));
    Json(json!({"ok": ok, "results": results}))
}

async fn apply_git_config_to_user(st: &Shared, u: &TargetUser, name: &str, email: &str) -> Value {
    if !Path::new(&u.home).exists() {
        return json!({"user": u.name, "ok": false, "error": "ホームディレクトリがありません"});
    }
    let is_self = u.uid == current_uid();
    if !is_self && !st.cfg.is_root {
        return json!({"user": u.name, "ok": false, "error": "root 権限が必要です"});
    }
    let file = Path::new(&u.home).join(".gitconfig");
    for (key, value) in [("user.name", name), ("user.email", email)] {
        if is_self {
            run_git_config_set(st, key, value).await;
            continue;
        }
        let mut env = process_env();
        env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
        let file_s = file.to_string_lossy().to_string();
        let args: Vec<&str> = if value.is_empty() {
            vec!["config", "--file", &file_s, "--unset", key]
        } else {
            vec!["config", "--file", &file_s, key, value]
        };
        match run_out("git", &args, 10000, Some(&env), None, None).await {
            Ok(r) => {
                if r.code != 0 && !value.is_empty() {
                    let msg = r.err().trim().to_string();
                    return json!({"user": u.name, "ok": false, "error": if msg.is_empty() { format!("git config {} 失敗", key) } else { msg }});
                }
            }
            Err(e) => return json!({"user": u.name, "ok": false, "error": e.message}),
        }
    }
    if !is_self {
        let _ = std::os::unix::fs::chown(&file, Some(u.uid), Some(u.gid));
    }
    json!({"user": u.name, "ok": true})
}

pub async fn user(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    let u = gh_api(&st, "/user").await?;
    Ok(Json(json!({
        "login": u["login"],
        "name": u["name"],
        "avatar_url": u["avatar_url"],
        "html_url": u["html_url"],
    })))
}

pub async fn repos_list(State(st): State<Shared>, uri: axum::http::Uri) -> ApiResult<Json<Value>> {
    let per = query_map(&uri)
        .get("per_page")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(100)
        .min(100);
    let data = gh_api(&st, &format!("/user/repos?per_page={}&sort=updated", per)).await?;
    let out: Vec<Value> = data
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| {
                    json!({
                        "full_name": r["full_name"],
                        "clone_url": r["clone_url"],
                        "html_url": r["html_url"],
                        "default_branch": r["default_branch"],
                        "private": r["private"].as_bool().unwrap_or(false),
                        "description": if js_string(&r["description"]).is_empty() { json!("") } else { r["description"].clone() },
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!(out)))
}

pub async fn repos_registered(State(st): State<Shared>) -> Json<Value> {
    let mut out = Vec::new();
    let repos = cur(&st)["repos"].as_array().cloned().unwrap_or_default();
    for r in repos {
        let path = js_string(&r["path"]);
        let stt = match repo_git_status(&st, &path).await {
            Ok(s) => s,
            Err(e) => json!({"error": e.message}),
        };
        let mut o = json!({"id": r["id"], "name": r["name"], "path": r["path"], "url": r["url"]});
        if let (Some(dst), Some(src)) = (o.as_object_mut(), stt.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        out.push(o);
    }
    Json(json!(out))
}

pub async fn repos_clone(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let mut url = js_string(&b["url"]).trim().to_string();
    let dir = js_string(&b["dir"]).trim().trim_matches('/').to_string();
    if url.is_empty() {
        return Err(ApiError::new(400, "リポジトリの URL を入力してください"));
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        let valid = {
            let parts: Vec<&str> = url.split('/').collect();
            parts.len() == 2
                && parts.iter().all(|p| {
                    !p.is_empty()
                        && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
                })
        };
        if !valid {
            return Err(ApiError::new(400, "URL または owner/repo 形式で入力してください"));
        }
        url = format!("https://github.com/{}.git", url);
    }
    let default_name = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("repo")
        .trim_end_matches(".git")
        .to_string();
    let target = if dir.is_empty() { default_name.clone() } else { dir };
    sanitize_rel(&target)?;
    let r = if st.container().is_some() {
        if run_container(&st, &["test", "-e", &target], 10000, None).await.is_ok() {
            return Err(ApiError::new(400, format!("フォルダが既に存在します: {}", target)));
        }
        let mut args = git_auth_args(&st, &url);
        args.extend(["clone".into(), url.clone(), target.clone()]);
        run_git_in_container(&st, &args, 180000).await
    } else {
        let abs = st.cfg.resolve_rel(&target)?;
        if abs.exists() {
            return Err(ApiError::new(400, format!("フォルダが既に存在します: {}", target)));
        }
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut args = git_auth_args(&st, &url);
        args.extend(["clone".into(), url.clone(), target.clone()]);
        run_git_spawn(&st, &st.cfg.root.clone(), &args, 180000).await
    };
    if r.code != 0 {
        return Err(ApiError::msg(format!(
            "クローンに失敗しました: {}",
            format!("{}{}", r.stdout, r.stderr).trim()
        )));
    }
    let _ = run_git(&st, &target, &["config", "fetch.followRemoteHEAD", "warn"], 10000).await;
    let repo = json!({"id": repo_id(), "name": default_name, "path": target, "url": url});
    update_cur(&st, |c| {
        if let Some(a) = c["repos"].as_array_mut() {
            a.push(repo.clone());
        }
    });
    save_config(&st).await?;
    Ok(Json(json!({"ok": true, "repo": repo})))
}

pub async fn repos_existing(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let p = js_string(&b["path"]).trim().trim_matches('/').to_string();
    if p.is_empty() {
        return Err(ApiError::new(400, "パスを入力してください"));
    }
    sanitize_rel(&p)?;
    let init = b["init"].as_bool().unwrap_or(false);
    if st.container().is_none() {
        let abs = st.cfg.resolve_rel(&p)?;
        if !abs.is_dir() {
            if !init {
                return Err(ApiError::new(400, format!("フォルダが見つかりません: {}", p)));
            }
            tokio::fs::create_dir_all(&abs).await?;
        }
    }
    let chk = run_git(&st, &p, &["rev-parse", "--is-inside-work-tree"], 10000).await;
    if chk.code != 0 || chk.stdout.trim() != "true" {
        if !init {
            let detail = chk.stderr.trim();
            return Err(ApiError::new(
                400,
                if detail.is_empty() {
                    format!("git リポジトリではありません: {}", p)
                } else {
                    format!("git リポジトリではありません: {}（{}）", p, detail)
                },
            ));
        }
        let init_r = if st.container().is_some() {
            run_git_in_container(&st, &["init".into(), p.clone()], 10000).await
        } else {
            let abs = st.cfg.resolve_rel(&p)?;
            run_git_spawn(&st, &abs, &["init".into()], 10000).await
        };
        if init_r.code != 0 {
            if st.container().is_none() {
                if let Ok(abs) = st.cfg.resolve_rel(&p) {
                    let _ = tokio::fs::remove_dir_all(abs).await;
                }
            }
            return Err(ApiError::msg(format!("git init に失敗しました: {}", init_r.stderr.trim())));
        }
    }
    if cur(&st)["repos"]
        .as_array()
        .map(|a| a.iter().any(|r| r["path"].as_str() == Some(&p)))
        .unwrap_or(false)
    {
        return Err(ApiError::new(400, format!("既に登録済みです: {}", p)));
    }
    let origin = git_origin_url(&st, &p).await;
    let name = p.split('/').filter(|s| !s.is_empty()).last().unwrap_or("repo").to_string();
    let repo = json!({"id": repo_id(), "name": name, "path": p, "url": origin});
    update_cur(&st, |c| {
        if let Some(a) = c["repos"].as_array_mut() {
            a.push(repo.clone());
        }
    });
    save_config(&st).await?;
    Ok(Json(json!({"ok": true, "repo": repo})))
}

pub async fn repo_action(
    State(st): State<Shared>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let action = js_string(&b["action"]);
    let Some(repo) = find_repo(&st, &id) else {
        return Err(ApiError::new(404, "リポジトリが見つかりません"));
    };
    let path = js_string(&repo["path"]);
    const ACTIONS: [&str; 11] = [
        "status", "fetch", "pull", "log", "commit", "cancel", "push", "force-push", "branch",
        "cleanup", "force-pull",
    ];
    if !ACTIONS.contains(&action.as_str()) {
        return Err(ApiError::new(400, "不明な操作です"));
    }
    let out = |r: &GitOut| format!("{}{}", r.stdout, r.stderr).trim().to_string();

    match action.as_str() {
        "status" => {
            let stt = match repo_git_status(&st, &path).await {
                Ok(s) => s,
                Err(e) => json!({"error": e.message}),
            };
            let mut bits = Vec::new();
            if let Some(br) = stt["branch"].as_str().filter(|s| !s.is_empty()) {
                bits.push(format!("branch: {}", br));
            }
            if stt["ahead"].as_i64().unwrap_or(0) != 0 {
                bits.push(format!("ahead {}", stt["ahead"]));
            }
            if stt["behind"].as_i64().unwrap_or(0) != 0 {
                bits.push(format!("behind {}", stt["behind"]));
            }
            if stt["dirty"].as_i64().unwrap_or(0) != 0 {
                bits.push(format!("変更 {} ファイル", stt["dirty"]));
            }
            if let Some(e) = stt["error"].as_str() {
                bits.push(format!("エラー: {}", e));
            }
            let mut output = if bits.is_empty() { "クリーン".to_string() } else { bits.join(" ・ ") };
            if let Some(files) = stt["files"].as_array().filter(|a| !a.is_empty()) {
                output.push('\n');
                output.push_str(
                    &files
                        .iter()
                        .map(|f| format!("{} {}", js_string(&f["code"]), js_string(&f["path"])))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            let mut repo_out = json!({"id": repo["id"]});
            if let (Some(dst), Some(src)) = (repo_out.as_object_mut(), stt.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            Ok(Json(json!({
                "ok": stt["error"].is_null(),
                "action": action,
                "output": output,
                "repo": repo_out,
            })))
        }
        "commit" => {
            let message = js_string(&b["message"]).trim().to_string();
            if message.is_empty() {
                return Err(ApiError::new(400, "コミットメッセージを入力してください"));
            }
            let add = run_git(&st, &path, &["add", "-A"], 30000).await;
            if add.code != 0 {
                return Ok(Json(json!({"ok": false, "action": action, "output": out(&add)})));
            }
            let r = run_git(&st, &path, &["commit", "-m", &message], 60000).await;
            Ok(Json(json!({"ok": r.code == 0, "action": action, "output": out(&r)})))
        }
        "cancel" => {
            let r1 = run_git(&st, &path, &["reset", "--hard", "HEAD^"], 30000).await;
            let r2 = run_git(&st, &path, &["clean", "-fd"], 30000).await;
            Ok(Json(json!({
                "ok": r1.code == 0 && r2.code == 0,
                "action": action,
                "output": format!("{}\n{}", out(&r1), out(&r2)).trim(),
            })))
        }
        "log" => {
            let r = run_git(&st, &path, &["log", "--oneline", "-10"], 60000).await;
            Ok(Json(json!({"ok": r.code == 0, "action": action, "code": r.code, "output": out(&r)})))
        }
        "branch" => {
            let target = js_string(&b["branch"]).trim().to_string();
            let list = run_git(&st, &path, &["branch", "--no-color"], 10000).await;
            if target.is_empty() {
                if list.code != 0 {
                    return Ok(Json(json!({"ok": false, "action": action, "output": out(&list)})));
                }
                let branches: Vec<String> = list
                    .stdout
                    .lines()
                    .map(|l| l.trim_start_matches('*').trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                return Ok(Json(json!({"ok": true, "action": action, "branches": branches})));
            }
            let branches: Vec<String> = list
                .stdout
                .lines()
                .map(|l| l.trim_start_matches('*').trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            let r = if branches.contains(&target) {
                run_git(&st, &path, &["checkout", &target], 30000).await
            } else {
                run_git(&st, &path, &["checkout", "-b", &target], 30000).await
            };
            Ok(Json(json!({"ok": r.code == 0, "action": action, "output": out(&r)})))
        }
        "cleanup" => repo_cleanup(&st, &path, b["preview"].as_bool().unwrap_or(false)).await,
        "pull" => repo_pull(&st, &path).await,
        "force-push" => {
            let br = run_git(&st, &path, &["branch", "--show-current"], 5000).await;
            let cur_branch = {
                let s = br.stdout.trim();
                if s.is_empty() { "main".to_string() } else { s.to_string() }
            };
            let r = run_git(&st, &path, &["push", "--force-with-lease", "origin", &cur_branch], 180000).await;
            Ok(Json(json!({"ok": r.code == 0, "action": action, "code": r.code, "output": out(&r)})))
        }
        "force-pull" => repo_force_pull(&st, &path).await,
        _ => {
            // fetch / push
            let r = run_git(&st, &path, &[&action], 60000).await;
            Ok(Json(json!({"ok": r.code == 0, "action": action, "code": r.code, "output": out(&r)})))
        }
    }
}

async fn repo_cleanup(st: &Shared, path: &str, preview: bool) -> ApiResult<Json<Value>> {
    let _ = run_git(st, path, &["fetch", "--prune"], 60000).await;
    let cur_br = run_git(st, path, &["branch", "--show-current"], 5000).await;
    let current = cur_br.stdout.trim().to_string();
    let list = run_git(st, path, &["branch", "-vv", "--no-color"], 10000).await;
    if list.code != 0 {
        return Ok(Json(json!({
            "ok": false, "action": "cleanup",
            "output": format!("{}{}", list.stdout, list.stderr).trim(),
        })));
    }
    let mut gone = Vec::new();
    for line in list.stdout.lines() {
        let line = line.trim_start_matches('*').trim();
        let mut parts = line.split_whitespace();
        if let Some(name) = parts.next() {
            if line.contains("[origin/") && line.contains(": gone]") && name != current {
                gone.push(name.to_string());
            }
        }
    }
    let mut merged = Vec::new();
    let mut merged_unsupported = false;
    let dry = run_git(st, path, &["branch", "--delete-merged", "origin/*", "--dry-run"], 30000).await;
    if dry.code == 0 {
        merged = parse_delete_merged(&dry.stdout)
            .into_iter()
            .filter(|b| b != &current)
            .collect();
    } else if delete_merged_unsupported(&dry) {
        merged_unsupported = true;
    }
    if preview {
        let mut bits = Vec::new();
        if !gone.is_empty() {
            bits.push(format!("リモート削除済み: {}", gone.join(", ")));
        }
        if !merged.is_empty() {
            bits.push(format!("取り込み済み: {}", merged.join(", ")));
        }
        if merged_unsupported {
            bits.push("※取り込み済み検出は git 2.56+ が必要です（この環境では無効）".to_string());
        }
        return Ok(Json(json!({
            "ok": true, "action": "cleanup", "preview": true,
            "gone": gone, "merged": merged, "mergedUnsupported": merged_unsupported,
            "deleted": [],
            "output": if bits.is_empty() { "削除するブランチはありません".to_string() } else { bits.join("\n") },
        })));
    }
    let mut deleted: Vec<String> = Vec::new();
    let mut gone_deleted = Vec::new();
    let mut merged_deleted = Vec::new();
    let mut errors = Vec::new();
    for b in &gone {
        let r = run_git(st, path, &["branch", "-d", b], 30000).await;
        if r.code == 0 {
            deleted.push(b.clone());
            gone_deleted.push(b.clone());
        } else {
            errors.push(format!("{}: {}", b, format!("{}{}", r.stdout, r.stderr).trim()));
        }
    }
    if !merged_unsupported && !merged.is_empty() {
        let r = run_git(st, path, &["branch", "--delete-merged", "origin/*"], 30000).await;
        if r.code == 0 {
            for b in parse_delete_merged(&r.stdout) {
                if !deleted.contains(&b) {
                    deleted.push(b.clone());
                }
                if !merged_deleted.contains(&b) {
                    merged_deleted.push(b);
                }
            }
        } else if delete_merged_unsupported(&r) {
            merged_unsupported = true;
        } else {
            errors.push(format!("取り込み済み削除: {}", format!("{}{}", r.stdout, r.stderr).trim()));
        }
    }
    let mut output = if deleted.is_empty() {
        String::new()
    } else {
        format!("削除: {}", deleted.join(", "))
    };
    if !errors.is_empty() {
        output.push_str(&format!("\n削除失敗:\n{}", errors.join("\n")));
    }
    if merged_unsupported {
        output.push_str("\n※取り込み済み検出は git 2.56+ が必要です（この環境では無効）");
    }
    let output = output.trim().to_string();
    Ok(Json(json!({
        "ok": true, "action": "cleanup",
        "deleted": deleted, "goneDeleted": gone_deleted, "mergedDeleted": merged_deleted,
        "mergedUnsupported": merged_unsupported,
        "output": if output.is_empty() { "完了".to_string() } else { output },
    })))
}

async fn repo_pull(st: &Shared, path: &str) -> ApiResult<Json<Value>> {
    let mut r = run_git(st, path, &["pull"], 120000).await;
    if r.code != 0 {
        let err_text = format!("{}{}", r.stdout, r.stderr);
        let lower = err_text.to_lowercase();
        if lower.contains("does not appear to be a git repository")
            || lower.contains("no tracking information")
            || lower.contains("please specify which branch")
            || lower.contains("git branch --set-upstream-to")
        {
            let br = run_git(st, path, &["branch", "--show-current"], 5000).await;
            let cur_branch = {
                let s = br.stdout.trim();
                if s.is_empty() { "main".to_string() } else { s.to_string() }
            };
            r = run_git(st, path, &["pull", "origin", &cur_branch], 120000).await;
            if r.code == 0 {
                let _ = run_git(st, path, &["branch", &format!("--set-upstream-to=origin/{}", cur_branch)], 5000).await;
            }
        }
        let retry_err = format!("{}\n{}{}", err_text, r.stdout, r.stderr).to_lowercase();
        if r.code != 0 && (retry_err.contains("couldn't find remote ref") || retry_err.contains("no such ref was fetched")) {
            let def_br = remote_default_branch(st, path).await;
            if !def_br.is_empty() {
                let br2 = run_git(st, path, &["branch", "--show-current"], 5000).await;
                let cur2 = br2.stdout.trim().to_string();
                let head = run_git(st, path, &["rev-parse", "--verify", "HEAD"], 5000).await;
                let unborn = head.code != 0;
                let remote_has_cur = if cur2.is_empty() {
                    false
                } else {
                    let heads = run_git(st, path, &["ls-remote", "--heads", "origin", &cur2], 30000).await;
                    !heads.stdout.trim().is_empty()
                };
                if unborn && (cur2.is_empty() || !remote_has_cur) && def_br != cur2 {
                    let sw = run_git(st, path, &["checkout", "-B", &def_br, &format!("origin/{}", def_br)], 60000).await;
                    if sw.code == 0 {
                        r = run_git(st, path, &["pull"], 120000).await;
                    } else {
                        let _ = run_git(st, path, &["fetch", "origin"], 180000).await;
                        let output = format!("{}{}", sw.stdout, sw.stderr).trim().to_string();
                        return Ok(Json(json!({
                            "ok": false, "action": "pull", "code": sw.code,
                            "output": if output.is_empty() {
                                format!("ブランチ {} はリモートに存在しません。既定ブランチ {} への同期が必要です。", cur2, def_br)
                            } else { output },
                            "defaultBranch": def_br,
                            "needForceSync": true,
                        })));
                    }
                }
            }
        }
    }
    let output = format!("{}{}", r.stdout, r.stderr).trim().to_string();
    if r.code != 0 {
        let lower = output.to_lowercase();
        if lower.contains("couldn't find remote ref") || lower.contains("no such ref was fetched") {
            let def_br = remote_default_branch(st, path).await;
            let mut o = json!({"ok": false, "action": "pull", "code": r.code, "output": output});
            if !def_br.is_empty() {
                o["defaultBranch"] = json!(def_br);
            }
            return Ok(Json(o));
        }
    }
    Ok(Json(json!({"ok": r.code == 0, "action": "pull", "code": r.code, "output": output})))
}

async fn repo_force_pull(st: &Shared, path: &str) -> ApiResult<Json<Value>> {
    let mut parts: Vec<String> = Vec::new();
    let f = run_git(st, path, &["fetch", "origin", "--prune"], 180000).await;
    parts.push(format!("{}{}", f.stdout, f.stderr).trim().to_string());
    if f.code != 0 {
        return Ok(Json(json!({
            "ok": false, "action": "force-pull",
            "output": parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n"),
        })));
    }
    let br = run_git(st, path, &["branch", "--show-current"], 5000).await;
    let cur = br.stdout.trim().to_string();
    let (target, need_checkout) = if cur.is_empty() {
        let d = remote_default_branch(st, path).await;
        (if d.is_empty() { "main".to_string() } else { d }, true)
    } else {
        let heads = run_git(st, path, &["ls-remote", "--heads", "origin", &cur], 30000).await;
        if heads.stdout.trim().is_empty() {
            let d = remote_default_branch(st, path).await;
            (if d.is_empty() { "main".to_string() } else { d }, true)
        } else {
            (cur, false)
        }
    };
    if need_checkout {
        let sw = run_git(st, path, &["checkout", "-B", &target, &format!("origin/{}", target)], 60000).await;
        parts.push(format!("{}{}", sw.stdout, sw.stderr).trim().to_string());
        if sw.code != 0 {
            return Ok(Json(json!({
                "ok": false, "action": "force-pull",
                "output": parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n"),
            })));
        }
    } else {
        let rs = run_git(st, path, &["reset", "--hard", &format!("origin/{}", target)], 60000).await;
        parts.push(format!("{}{}", rs.stdout, rs.stderr).trim().to_string());
        if rs.code != 0 {
            return Ok(Json(json!({
                "ok": false, "action": "force-pull",
                "output": parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n"),
            })));
        }
    }
    let cl = run_git(st, path, &["clean", "-fd"], 30000).await;
    parts.push(format!("{}{}", cl.stdout, cl.stderr).trim().to_string());
    let output = parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n");
    Ok(Json(json!({
        "ok": cl.code == 0, "action": "force-pull",
        "output": if output.is_empty() { "完了しました".to_string() } else { output },
    })))
}

// ================= テンプレート =================

const DEFAULT_GITIGNORE: &str = ".env\n.env.*\n!.env.example\n\ncredentials.*\nsecrets.*\n.git-credentials\n\n*.db\n*.sqlite\n*.sqlite3\n*.sql\n*.dump\n*.backup\n*.bak\n\n.DS_Store\nThumbs.db\n\n*.log\nlogs/\nbackup/\nbackups/\ndata/\nuploads/\n\n*.pem\n*.key\n*.p12\n*.pfx\n\n.ai-bridge/\n\nnode_modules/\ndist/\nbuild/\n.next/\nout/\ncoverage/\n\n.venv/\n__pycache__/\n*.pyc\n\n.idea/\n.vscode/\n*.swp\n*~\n";

const DEFAULT_AGENTS_MD: &str = "# 作業ルール\n\n## 応答言語\n- ユーザーへの返答・確認・質問はすべて日本語で行うこと。英語や中国語で返答しないこと。\n- ただし、コード・コマンド・ファイル内容・固有名詞など、原文のままが適切なものは翻訳しないこと。\n\n## コミットメッセージ\n- `Co-Authored-By:` / `Co-authored-by:` トレーラーを付けないこと。\n- `Generated with Codebuff` のような帰属行・宣伝文を付けないこと。\n- AI がコミットメッセージを生成した場合は、本文のみにして末尾の2行 (帰属行 + Co-Authored-By) を必ず削除してからコミットすること。\n\n## コミット前の個人情報チェック\n- コミット前に `git diff` (必要なら `git diff --cached`) の内容を確認し、個人情報が含まれていないかチェックすること。\n- 対象の例: LXD コンテナ名、Tailnet アドレス / MagicDNS ホスト名、IP アドレス、メールアドレス、API キー・トークンなどの秘密情報。\n- 見つけた場合は、その箇所をマスク・ダミー値に置き換えるか、ファイルをコミット対象から外すこと。判断に迷う場合は勝手にコミットせず、ユーザーに確認すること。\n";

pub async fn load_templates(st: &Shared) {
    if let Ok(raw) = tokio::fs::read(st.cfg.templates_config()).await {
        if let Ok(d) = serde_json::from_slice::<Value>(&raw) {
            let mut t = st.templates.lock().unwrap();
            if let Some(s) = d["gitignore"].as_str() {
                t.0 = Some(s.to_string());
            }
            if let Some(s) = d["agentsMd"].as_str() {
                t.1 = Some(s.to_string());
            }
        }
    }
}

async fn save_templates(st: &Shared) -> ApiResult<()> {
    let (g, a) = st.templates.lock().unwrap().clone();
    let file = st.cfg.templates_config();
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(
        &file,
        serde_json::to_string_pretty(&json!({"gitignore": g, "agentsMd": a})).unwrap(),
    )
    .await?;
    Ok(())
}

async fn current_gitignore(st: &Shared) -> String {
    if let Some(s) = st.templates.lock().unwrap().0.clone() {
        return s;
    }
    load_templates(st).await;
    st.templates
        .lock()
        .unwrap()
        .0
        .clone()
        .unwrap_or_else(|| DEFAULT_GITIGNORE.to_string())
}

async fn current_agents_md(st: &Shared) -> String {
    if let Some(s) = st.templates.lock().unwrap().1.clone() {
        return s;
    }
    load_templates(st).await;
    st.templates
        .lock()
        .unwrap()
        .1
        .clone()
        .unwrap_or_else(|| DEFAULT_AGENTS_MD.to_string())
}

async fn repo_template_file(st: &Shared, id: &str, filename: &str, content: String) -> ApiResult<Json<Value>> {
    let Some(repo) = find_repo(st, id) else {
        return Err(ApiError::new(404, "リポジトリが見つかりません"));
    };
    let target = format!("{}/{}", js_string(&repo["path"]).trim_end_matches('/'), filename);
    let exists = if st.container().is_some() {
        run_container(st, &["test", "-e", &target], 10000, None).await.is_ok()
    } else {
        st.cfg.resolve_rel(&target).map(|p| p.exists()).unwrap_or(false)
    };
    if exists {
        return Ok(Json(json!({"ok": false, "existed": true, "path": target})));
    }
    if st.container().is_some() {
        run_container(st, &["tee", &target], 30000, Some(content.into_bytes())).await?;
    } else {
        let abs = st.cfg.resolve_rel(&target)?;
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&abs, content).await?;
    }
    Ok(Json(json!({"ok": true, "created": true, "path": target})))
}

pub async fn repo_gitignore(State(st): State<Shared>, AxumPath(id): AxumPath<String>) -> ApiResult<Json<Value>> {
    let content = current_gitignore(&st).await;
    repo_template_file(&st, &id, ".gitignore", content).await
}

pub async fn repo_agents_md(State(st): State<Shared>, AxumPath(id): AxumPath<String>) -> ApiResult<Json<Value>> {
    let content = current_agents_md(&st).await;
    repo_template_file(&st, &id, "AGENTS.md", content).await
}

pub async fn templates_get(State(st): State<Shared>) -> Json<Value> {
    Json(json!({
        "gitignore": current_gitignore(&st).await,
        "agentsMd": current_agents_md(&st).await,
    }))
}

pub async fn templates_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let (Some(g), Some(a)) = (b["gitignore"].as_str(), b["agentsMd"].as_str()) else {
        return Err(ApiError::new(400, "gitignore と agentsMd を文字列で指定してください"));
    };
    *st.templates.lock().unwrap() = (Some(g.to_string()), Some(a.to_string()));
    save_templates(&st).await?;
    Ok(Json(json!({"ok": true, "gitignore": g, "agentsMd": a})))
}

pub async fn templates_reset(State(st): State<Shared>) -> Json<Value> {
    *st.templates.lock().unwrap() = (None, None);
    let _ = tokio::fs::remove_file(st.cfg.templates_config()).await;
    Json(json!({
        "ok": true,
        "gitignore": DEFAULT_GITIGNORE,
        "agentsMd": DEFAULT_AGENTS_MD,
    }))
}

pub async fn repo_remote(
    State(st): State<Shared>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let Some(repo) = find_repo(&st, &id) else {
        return Err(ApiError::new(404, "リポジトリが見つかりません"));
    };
    let path = js_string(&repo["path"]);
    let url = js_string(&b["url"]).trim().to_string();
    let branch = {
        let s = js_string(&b["branch"]).trim().to_string();
        if s.is_empty() { "main".to_string() } else { s }
    };
    if url.is_empty() {
        return Err(ApiError::new(400, "リモートURLを入力してください"));
    }
    let exist = run_git(&st, &path, &["remote", "get-url", "origin"], 10000).await;
    let r = if exist.code == 0 {
        run_git(&st, &path, &["remote", "set-url", "origin", &url], 10000).await
    } else {
        run_git(&st, &path, &["remote", "add", "origin", &url], 10000).await
    };
    if r.code != 0 {
        return Ok(Json(json!({
            "ok": false,
            "output": format!("{}{}", r.stdout, r.stderr).trim(),
        })));
    }
    let fs_opt = &b["forceSync"];
    let mut steps: Vec<(&str, Vec<String>, u64)> = Vec::new();
    if fs_opt["fetch"].as_bool().unwrap_or(false) {
        steps.push(("#1", vec!["fetch".into(), "origin".into()], 180000));
    }
    if fs_opt["checkout"].as_bool().unwrap_or(false) {
        steps.push(("#2", vec!["checkout".into(), "-B".into(), branch.clone(), format!("origin/{}", branch)], 30000));
    }
    if fs_opt["reset"].as_bool().unwrap_or(false) {
        steps.push(("#3", vec!["reset".into(), "--hard".into(), format!("origin/{}", branch)], 30000));
    }
    let mut sync_output = String::new();
    let mut sync_failed = false;
    for (n, args, timeout) in &steps {
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let mut r = run_git(&st, &path, &arg_refs, *timeout).await;
        let mut o = format!("{}{}", r.stdout, r.stderr).trim().to_string();
        if r.code != 0
            && args[0] == "checkout"
            && fs_opt["reset"].as_bool().unwrap_or(false)
        {
            let rr = run_git(&st, &path, &["reset", "--hard", &format!("origin/{}", branch)], *timeout).await;
            o.push_str(&format!(
                "\n  # 競合のため git reset --hard origin/{} を実行: {}",
                branch,
                {
                    let s = format!("{}{}", rr.stdout, rr.stderr).trim().to_string();
                    if s.is_empty() { "(完了)".to_string() } else { s }
                }
            ));
            if rr.code == 0 {
                r = run_git(&st, &path, &arg_refs, *timeout).await;
                o.push_str(&format!(
                    "\n  # 切替を再試行: {}",
                    {
                        let s = format!("{}{}", r.stdout, r.stderr).trim().to_string();
                        if s.is_empty() { "(完了)".to_string() } else { s }
                    }
                ));
            } else {
                r = rr;
            }
        }
        sync_output.push_str(&format!(
            "{} $ git {}\n{}\n\n",
            n,
            args.join(" "),
            if o.is_empty() { "(完了)".to_string() } else { o }
        ));
        if r.code != 0 {
            sync_failed = true;
            break;
        }
    }
    if sync_failed {
        return Ok(Json(json!({
            "ok": false,
            "output": format!("リモートは設定しましたが、強制同期に失敗しました:\n\n{}", sync_output).trim(),
        })));
    }
    let br = run_git(&st, &path, &["branch", "--show-current"], 5000).await;
    let cur_branch = br.stdout.trim().to_string();
    let mut up_output = String::new();
    if !cur_branch.is_empty() {
        let up = run_git(
            &st,
            &path,
            &["branch", &format!("--set-upstream-to=origin/{}", branch), &cur_branch],
            10000,
        )
        .await;
        up_output = format!("{}{}", up.stdout, up.stderr).trim().to_string();
    }
    update_cur(&st, |c| {
        if let Some(a) = c["repos"].as_array_mut() {
            for r in a.iter_mut() {
                if r["id"].as_str() == Some(&id) {
                    r["url"] = json!(url);
                }
            }
        }
    });
    save_config(&st).await?;
    let tail = if up_output.is_empty() {
        format!("リモートを設定しました: origin → {}\nトラッキング: origin/{}", url, branch)
    } else {
        up_output
    };
    Ok(Json(json!({
        "ok": true,
        "output": format!("{}{}", sync_output, tail).trim(),
    })))
}

pub async fn repo_first_push(
    State(st): State<Shared>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let Some(repo) = find_repo(&st, &id) else {
        return Err(ApiError::new(404, "リポジトリが見つかりません"));
    };
    let path = js_string(&repo["path"]);
    let url = js_string(&b["url"]).trim().to_string();
    let branch = {
        let s = js_string(&b["branch"]).trim().to_string();
        if s.is_empty() { "main".to_string() } else { s }
    };
    if url.is_empty() {
        return Err(ApiError::new(400, "リモートURLを入力してください"));
    }
    let mut parts = Vec::new();
    let exist = run_git(&st, &path, &["remote", "get-url", "origin"], 10000).await;
    let rem_args: Vec<&str> = if exist.code == 0 {
        vec!["remote", "set-url", "origin", &url]
    } else {
        vec!["remote", "add", "origin", &url]
    };
    let rem = run_git(&st, &path, &rem_args, 10000).await;
    parts.push(format!(
        "$ git remote {} origin {}\n{}",
        if exist.code == 0 { "set-url" } else { "add" },
        url,
        {
            let s = format!("{}{}", rem.stdout, rem.stderr).trim().to_string();
            if s.is_empty() { "(完了)".to_string() } else { s }
        }
    ));
    if rem.code != 0 {
        return Ok(Json(json!({"ok": false, "output": parts.join("\n\n")})));
    }
    let push = run_git(&st, &path, &["push", "-u", "origin", &branch], 180000).await;
    parts.push(format!(
        "$ git push -u origin {}\n{}",
        branch,
        format!("{}{}", push.stdout, push.stderr).trim()
    ));
    if push.code == 0 {
        update_cur(&st, |c| {
            if let Some(a) = c["repos"].as_array_mut() {
                for r in a.iter_mut() {
                    if r["id"].as_str() == Some(&id) {
                        r["url"] = json!(url);
                    }
                }
            }
        });
        save_config(&st).await?;
        let _ = run_git(&st, &path, &["config", "fetch.followRemoteHEAD", "warn"], 10000).await;
    }
    Ok(Json(json!({
        "ok": push.code == 0,
        "output": parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n\n"),
    })))
}

pub async fn repo_delete(
    State(st): State<Shared>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let before = cur(&st)["repos"].as_array().map(|a| a.len()).unwrap_or(0);
    update_cur(&st, |c| {
        if let Some(a) = c["repos"].as_array_mut() {
            a.retain(|r| r["id"].as_str() != Some(&id));
        }
    });
    let after = cur(&st)["repos"].as_array().map(|a| a.len()).unwrap_or(0);
    if after == before {
        return Err(ApiError::new(404, "リポジトリが見つかりません"));
    }
    save_config(&st).await?;
    Ok(Json(json!({"ok": true})))
}
