// ファイル操作・メモ・ターミナル状態・一時SSH・opencode アップデート。

use crate::container::*;
use crate::*;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn q(req: &axum::http::Uri, key: &str) -> String {
    query_map(req).get(key).cloned().unwrap_or_default()
}

// ================= opencode アップデート =================

pub async fn opencode_upgrade(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    let bin = if st.cfg.oc_bin_raw == "opencode" {
        "opencode".to_string()
    } else {
        shq(&st.cfg.oc_bin_raw)
    };
    // Desktop の GUI バイナリ (rune) を解決した場合は CLI ではないため起動しない
    let script = format!(
        "export PATH=\"$HOME/.opencode/bin:$HOME/.local/bin:$PATH\"; B=\"$(command -v {} 2>/dev/null || echo {})\"; \"$B\" --version 2>/dev/null | grep -qi rune && {{ echo \"[selfcode] $B は OpenCode Desktop (GUI) のため opencode CLI ではありません。ターミナルの「opencode」ボタンから CLI をインストールしてください\"; exit 1; }}; \"$B\" upgrade 2>&1; echo \"---VERSION---\"; \"$B\" --version 2>/dev/null | head -n 1",
        bin, bin
    );
    let output = if st.container().is_some() {
        run_container(&st, &["sh", "-c", &script], 300000, None).await?.out()
    } else {
        // GUI ツール用にデスクトップセッション環境をマージする（process.env 側を優先）
        let mut env = crate::installs::desktop_session_env();
        env.extend(process_env());
        env.entry("HOME".to_string())
            .or_insert_with(|| home_dir().to_string_lossy().to_string());
        let r = run_out("sh", &["-c", &script], 300000, Some(&env), None, None).await?;
        let out = format!("{}{}", r.out(), r.err());
        if r.code != 0 {
            let msg = out.trim().to_string();
            return Err(ApiError::msg(if msg.is_empty() {
                format!("opencode upgrade が失敗しました (exit {})", r.code)
            } else {
                msg
            }));
        }
        out
    };
    let mut parts = output.splitn(2, "---VERSION---");
    let log_text = parts.next().unwrap_or("").trim().to_string();
    let version = parts
        .next()
        .map(|v| v.trim().lines().next().unwrap_or("").to_string())
        .unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "output": log_text,
        "version": version,
        "target": st.container_json(),
    })))
}

// ================= 一時SSH =================

const SSH_ON_CONTAINER: &str = r#"
set -e
if [ ! -f /etc/ssh/sshd_config ]; then
  echo "[selfcode] sshd (openssh-server) がインストールされていません" >&2
  exit 1
fi
echo 'root:selfcode' | chpasswd
cp -a /etc/ssh/sshd_config /etc/ssh/sshd_config.selfcode-bak
cp -a /etc/shadow /etc/shadow.selfcode-bak
sed -i 's/^#*PermitRootLogin.*/PermitRootLogin yes/; s/^#*PasswordAuthentication.*/PasswordAuthentication yes/' /etc/ssh/sshd_config
mkdir -p /etc/ssh/sshd_config.d
printf 'PermitRootLogin yes\nPasswordAuthentication yes\n' > /etc/ssh/sshd_config.d/00-selfcode-temp.conf
systemctl restart ssh 2>/dev/null || systemctl restart sshd 2>/dev/null || service ssh restart 2>/dev/null || service sshd restart 2>/dev/null || true
sshd_bin="$(command -v sshd 2>/dev/null || true)"
if [ -n "$sshd_bin" ] && ! (pgrep -x sshd >/dev/null 2>&1 || pidof sshd >/dev/null 2>&1); then
  "$sshd_bin" >/dev/null 2>&1 || true
fi
echo "[selfcode] sshd を再起動しました"
"#;

const SSH_OFF_CONTAINER: &str = r#"
set -e
if [ -f /etc/ssh/sshd_config.selfcode-bak ]; then
  mv -f /etc/ssh/sshd_config.selfcode-bak /etc/ssh/sshd_config
fi
if [ -f /etc/shadow.selfcode-bak ]; then
  mv -f /etc/shadow.selfcode-bak /etc/shadow
fi
rm -f /etc/ssh/sshd_config.d/00-selfcode-temp.conf
systemctl restart ssh 2>/dev/null || systemctl restart sshd 2>/dev/null || service ssh restart 2>/dev/null || service sshd restart 2>/dev/null || true
echo "[selfcode] SSH 設定を元に戻しました"
"#;

const SSH_ON_HOST: &str = r#"
set -e
if [ ! -f /etc/ssh/sshd_config ]; then
  echo "[selfcode] sshd (openssh-server) がインストールされていません" >&2
  exit 1
fi
cp -a /etc/ssh/sshd_config /etc/ssh/sshd_config.selfcode-bak
sed -i 's/^#*PermitRootLogin.*/PermitRootLogin yes/; s/^#*PasswordAuthentication.*/PasswordAuthentication yes/' /etc/ssh/sshd_config
mkdir -p /etc/ssh/sshd_config.d
printf 'PermitRootLogin yes\nPasswordAuthentication yes\n' > /etc/ssh/sshd_config.d/00-selfcode-temp.conf
mkdir -p /etc/profile.d
cat << 'EOF' > /etc/profile.d/00-selfcode-keyring.sh
_uid="$(id -u)"
if [ -d "/run/user/$_uid" ]; then
  [ -z "$XDG_RUNTIME_DIR" ] && export XDG_RUNTIME_DIR="/run/user/$_uid"
  [ -z "$DBUS_SESSION_BUS_ADDRESS" ] && [ -S "/run/user/$_uid/bus" ] && export DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$_uid/bus"
  [ -z "$GNOME_KEYRING_CONTROL" ] && [ -d "/run/user/$_uid/keyring" ] && export GNOME_KEYRING_CONTROL="/run/user/$_uid/keyring"
fi
if [ -z "$DBUS_SESSION_BUS_ADDRESS" ] && command -v dbus-launch >/dev/null 2>&1; then
  eval $(dbus-launch --sh-syntax 2>/dev/null || true)
fi
unset _uid
EOF
chmod 644 /etc/profile.d/00-selfcode-keyring.sh
systemctl restart ssh 2>/dev/null || systemctl restart sshd 2>/dev/null || service ssh restart 2>/dev/null || service sshd restart 2>/dev/null || true
sshd_bin="$(command -v sshd 2>/dev/null || true)"
if [ -n "$sshd_bin" ] && ! (pgrep -x sshd >/dev/null 2>&1 || pidof sshd >/dev/null 2>&1); then
  "$sshd_bin" >/dev/null 2>&1 || true
fi
echo "[selfcode] sshd を再起動し、キーリング連携を設定しました（ホストのパスワードは変更していません）"
"#;

const SSH_OFF_HOST: &str = r#"
set -e
if [ -f /etc/ssh/sshd_config.selfcode-bak ]; then
  mv -f /etc/ssh/sshd_config.selfcode-bak /etc/ssh/sshd_config
fi
rm -f /etc/ssh/sshd_config.d/00-selfcode-temp.conf
rm -f /etc/profile.d/00-selfcode-keyring.sh
systemctl restart ssh 2>/dev/null || systemctl restart sshd 2>/dev/null || service ssh restart 2>/dev/null || service sshd restart 2>/dev/null || true
echo "[selfcode] SSH 設定およびキーリング連携設定を元に戻しました"
"#;

async fn run_ssh_script(st: &Shared, script: &str, target: &Value) -> ApiResult<()> {
    if target["type"].as_str() == Some("container") {
        run_container(st, &["sh", "-c", script], 60000, None).await?;
    } else {
        run_cmd("sh", &["-c", script], 60000).await?;
    }
    Ok(())
}

async fn sshd_installed(st: &Shared, target: &Value) -> bool {
    let check = "command -v sshd >/dev/null 2>&1 || test -f /etc/ssh/sshd_config";
    if target["type"].as_str() == Some("container") {
        run_container(st, &["sh", "-c", check], 15000, None).await.is_ok()
    } else {
        run_cmd("sh", &["-c", check], 15000).await.is_ok()
    }
}

async fn install_openssh(st: &Shared, target: &Value) -> ApiResult<()> {
    let cmd = "if command -v pacman >/dev/null 2>&1; then pacman -Sy --noconfirm openssh; elif command -v apt-get >/dev/null 2>&1; then apt-get update || true; DEBIAN_FRONTEND=noninteractive apt-get install -y openssh-server; elif command -v apk >/dev/null 2>&1; then apk add --no-cache openssh; elif command -v dnf >/dev/null 2>&1; then dnf install -y openssh-server; elif command -v yum >/dev/null 2>&1; then yum install -y openssh-server; else echo \"[selfcode] 対応するパッケージマネージャが見つかりません（手動で openssh-server / openssh を導入してください）\" >&2; exit 1; fi";
    if target["type"].as_str() == Some("container") {
        run_container(st, &["sh", "-c", cmd], 300000, None).await?;
    } else {
        run_cmd("sh", &["-c", cmd], 300000).await?;
    }
    Ok(())
}

async fn tailscale_magic_dns(st: &Shared) -> Option<String> {
    let bin = find_bin(st, "tailscale", None, None).unwrap_or_else(|| "tailscale".to_string());
    let out = run_cmd(&bin, &["status", "--json"], 8000).await.ok()?;
    let j: Value = serde_json::from_slice(&out).ok()?;
    let name = j["Self"]["DNSName"].as_str()?.trim_end_matches('.').to_string();
    if name.is_empty() { None } else { Some(name) }
}

async fn ssh_guide_on(st: &Shared, target: &Value) -> String {
    let magic = tailscale_magic_dns(st).await;
    if target["type"].as_str() == Some("container") {
        let label = format!("コンテナ「{}」", target["name"].as_str().unwrap_or(""));
        let magic_line = magic
            .map(|m| format!("     Tailscale 利用時はマジックDNS名（ホスト名）でも接続できます:\r\n    例: ssh -L 8080:localhost:8080 root@{}\r\n", m))
            .unwrap_or_default();
        return format!(
            "— 一時SSH: 有効化しました（対象: {}）—\r\n  root パスワード : selfcode\r\n  SSH ポート     : 22\r\n\r\n  1) 手元PCのターミナルで、コンテナへ SSH 接続して認証URLのコールバックポートを転送する:\r\n       ssh -L <PORT>:localhost:<PORT> root@<コンテナのIP>\r\n     例: ssh -L 8080:localhost:8080 root@192.168.1.10\r\n{}  2) 接続したら「agy」と入力して認証を開始する（認証 URL が表示される）\r\n  3) 手元PCのブラウザで認証 URL を開いて認証する\r\n\r\n認証完了後は「一時SSH」ボタンをもう一度押して OFF にしてください。\r\nコンテナに直接届かない場合（NAT配下など）は、ホスト側で sshd(22) を incus config device proxy で転送してください。",
            label, magic_line
        );
    }
    let login_user = if st.cfg.term_user.is_empty() { "user".to_string() } else { st.cfg.term_user.clone() };
    let magic_line = magic
        .map(|m| format!("     Tailscale 利用時はマジックDNS名（ホスト名）でも接続できます:\r\n    例: ssh -L 8080:localhost:8080 {}@{}\r\n", login_user, m))
        .unwrap_or_default();
    format!(
        "— 一時SSH: 有効化しました（対象: ホスト）—\r\n  SSH 接続ユーザー: {}\r\n  SSH パスワード  : （{} の現在のログインパスワード）\r\n  SSH ポート      : 22\r\n  キーリング連携  : 有効（D-Bus / Secret Service 経由でキーリングを読み取ります）\r\n\r\n  1) 手元PCのターミナルで、ホストへ SSH 接続して認証URLのコールバックポートを転送する:\r\n       ssh -L <PORT>:localhost:<PORT> {}@<ホストのIP>\r\n     例: ssh -L 8080:localhost:8080 {}@192.168.1.10\r\n{}  2) 接続したら「agy」と入力して認証を開始する（認証 URL が表示されます）\r\n     ※ ホスト側のキーリングを読み取れる状態で実行され、認証トークンが保存されます\r\n  3) 手元PCのブラウザで認証 URL を開いて認証する\r\n\r\n認証完了後は「一時SSH」ボタンをもう一度押して OFF にしてください（SSH / キーリング設定を元に戻します）。",
        login_user, login_user, login_user, login_user, magic_line
    )
}

pub async fn ssh_temp_get(State(st): State<Shared>) -> Json<Value> {
    let cur = st.ssh_temp.lock().unwrap().clone();
    Json(json!({
        "on": cur["on"],
        "target": cur["target"],
        "container": st.container_json(),
        "termUser": st.cfg.term_user,
    }))
}

pub async fn ssh_temp_post(State(st): State<Shared>, body: Bytes) -> Response {
    match ssh_temp_post_inner(&st, &body).await {
        Ok(mut v) => {
            if let Some(code) = v.get("__status").and_then(|c| c.as_u64()) {
                if let Some(o) = v.as_object_mut() { o.remove("__status"); }
                return (StatusCode::from_u16(code as u16).unwrap(), Json(v)).into_response();
            }
            Json(v).into_response()
        }
        Err(e) => e.into_response(),
    }
}

async fn ssh_temp_post_inner(st: &Shared, body: &Bytes) -> ApiResult<Value> {
    let b = body_json(body);
    let on = b["on"].as_bool().unwrap_or(false);
    let cur = st.ssh_temp.lock().unwrap().clone();
    if on == cur["on"].as_bool().unwrap_or(false) {
        return Ok(json!({"ok": true, "on": cur["on"], "target": cur["target"]}));
    }
    let container_target = st
        .container()
        .map(|c| json!({"type": "container", "name": c.name}))
        .unwrap_or_else(|| json!({"type": "host"}));
    let target = if on {
        container_target
    } else if !cur["target"].is_null() {
        cur["target"].clone()
    } else {
        container_target
    };
    if on && target["type"].as_str() == Some("host") && !st.cfg.is_root {
        return Err(ApiError::new(403, "ホスト側の一時SSHには root 権限が必要です"));
    }
    if on {
        if !b["installSshd"].as_bool().unwrap_or(false) && !sshd_installed(st, &target).await {
            // needSshdInstall フラグ付き 409（フロントの確認ダイアログ用）
            return Ok(json!({
                "error": "openssh-server がインストールされていません",
                "needSshdInstall": true,
                "target": target,
                "__status": 409,
            }));
        }
        if b["installSshd"].as_bool().unwrap_or(false) {
            install_openssh(st, &target).await?;
        }
        let script = if target["type"].as_str() == Some("container") { SSH_ON_CONTAINER } else { SSH_ON_HOST };
        run_ssh_script(st, script, &target).await?;
        *st.ssh_temp.lock().unwrap() = json!({"on": true, "target": target});
    } else {
        let script = if target["type"].as_str() == Some("container") { SSH_OFF_CONTAINER } else { SSH_OFF_HOST };
        run_ssh_script(st, script, &target).await?;
        *st.ssh_temp.lock().unwrap() = json!({"on": false, "target": null});
    }
    let cur = st.ssh_temp.lock().unwrap().clone();
    let _ = write_state_file(&st.cfg.ssh_state_file(), &cur).await;
    Ok(json!({
        "ok": true,
        "on": cur["on"],
        "target": cur["target"],
        "guide": if on { ssh_guide_on(st, &target).await } else { "— 一時SSH: 無効化しました（SSH 設定を元に戻しました）—".to_string() },
    }))
}

// ================= ファイル =================

pub async fn tree(State(st): State<Shared>, uri: axum::http::Uri) -> ApiResult<Json<Value>> {
    let show_hidden = q(&uri, "hidden") == "1";
    let path = q(&uri, "path");
    if st.container().is_some() {
        return Ok(Json(container_tree(&st, &path, show_hidden).await?));
    }
    let abs = st.cfg.resolve_rel(&path)?;
    let meta = tokio::fs::metadata(&abs).await?;
    if !meta.is_dir() {
        return Err(ApiError::new(400, "not a directory"));
    }
    let hidden = hidden_names();
    let mut entries = Vec::new();
    let mut rd = tokio::fs::read_dir(&abs).await?;
    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if !show_hidden && (name.starts_with('.') || hidden.contains(name.as_str())) {
            continue;
        }
        let full = abs.join(&name);
        let Ok(m) = tokio::fs::metadata(&full).await else { continue };
        entries.push(json!({
            "name": name,
            "type": if m.is_dir() { "dir" } else { "file" },
            "path": st.cfg.rel_of(&full),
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
    Ok(Json(json!({"path": st.cfg.rel_of(&abs), "entries": entries})))
}

fn download_response(data: Vec<u8>, filename: &str, content_type: &str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", filename)),
            (header::CONTENT_LENGTH, data.len().to_string()),
        ],
        data,
    )
        .into_response()
}

pub async fn file_get(State(st): State<Shared>, uri: axum::http::Uri) -> Response {
    match file_get_inner(&st, &uri).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn file_get_inner(st: &Shared, uri: &axum::http::Uri) -> ApiResult<Response> {
    let p = q(uri, "path");
    if p.is_empty() {
        return Err(ApiError::new(400, "path required"));
    }
    use base64::Engine;
    if st.container().is_some() {
        let r = run_container(st, &["cat", &p], 60000, None).await?;
        let buf = r.stdout;
        if q(uri, "download") == "1" {
            let name = p.rsplit('/').next().unwrap_or(&p).to_string();
            return Ok(download_response(buf, &name, "application/octet-stream"));
        }
        if buf.contains(&0) {
            return Ok(Json(json!({
                "path": p, "type": "binary", "size": buf.len(), "mtime": now_ms(),
                "base64": base64::engine::general_purpose::STANDARD.encode(&buf),
            }))
            .into_response());
        }
        return Ok(Json(json!({
            "path": p, "type": "text",
            "content": String::from_utf8_lossy(&buf),
            "size": buf.len(), "mtime": now_ms(),
        }))
        .into_response());
    }
    let abs = st.cfg.resolve_rel(&p)?;
    let buf = tokio::fs::read(&abs).await?;
    let meta = tokio::fs::metadata(&abs).await?;
    if q(uri, "download") == "1" {
        let name = abs.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        return Ok(download_response(buf, &name, "application/octet-stream"));
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if buf.contains(&0) {
        Ok(Json(json!({
            "path": st.cfg.rel_of(&abs), "type": "binary", "size": meta.len(), "mtime": mtime,
            "base64": base64::engine::general_purpose::STANDARD.encode(&buf),
        }))
        .into_response())
    } else {
        Ok(Json(json!({
            "path": st.cfg.rel_of(&abs), "type": "text",
            "content": String::from_utf8_lossy(&buf),
            "size": meta.len(), "mtime": mtime,
        }))
        .into_response())
    }
}

pub async fn file_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let p = js_string(&b["path"]);
    if p.is_empty() {
        return Err(ApiError::new(400, "path required"));
    }
    use base64::Engine;
    let buf: Vec<u8> = if let Some(b64) = b["base64"].as_str().filter(|s| !s.is_empty()) {
        base64::engine::general_purpose::STANDARD.decode(b64).unwrap_or_default()
    } else {
        js_string(&b["content"]).into_bytes()
    };
    if st.container().is_some() {
        if let Some(parent) = p.rfind('/').map(|i| &p[..i]).filter(|s| !s.is_empty()) {
            run_container(&st, &["mkdir", "-p", parent], 30000, None).await?;
        }
        run_container(&st, &["tee", &p], 60000, Some(buf)).await?;
        return Ok(Json(json!({"ok": true, "path": p})));
    }
    let abs = st.cfg.resolve_rel(&p)?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&abs, buf).await?;
    Ok(Json(json!({"ok": true, "path": st.cfg.rel_of(&abs)})))
}

pub async fn file_upload(State(st): State<Shared>, uri: axum::http::Uri, body: Bytes) -> ApiResult<Json<Value>> {
    let dir = q(&uri, "dir");
    let name = q(&uri, "name").rsplit('/').next().unwrap_or("").to_string();
    if name.is_empty() {
        return Err(ApiError::new(400, "name required"));
    }
    if st.container().is_some() {
        let target = if dir.is_empty() { name.clone() } else { format!("{}/{}", dir, name) };
        if !dir.is_empty() {
            run_container(&st, &["mkdir", "-p", &dir], 30000, None).await?;
        }
        run_container(&st, &["tee", &target], 120000, Some(body.to_vec())).await?;
        return Ok(Json(json!({"ok": true, "path": target})));
    }
    let rel = if dir.is_empty() { name } else { format!("{}/{}", dir, name) };
    let abs = st.cfg.resolve_rel(&rel)?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&abs, &body).await?;
    Ok(Json(json!({"ok": true, "path": st.cfg.rel_of(&abs)})))
}

pub async fn file_rename(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let from = js_string(&b["from"]);
    let to = js_string(&b["to"]);
    if from.is_empty() || to.is_empty() {
        return Err(ApiError::new(400, "from and to required"));
    }
    if st.container().is_some() {
        if let Some(parent) = to.rfind('/').map(|i| &to[..i]).filter(|s| !s.is_empty()) {
            run_container(&st, &["mkdir", "-p", parent], 30000, None).await?;
        }
        run_container(&st, &["mv", &from, &to], 60000, None).await?;
        return Ok(Json(json!({"ok": true})));
    }
    let a = st.cfg.resolve_rel(&from)?;
    let bb = st.cfg.resolve_rel(&to)?;
    st.cfg.assert_not_root(&a)?;
    st.cfg.assert_not_root(&bb)?;
    if let Some(parent) = bb.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::rename(&a, &bb).await?;
    Ok(Json(json!({"ok": true})))
}

pub async fn file_mkdir(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let p = js_string(&b["path"]);
    if st.container().is_some() {
        run_container(&st, &["mkdir", "-p", &p], 30000, None).await?;
        return Ok(Json(json!({"ok": true, "path": p})));
    }
    let abs = st.cfg.resolve_rel(&p)?;
    tokio::fs::create_dir_all(&abs).await?;
    Ok(Json(json!({"ok": true, "path": st.cfg.rel_of(&abs)})))
}

pub async fn file_delete(State(st): State<Shared>, uri: axum::http::Uri) -> ApiResult<Json<Value>> {
    let p = q(&uri, "path");
    if p.is_empty() {
        return Err(ApiError::new(400, "path required"));
    }
    if st.container().is_some() {
        run_container(&st, &["rm", "-rf", &p], 60000, None).await?;
        return Ok(Json(json!({"ok": true})));
    }
    let abs = st.cfg.resolve_rel(&p)?;
    st.cfg.assert_not_root(&abs)?;
    if abs.is_dir() {
        tokio::fs::remove_dir_all(&abs).await?;
    } else {
        let _ = tokio::fs::remove_file(&abs).await;
    }
    Ok(Json(json!({"ok": true})))
}

// ---- フォルダの ZIP ダウンロード（STORE・無圧縮、server.js と同じ形式） ----

fn crc32(buf: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (n, t) in table.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb88320 ^ (c >> 1) } else { c >> 1 };
        }
        *t = c;
    }
    let mut c = 0xffffffffu32;
    for &b in buf {
        c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffffffff
}

fn collect_entries(dir: &Path, rel: &str, out: &mut Vec<(String, Option<Vec<u8>>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let full = entry.path();
        let rel_name = if rel.is_empty() { name } else { format!("{}/{}", rel, name) };
        let Ok(m) = std::fs::metadata(&full) else { continue };
        if m.is_dir() {
            out.push((format!("{}/", rel_name), None));
            collect_entries(&full, &rel_name, out);
        } else if let Ok(data) = std::fs::read(&full) {
            out.push((rel_name, Some(data)));
        }
    }
}

pub async fn file_zip(State(st): State<Shared>, uri: axum::http::Uri) -> Response {
    match file_zip_inner(&st, &uri).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn file_zip_inner(st: &Shared, uri: &axum::http::Uri) -> ApiResult<Response> {
    let p = q(uri, "path");
    if st.container().is_some() {
        let base = p.split('/').filter(|s| !s.is_empty()).last().unwrap_or("root").to_string();
        let dir = if p.is_empty() { "/".to_string() } else { p.clone() };
        let r = run_container(st, &["tar", "-C", &dir, "-czf", "-", "."], 300000, None).await?;
        return Ok(download_response(r.stdout, &format!("{}.tar.gz", base), "application/gzip"));
    }
    let abs = st.cfg.resolve_rel(&p)?;
    let meta = tokio::fs::metadata(&abs).await?;
    if !meta.is_dir() {
        return Err(ApiError::new(400, "not a directory"));
    }
    let base = abs.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut entries: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    collect_entries(&abs, "", &mut entries);

    use chrono::Timelike;
    let now = chrono::Local::now();
    let time = ((now.hour() << 11) | (now.minute() << 5) | (now.second() >> 1)) as u16;
    let date = ((((now.year() - 1980) as u32) << 9) | (now.month() << 5) | now.day()) as u16;

    let mut zip: Vec<u8> = Vec::new();
    let mut central: Vec<(Vec<u8>, u32, u32, u32)> = Vec::new();
    for (name, data) in &entries {
        let name_buf = name.as_bytes();
        let size = data.as_ref().map(|d| d.len()).unwrap_or(0) as u32;
        let crc = data.as_ref().map(|d| crc32(d)).unwrap_or(0);
        let offset = zip.len() as u32;
        zip.extend_from_slice(&0x04034b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&time.to_le_bytes());
        zip.extend_from_slice(&date.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&size.to_le_bytes());
        zip.extend_from_slice(&size.to_le_bytes());
        zip.extend_from_slice(&(name_buf.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name_buf);
        if let Some(d) = data {
            zip.extend_from_slice(d);
        }
        central.push((name_buf.to_vec(), crc, size, offset));
    }
    let cd_start = zip.len() as u32;
    for (name_buf, crc, size, offset) in &central {
        zip.extend_from_slice(&0x02014b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&time.to_le_bytes());
        zip.extend_from_slice(&date.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&size.to_le_bytes());
        zip.extend_from_slice(&size.to_le_bytes());
        zip.extend_from_slice(&(name_buf.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&offset.to_le_bytes());
        zip.extend_from_slice(name_buf);
    }
    let cd_len = zip.len() as u32 - cd_start;
    zip.extend_from_slice(&0x06054b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&(central.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(central.len() as u16).to_le_bytes());
    zip.extend_from_slice(&cd_len.to_le_bytes());
    zip.extend_from_slice(&cd_start.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());

    Ok(download_response(zip, &format!("{}.zip", base), "application/zip"))
}

use chrono::Datelike;

// ================= メモ / ターミナル保存 / 状態 =================

pub async fn memo_get(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    if let Some(parent) = st.cfg.memo_file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let content = match tokio::fs::read(&st.cfg.memo_file).await {
        Ok(raw) => String::from_utf8_lossy(&raw).to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::write(&st.cfg.memo_file, "").await?;
            String::new()
        }
        Err(e) => return Err(e.into()),
    };
    Ok(Json(json!({"path": st.cfg.memo_file.to_string_lossy(), "content": content})))
}

pub async fn memo_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    if let Some(parent) = st.cfg.memo_file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&st.cfg.memo_file, js_string(&b["content"])).await?;
    Ok(Json(json!({"ok": true, "path": st.cfg.memo_file.to_string_lossy()})))
}

pub async fn terminal_save_md(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    tokio::fs::create_dir_all(&st.cfg.term_md_dir).await?;
    let now = chrono::Local::now();
    let ymd = format!("{:04}{:02}{:02}", now.year(), now.month(), now.day());
    let mut max = 0u64;
    if let Ok(rd) = std::fs::read_dir(&st.cfg.term_md_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix(&format!("{}-", ymd)) {
                if let Some(num) = rest.strip_suffix(".md") {
                    if let Ok(n) = num.parse::<u64>() {
                        max = max.max(n);
                    }
                }
            }
        }
    }
    let content = js_string(&b["text"]);
    let mut n = max + 1;
    let file: PathBuf = loop {
        let candidate = st.cfg.term_md_dir.join(format!("{}-{}.md", ymd, n));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut f) => {
                use std::io::Write;
                f.write_all(content.as_bytes())?;
                break candidate;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e.into()),
        }
    };
    Ok(Json(json!({
        "ok": true,
        "file": file.to_string_lossy(),
        "name": file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
    })))
}

pub async fn term_state_get(State(st): State<Shared>) -> Json<Value> {
    Json(json!({"state": read_state_file(&st.cfg.term_state_file(), Value::Null).await}))
}

pub async fn term_state_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    if b.get("state").is_none() {
        return Err(ApiError::new(400, "state required"));
    }
    write_state_file(&st.cfg.term_state_file(), &b["state"]).await?;
    Ok(Json(json!({"ok": true})))
}
