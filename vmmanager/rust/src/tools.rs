// ツール系ルート (app.py 4265〜5059 行の移植)。
// image-to-disk / upload / download-iso / image-to-mount。
// libvirt 操作は Python の libvirt バインディングの代わりに virsh 経由で行う。
use crate::common::{json_err, json_ok, render, run_timeout, virsh, AppState};
use axum::body::Bytes;
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::io::AsyncWriteExt;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/tools/image-to-disk", get(image_to_disk))
        .route("/tools/upload", get(tool_upload))
        .route("/api/upload", post(api_upload))
        .route("/api/upload/delete", post(api_upload_delete))
        .route("/api/download-iso", post(api_download_iso))
        .route("/api/download-iso/cancel", post(api_download_iso_cancel))
        .route("/api/download-iso/status", get(api_download_iso_status))
        .route("/api/image-to-disk/write", post(api_image_to_disk_write))
        .route("/tools/image-to-mount", get(image_to_mount))
        .route("/api/image-to-mount/status", get(api_image_to_mount_status))
        .route("/api/image-to-mount/mount", post(api_image_to_mount_mount))
        .route("/api/image-to-mount/unmount", post(api_image_to_mount_unmount))
}

// ---------- 共通補助 ----------

/// werkzeug.utils.secure_filename 相当。
/// 非 ASCII は落とし、空白区切りを "_" で繋ぎ、[A-Za-z0-9_.-] 以外を除去し、
/// 前後の '.' '_' を剥がす (NFKD 分解は行わないため é 等は落ちる)。
fn secure_filename(filename: &str) -> String {
    let replaced = filename.replace('/', " ");
    let joined = replaced
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_");
    let filtered: String = joined
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .collect();
    filtered.trim_matches(|c| c == '.' || c == '_').to_string()
}

/// shutil.disk_usage(path).free 相当 (statvfs)。失敗時は None。
fn disk_free(path: &Path) -> Option<u64> {
    let cstr = std::ffi::CString::new(path.as_os_str().to_string_lossy().as_bytes()).ok()?;
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(cstr.as_ptr(), &mut st) != 0 {
            return None;
        }
        // Python の free は f_bavail * f_frsize
        Some((st.f_bavail as u64) * (st.f_frsize as u64))
    }
}

/// app.py の _ensure_qemu_traverse 相当。親ディレクトリへ o+x を補う。
fn ensure_qemu_traverse(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut d = match abs.parent() {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    loop {
        match std::fs::metadata(&d) {
            Ok(md) => {
                let mode = md.permissions().mode();
                if md.is_dir() && mode & 0o001 == 0 {
                    let _ = std::fs::set_permissions(
                        &d,
                        std::fs::Permissions::from_mode((mode & 0o7777) | 0o001),
                    );
                }
            }
            Err(_) => return,
        }
        match d.parent() {
            Some(p) if p != d => d = p.to_path_buf(),
            _ => return,
        }
    }
}

/// app.py の _fix_vol_perms 相当 (chown 候補を順に試し chmod 0644)。
async fn fix_vol_perms(path: &Path) {
    ensure_qemu_traverse(path);
    let p = path.to_string_lossy().to_string();
    for owner in ["libvirt-qemu:kvm", "libvirt-qemu:libvirt", "qemu:kvm", "root:kvm"] {
        let out = run_timeout("chown", &[owner, &p], 10_000).await;
        if out.code == 0 {
            break;
        }
    }
    run_timeout("chmod", &["0644", &p], 10_000).await;
}

/// app.py の _default_pool_dir 相当。default プールの target/path、失敗時は VM_DIR。
async fn default_pool_dir(vm_dir: &Path) -> PathBuf {
    let _ = virsh(&["pool-refresh", "default"]).await;
    if let Ok(xml) = virsh(&["pool-dumpxml", "default"]).await {
        if let Ok(doc) = roxmltree::Document::parse(&xml) {
            for node in doc.descendants() {
                if node.has_tag_name("path") {
                    if let Some(parent) = node.parent() {
                        if parent.has_tag_name("target") {
                            if let Some(text) = node.text() {
                                return PathBuf::from(text);
                            }
                        }
                    }
                }
            }
        }
    }
    vm_dir.to_path_buf()
}

/// app.py の _file_in_use 相当。全ドメイン (稼働中+定義済み) の disk/source を調べる。
async fn file_in_use(path: &Path) -> Vec<String> {
    let mut in_use = Vec::new();
    let path_str = path.to_string_lossy().to_string();
    let names = match virsh(&["list", "--all", "--name"]).await {
        Ok(out) => out,
        Err(_) => return in_use,
    };
    for name in names.lines().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Ok(xml) = virsh(&["dumpxml", name]).await {
            if let Ok(doc) = roxmltree::Document::parse(&xml) {
                let used = doc.descendants().any(|n| {
                    n.has_tag_name("source")
                        && n.parent().map(|p| p.has_tag_name("disk")).unwrap_or(false)
                        && n.attribute("file") == Some(path_str.as_str())
                });
                if used {
                    in_use.push(name.to_string());
                }
            }
        }
    }
    in_use
}

/// リクエスト JSON を読む。不正・空は {} (Flask の request.json or {} の緩和)。
fn json_body(body: &Bytes) -> Value {
    if body.is_empty() {
        return json!({});
    }
    serde_json::from_slice(body).unwrap_or_else(|_| json!({}))
}

/// data.get(key) or "" を strip した文字列 (非文字列は空)。
fn str_field(data: &Value, key: &str) -> String {
    data.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 文字列末尾 n 文字 (Python の s[-n:])。
fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        chars[chars.len() - n..].iter().collect()
    }
}

enum TailError {
    Timeout,
    Other(String),
}

/// app.py の _cmd_tail_output 相当。stdout/stderr を一時ファイルへ合流させ
/// 末尾 4000 文字を返す。タイムアウト時は子プロセスを kill する
/// (Python は kill しないが、書き込み継続を防ぐためここでは止める)。
async fn cmd_tail_output(cmd: &[String], timeout_secs: u64) -> Result<(i32, String), TailError> {
    static COUNTER: Mutex<u64> = Mutex::new(0);
    let seq = {
        let mut c = COUNTER.lock().unwrap();
        *c += 1;
        *c
    };
    let tmp_path = std::env::temp_dir().join(format!("vmm-tail-{}-{}", std::process::id(), seq));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .map_err(|e| TailError::Other(e.to_string()))?;
    let file2 = file
        .try_clone()
        .map_err(|e| TailError::Other(e.to_string()))?;
    let mut child = tokio::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(std::process::Stdio::from(file))
        .stderr(std::process::Stdio::from(file2))
        .spawn()
        .map_err(|e| TailError::Other(e.to_string()))?;
    let status = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        child.wait(),
    )
    .await
    {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(TailError::Other(e.to_string()));
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = std::fs::remove_file(&tmp_path);
            return Err(TailError::Timeout);
        }
    };
    let data = std::fs::read_to_string(&tmp_path).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp_path);
    let tail = if data.is_empty() {
        String::new()
    } else {
        tail_chars(&data, 4000)
    };
    Ok((status.code().unwrap_or(-1), tail))
}

// ---------- image-to-disk / upload ページ ----------

async fn image_to_disk(State(state): State<AppState>) -> Response {
    render(&state.cfg, "image_to_disk.html", json!({})).await
}

async fn tool_upload(State(state): State<AppState>) -> Response {
    let pool_dir = default_pool_dir(&state.cfg.vm_dir).await;
    let free_gb = disk_free(&pool_dir)
        .map(|f| f / (1024 * 1024 * 1024))
        .unwrap_or(0);
    render(
        &state.cfg,
        "upload.html",
        json!({
            "pool_dir": pool_dir.to_string_lossy(),
            "pool_name": "default",
            "free_gb": free_gb,
        }),
    )
    .await
}

// ---------- アップロード ----------

async fn api_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let pool_dir = default_pool_dir(&state.cfg.vm_dir).await;

    // "file" フィールドを探す
    let mut field = loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    break field;
                }
            }
            _ => {
                return json_err(StatusCode::BAD_REQUEST, "ファイルが選択されていません");
            }
        }
    };
    let raw_name = field.file_name().unwrap_or("").to_string();
    if raw_name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "ファイルが選択されていません");
    }
    let filename = secure_filename(&raw_name);
    let lower = filename.to_lowercase();
    if !(lower.ends_with(".iso") || lower.ends_with(".qcow2") || lower.ends_with(".img")) {
        return json_err(
            StatusCode::BAD_REQUEST,
            ".iso / .qcow2 / .img ファイルのみアップロードできます",
        );
    }

    if let Some(free_bytes) = disk_free(&pool_dir) {
        let length: u64 = headers
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if length > 0 && free_bytes < length {
            return json_err(
                StatusCode::BAD_REQUEST,
                "ストレージの空き容量が不足しています",
            );
        }
    }

    let dest = pool_dir.join(&filename);
    let save_result: Result<(), String> = async {
        let mut out = tokio::fs::File::create(&dest)
            .await
            .map_err(|e| e.to_string())?;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    out.write_all(&chunk).await.map_err(|e| e.to_string())?;
                }
                Ok(None) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        out.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(e) = save_result {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("保存に失敗しました: {}", e),
        );
    }

    fix_vol_perms(&dest).await;

    let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    json_ok(json!({
        "success": true,
        "name": filename,
        "path": dest.to_string_lossy(),
        "size_mb": size / (1024 * 1024),
    }))
}

async fn api_upload_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let data = json_body(&body);
    let filename = str_field(&data, "name");
    if filename.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "ファイル名を指定してください");
    }
    let pool_dir = default_pool_dir(&state.cfg.vm_dir).await;
    let safe = secure_filename(&filename);
    if safe != filename {
        return json_err(StatusCode::BAD_REQUEST, "不正なファイル名です");
    }
    let path = pool_dir.join(&safe);
    if !path.is_file() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("ファイルが見つかりません: {}", filename),
        );
    }
    let in_use = file_in_use(&path).await;
    if !in_use.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("VM「{}」で使用中のため削除できません", in_use.join(", ")),
        );
    }
    match std::fs::remove_file(&path) {
        Ok(()) => json_ok(json!({ "success": true })),
        Err(e) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("削除に失敗しました: {}", e),
        ),
    }
}

// ---------- ISO ダウンロード (バックグラウンド) ----------

struct DownloadState {
    running: bool,
    success: Option<bool>,
    log: String,
    filename: String,
    path: String,
    cancelled: bool,
    total: i64,
    received: i64,
    pid: Option<u32>,
}

static DOWNLOAD: Mutex<DownloadState> = Mutex::new(DownloadState {
    running: false,
    success: None,
    log: String::new(),
    filename: String::new(),
    path: String::new(),
    cancelled: false,
    total: -1,
    received: 0,
    pid: None,
});

async fn api_download_iso(State(state): State<AppState>, body: Bytes) -> Response {
    let data = json_body(&body);
    let url = str_field(&data, "url");
    if url.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "URLを入力してください");
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "http:// または https:// で始まるURLを指定してください",
        );
    }
    // urlparse(url).path の basename (クエリ・フラグメント除去、末尾 / は空)
    let after_scheme = url.splitn(2, "://").nth(1).unwrap_or("");
    let path_part = match after_scheme.find('/') {
        Some(i) => &after_scheme[i..],
        None => "",
    };
    let path_part = path_part
        .split(|c| c == '?' || c == '#')
        .next()
        .unwrap_or("");
    let base = if path_part.ends_with('/') {
        ""
    } else {
        path_part.rsplit('/').next().unwrap_or("")
    };
    let filename = secure_filename(base);
    if filename.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "URLからファイル名を取得できませんでした",
        );
    }

    let pool_dir = default_pool_dir(&state.cfg.vm_dir).await;
    let dest = pool_dir.join(&filename);
    if dest.exists() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("同名のファイルが既に存在します: {}", filename),
        );
    }

    {
        let st = DOWNLOAD.lock().unwrap();
        if st.running {
            return json_err(StatusCode::CONFLICT, "ダウンロードが既に実行中です");
        }
    }
    // 事前の HEAD で総サイズを取得して進捗バーに使う。失敗時は -1。
    let mut total: i64 = -1;
    if let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        if let Ok(resp) = client
            .head(&url)
            .header("User-Agent", "VM-Manager")
            .send()
            .await
        {
            if let Some(len) = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
            {
                if !len.is_empty() && len.chars().all(|c| c.is_ascii_digit()) {
                    total = len.parse().unwrap_or(-1);
                }
            }
        }
    }

    let dest_str = dest.to_string_lossy().to_string();
    let child = tokio::process::Command::new("wget")
        .args(["-O", &dest_str, &url])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    };
    {
        let mut st = DOWNLOAD.lock().unwrap();
        if st.running {
            // HEAD 中に別ダウンロードが始まっていた場合はこちらを止める
            let _ = child.start_kill();
            return json_err(StatusCode::CONFLICT, "ダウンロードが既に実行中です");
        }
        st.running = true;
        st.success = None;
        st.log = String::new();
        st.filename = filename.clone();
        st.path = dest_str.clone();
        st.cancelled = false;
        st.total = total;
        st.received = 0;
        st.pid = child.id();
    }

    tokio::spawn(async move {
        match child.wait_with_output().await {
            Ok(out) => {
                let code = out.status.code().unwrap_or(-1);
                let log = tail_chars(
                    format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&out.stderr),
                        String::from_utf8_lossy(&out.stdout)
                    )
                    .trim(),
                    5000,
                );
                if code != 0 {
                    let _ = std::fs::remove_file(&dest_str);
                }
                let mut st = DOWNLOAD.lock().unwrap();
                st.success = Some(code == 0);
                st.log = log;
            }
            Err(e) => {
                let mut st = DOWNLOAD.lock().unwrap();
                st.success = Some(false);
                st.log = e.to_string();
            }
        }
        let mut st = DOWNLOAD.lock().unwrap();
        st.pid = None;
        st.running = false;
    });

    json_ok(json!({ "success": true, "filename": filename }))
}

async fn api_download_iso_cancel() -> Response {
    let pid = {
        let mut st = DOWNLOAD.lock().unwrap();
        if !st.running || st.pid.is_none() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "ダウンロードは実行中ではありません",
            );
        }
        st.cancelled = true;
        st.pid.unwrap()
    };
    // terminate -> 5 秒待つ -> kill -> 5 秒待つ (Python と同じ手順)
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    if wait_download_done(5).await {
        return json_ok(json!({ "success": true }));
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    if wait_download_done(5).await {
        return json_ok(json!({ "success": true }));
    }
    json_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "キャンセルに失敗しました: ダウンロードプロセスが終了しませんでした",
    )
}

async fn wait_download_done(secs: u64) -> bool {
    for _ in 0..secs * 10 {
        if !DOWNLOAD.lock().unwrap().running {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    !DOWNLOAD.lock().unwrap().running
}

async fn api_download_iso_status() -> Response {
    let (running, success, log, filename, path, cancelled, total) = {
        let st = DOWNLOAD.lock().unwrap();
        (
            st.running,
            st.success,
            st.log.clone(),
            st.filename.clone(),
            st.path.clone(),
            st.cancelled,
            st.total,
        )
    };
    let received: i64 = if Path::new(&path).is_file() {
        std::fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0)
    } else {
        0
    };
    json_ok(json!({
        "running": running,
        "success": success,
        "log": log,
        "filename": filename,
        "path": path,
        "cancelled": cancelled,
        "total": total,
        "received": received,
        "size_mb": received / (1024 * 1024),
        "size_bytes": received,
    }))
}

// ---------- image-to-disk 書き込み ----------

/// app.py の _block_device_mounted 相当。lsblk ツリー内に同名で
/// マウントポイントを持つノードがあるか。
async fn block_device_mounted(path: &str) -> bool {
    let name = Path::new(path.trim_end_matches('/'))
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let out = run_timeout("lsblk", &["-J", "-o", "NAME,MOUNTPOINT"], 5_000).await;
    if out.code != 0 {
        return false;
    }
    let data: Value = match serde_json::from_str(&out.stdout) {
        Ok(v) => v,
        Err(_) => return false,
    };
    fn check(dev: &Value, name: &str) -> bool {
        if dev.get("name").and_then(|v| v.as_str()) == Some(name)
            && dev
                .get("mountpoint")
                .map(|v| !v.is_null() && v.as_str() != Some(""))
                .unwrap_or(false)
        {
            return true;
        }
        if let Some(children) = dev.get("children").and_then(|v| v.as_array()) {
            return children.iter().any(|c| check(c, name));
        }
        false
    }
    data.get("blockdevices")
        .and_then(|v| v.as_array())
        .map(|devs| devs.iter().any(|d| check(d, &name)))
        .unwrap_or(false)
}

/// app.py の _source_fits_target 相当。判定不能時は (true, "")。
async fn source_fits_target(source: &str, target: &str) -> (bool, String) {
    let tname = Path::new(target.trim_end_matches('/'))
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let out = run_timeout(
        "qemu-img",
        &["info", "--output=json", source],
        30_000,
    )
    .await;
    if out.code != 0 {
        return (true, String::new());
    }
    let parsed: Result<Value, _> = serde_json::from_str(&out.stdout);
    let src_size = match parsed {
        Ok(v) => v
            .get("virtual-size")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        Err(_) => return (true, String::new()),
    };
    let tgt_size = match std::fs::read_to_string(format!("/sys/class/block/{}/size", tname)) {
        Ok(s) => match s.trim().parse::<u64>() {
            Ok(n) => n * 512,
            Err(_) => return (true, String::new()),
        },
        Err(_) => return (true, String::new()),
    };
    if src_size > tgt_size {
        return (
            false,
            format!(
                "ソースのサイズ ({} MB) がターゲット ({} MB) より大きいため書き込めません",
                src_size / (1024 * 1024),
                tgt_size / (1024 * 1024)
            ),
        );
    }
    (true, String::new())
}

async fn api_image_to_disk_write(body: Bytes) -> Response {
    let data = json_body(&body);
    let source = str_field(&data, "source");
    let target = str_field(&data, "target");

    if source.is_empty() || target.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ソースとターゲットを指定してください",
        );
    }
    let source_lower = source.to_lowercase();
    if !(source_lower.ends_with(".qcow2") || source_lower.ends_with(".img")) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ソースは .qcow2 または .img ファイルを指定してください",
        );
    }
    if !Path::new(&source).is_file() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("ソースファイルが見つかりません: {}", source),
        );
    }
    if !target.starts_with("/dev/") || !Path::new(&target).exists() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("ターゲットが見つかりません: {}", target),
        );
    }
    {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::metadata(&target) {
            Ok(md) => {
                if !md.file_type().is_block_device() {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        format!("ターゲットはブロックデバイスではありません: {}", target),
                    );
                }
            }
            Err(_) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("ターゲットの確認に失敗しました: {}", target),
                );
            }
        }
    }
    let tname = Path::new(target.trim_end_matches('/'))
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if Path::new(&format!("/sys/class/block/{}/partition", tname)).exists() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("パーティションではなくディスク全体を指定してください: {}", target),
        );
    }
    if block_device_mounted(&target).await {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "ターゲットはマウント中です。アンマウントしてから実行してください: {}",
                target
            ),
        );
    }
    let (fits, size_msg) = source_fits_target(&source, &target).await;
    if !fits {
        return json_err(StatusCode::BAD_REQUEST, size_msg);
    }

    let cmd: Vec<String> = if source_lower.ends_with(".qcow2") {
        vec![
            "qemu-img".into(),
            "convert".into(),
            "-p".into(),
            "-O".into(),
            "raw".into(),
            source.clone(),
            target.clone(),
        ]
    } else {
        vec![
            "dd".into(),
            format!("if={}", source),
            format!("of={}", target),
            "bs=4M".into(),
            "conv=fsync".into(),
            "status=progress".into(),
        ]
    };

    let (rc, output) = match cmd_tail_output(&cmd, 7200).await {
        Ok(v) => v,
        Err(TailError::Timeout) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "書き込みがタイムアウトしました",
            );
        }
        Err(TailError::Other(e)) => {
            return json_err(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    };
    if rc != 0 {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "error": format!("書き込みに失敗しました (exit={})", rc),
                "output": output,
            })),
        )
            .into_response();
    }
    run_timeout("sync", &[], 60_000).await;
    json_ok(json!({ "success": true, "output": output }))
}


// ---------- image-to-mount ----------

fn img_mount_dir(vm_dir: &Path) -> PathBuf {
    vm_dir.join("mnt-img")
}

fn img_mount_state_path(vm_dir: &Path) -> PathBuf {
    vm_dir.join(".img-mount-state.json")
}

fn img_mount_state(vm_dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(img_mount_state_path(vm_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Python の真偽値判定 (空 dict/list/str/None/0 は偽)。
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn save_img_mount_state(vm_dir: &Path, state: &Value) {
    if let Ok(text) = serde_json::to_string_pretty(state) {
        let _ = std::fs::write(img_mount_state_path(vm_dir), text);
    }
}

fn realpath_str(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn img_mounted(path: &str) -> bool {
    let real = realpath_str(path);
    if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() > 1 && realpath_str(parts[1]) == real {
                return true;
            }
        }
    }
    false
}

/// (mount_source, fs_type)。見つからなければ (None, None)。
fn img_mount_fs_info(path: &str) -> (Option<String>, Option<String>) {
    let real = realpath_str(path);
    if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() > 2 && realpath_str(parts[1]) == real {
                return (Some(parts[0].to_string()), Some(parts[2].to_string()));
            }
        }
    }
    (None, None)
}

/// VM_DIR 配下で現在マウント中の mnt-img* パス一覧。
fn img_mount_points(vm_dir: &Path) -> Vec<String> {
    let prefix = img_mount_dir(vm_dir).to_string_lossy().to_string();
    let mut mounts = Vec::new();
    if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() > 1 && parts[1].starts_with(&prefix) {
                mounts.push(parts[1].to_string());
            }
        }
    }
    mounts
}

/// base の全パーティションデバイス、無ければ [base]。最大 30 回リトライ。
async fn list_partition_devices(base: &str) -> Vec<String> {
    let name = Path::new(base)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for _ in 0..30 {
        let out = run_timeout("lsblk", &["-J", "-o", "NAME,TYPE"], 5_000).await;
        if out.code == 0 {
            if let Ok(data) = serde_json::from_str::<Value>(&out.stdout) {
                if let Some(devs) = data.get("blockdevices").and_then(|v| v.as_array()) {
                    for dev in devs {
                        if dev.get("name").and_then(|v| v.as_str()) == Some(name.as_str()) {
                            let parts: Vec<String> = dev
                                .get("children")
                                .and_then(|v| v.as_array())
                                .map(|children| {
                                    children
                                        .iter()
                                        .filter(|c| {
                                            c.get("type").and_then(|v| v.as_str()) == Some("part")
                                        })
                                        .filter_map(|c| {
                                            c.get("name")
                                                .and_then(|v| v.as_str())
                                                .map(|n| format!("/dev/{}", n))
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !parts.is_empty() {
                                return parts;
                            }
                            return vec![base.to_string()];
                        }
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    vec![base.to_string()]
}

async fn detach_loops_for_file(path: &str) {
    let out = run_timeout(
        "losetup",
        &["-j", path, "-O", "NAME", "--noheadings"],
        10_000,
    )
    .await;
    for dev in out.stdout.split_whitespace() {
        run_timeout("losetup", &["-d", dev], 10_000).await;
    }
}

/// (dev, error)
async fn losetup_attach(source: &str) -> (Option<String>, String) {
    let out = run_timeout("losetup", &["-f"], 10_000).await;
    if out.code != 0 {
        let msg = if out.stderr.trim().is_empty() {
            "フリーループデバイスの取得に失敗しました".to_string()
        } else {
            out.stderr.trim().to_string()
        };
        return (None, msg);
    }
    let dev = out.stdout.trim().to_string();
    if !dev.starts_with("/dev/") {
        return (None, "フリーループデバイスの取得に失敗しました".to_string());
    }
    let out = run_timeout("losetup", &["-P", &dev, source], 30_000).await;
    if out.code != 0 {
        let msg = if out.stderr.trim().is_empty() {
            format!("losetup に失敗しました: {}", dev)
        } else {
            out.stderr.trim().to_string()
        };
        return (None, msg);
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    (Some(dev), String::new())
}

/// (dev, mode, error, output)
async fn nbd_attach(source: &str) -> (Option<String>, Option<String>, String, Vec<String>) {
    let mut out_lines = Vec::new();
    run_timeout("modprobe", &["nbd", "max_part=16"], 5_000).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    for i in 0..16 {
        let dev = format!("/dev/nbd{}", i);
        if !Path::new(&dev).exists() {
            continue;
        }
        if Path::new(&format!("/sys/block/nbd{}/pid", i)).exists() {
            continue;
        }
        let r = run_timeout("qemu-nbd", &["--connect", &dev, source], 120_000).await;
        let tail = if !r.stderr.trim().is_empty() {
            r.stderr.trim().to_string()
        } else {
            r.stdout.trim().to_string()
        };
        if !tail.is_empty() {
            out_lines.push(format!("qemu-nbd: {}", tail));
        }
        if r.code == 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            return (Some(dev), Some("nbd".to_string()), String::new(), out_lines);
        }
    }
    (
        None,
        None,
        "qemu-nbd が利用可能な nbd デバイスがありません".to_string(),
        out_lines,
    )
}

async fn img_detach(dev: &str, mode: Option<&str>) {
    let mode = match mode {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => {
            let base = Path::new(dev)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if base.starts_with("nbd") {
                "nbd".to_string()
            } else {
                "raw".to_string()
            }
        }
    };
    if mode == "nbd" {
        run_timeout("qemu-nbd", &["--disconnect", dev], 10_000).await;
    } else {
        run_timeout("losetup", &["-d", dev], 10_000).await;
    }
}

/// パーティションデバイスから基底ブロックデバイスを導く (/dev/nbd0p1 -> /dev/nbd0)。
async fn base_of_device(part_dev: &str) -> Option<String> {
    let out = run_timeout("lsblk", &["-no", "PKNAME", part_dev], 5_000).await;
    let pk = out.stdout.trim();
    if !pk.is_empty() {
        return Some(format!("/dev/{}", pk));
    }
    None
}

async fn image_to_mount(State(state): State<AppState>) -> Response {
    render(&state.cfg, "image_to_mount.html", json!({})).await
}

async fn api_image_to_mount_status(State(state): State<AppState>) -> Response {
    let vm_dir = &state.cfg.vm_dir;
    let state_val = img_mount_state(vm_dir).unwrap_or_else(|| json!({}));
    let mut mounts: Vec<Value> = Vec::new();
    if let Some(list) = state_val.get("mounts").and_then(|v| v.as_array()) {
        for m in list {
            let mp = match m.get("mountpoint").and_then(|v| v.as_str()) {
                Some(s) if !s.is_empty() => s.to_string(),
                _ => continue,
            };
            let mounted = img_mounted(&mp);
            let (mut mount_source, mut fs_type) = (Value::String(String::new()), Value::String(String::new()));
            if mounted {
                let (src, fs) = img_mount_fs_info(&mp);
                mount_source = src.map(Value::String).unwrap_or(Value::Null);
                fs_type = fs.map(Value::String).unwrap_or(Value::Null);
            }
            mounts.push(json!({
                "partition": m.get("partition").cloned().unwrap_or(Value::Null),
                "mountpoint": mp,
                "mounted": mounted,
                "device": mount_source,
                "fs_type": fs_type,
            }));
        }
    }
    let mounted_any = mounts
        .iter()
        .any(|m| m.get("mounted").and_then(|v| v.as_bool()).unwrap_or(false));
    let first = mounts.first().cloned().unwrap_or_else(|| json!({}));
    let device = match first.get("device") {
        Some(v) if py_truthy(v) => v.clone(),
        _ => state_val.get("device").cloned().unwrap_or(Value::Null),
    };
    json_ok(json!({
        "mounted": mounted_any,
        "mounts": mounts,
        "source": state_val.get("source").cloned().unwrap_or(Value::Null),
        "device": device,
        "base_device": state_val.get("base_device").cloned().unwrap_or(Value::Null),
        "mountpoint": first.get("mountpoint").cloned().unwrap_or(Value::Null),
        "fs_type": first.get("fs_type").cloned().unwrap_or(Value::Null),
        "mode": state_val.get("mode").cloned().unwrap_or(Value::Null),
    }))
}

async fn api_image_to_mount_mount(State(state): State<AppState>, body: Bytes) -> Response {
    let vm_dir = state.cfg.vm_dir.clone();
    let mount_dir = img_mount_dir(&vm_dir);
    let data = json_body(&body);
    let source = str_field(&data, "source");

    if source.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "ソースを指定してください");
    }
    let source_lower = source.to_lowercase();
    if !(source_lower.ends_with(".qcow2") || source_lower.ends_with(".img")) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ソースは .qcow2 または .img ファイルを指定してください",
        );
    }
    if !Path::new(&source).is_file() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("ソースファイルが見つかりません: {}", source),
        );
    }
    if let Some(existing) = img_mount_state(&vm_dir) {
        if py_truthy(&existing) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "すでにイメージがマウントされています。先にアンマウントしてください。",
            );
        }
    }
    if !img_mount_points(&vm_dir).is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "既に {}* がマウント中です。先にアンマウントしてください。",
                mount_dir.to_string_lossy()
            ),
        );
    }

    let _ = std::fs::create_dir_all(&mount_dir);
    detach_loops_for_file(&source).await;

    let mut output: Vec<String> = Vec::new();
    let mut mode = String::new();
    let mut base_dev: Option<String> = None;
    let mut temp_raw: Option<String> = None;

    if source_lower.ends_with(".qcow2") {
        let (dev, m, _err, nbd_out) = nbd_attach(&source).await;
        output.extend(nbd_out);
        base_dev = dev;
        if let Some(mm) = m {
            mode = mm;
        }
        if base_dev.is_none() {
            let base_name = Path::new(&source)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let raw_path = std::env::temp_dir()
                .join(format!("vm-mnt-{}.raw", base_name))
                .to_string_lossy()
                .to_string();
            temp_raw = Some(raw_path.clone());
            output.push("qemu-nbd が利用できないため qemu-img convert で raw に変換します".to_string());
            let cmd = vec![
                "qemu-img".to_string(),
                "convert".to_string(),
                "-O".to_string(),
                "raw".to_string(),
                source.clone(),
                raw_path.clone(),
            ];
            let (rc, tail) = match cmd_tail_output(&cmd, 7200).await {
                Ok(v) => v,
                Err(TailError::Timeout) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({
                            "error": "raw への変換に失敗しました",
                            "output": output.join("\n"),
                        })),
                    )
                        .into_response();
                }
                Err(TailError::Other(e)) => {
                    output.push(e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({
                            "error": "raw への変換に失敗しました",
                            "output": output.join("\n"),
                        })),
                    )
                        .into_response();
                }
            };
            output.push(tail.trim().to_string());
            if rc != 0 {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({
                        "error": "raw への変換に失敗しました",
                        "output": output.join("\n"),
                    })),
                )
                    .into_response();
            }
            let (dev, err) = losetup_attach(&raw_path).await;
            if dev.is_none() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({
                        "error": if err.is_empty() { "ループデバイスの接続に失敗しました".to_string() } else { err },
                        "output": output.join("\n"),
                    })),
                )
                    .into_response();
            }
            base_dev = dev;
            mode = "raw".to_string();
        }
    } else {
        let (dev, err) = losetup_attach(&source).await;
        if dev.is_none() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({
                    "error": if err.is_empty() { "ループデバイスの接続に失敗しました".to_string() } else { err },
                    "output": output.join("\n"),
                })),
            )
                .into_response();
        }
        base_dev = dev;
        mode = "raw".to_string();
    }

    let base_dev = base_dev.unwrap_or_default();
    let part_devs = list_partition_devices(&base_dev).await;
    output.push(format!(
        "検出パーティション: {}",
        if part_devs.len() > 1 {
            part_devs.join(", ")
        } else {
            part_devs.first().cloned().unwrap_or_default()
        }
    ));

    let mut mounts: Vec<Value> = Vec::new();
    let mut mount_failures: Vec<String> = Vec::new();
    for (i, part_dev) in part_devs.iter().enumerate() {
        let mountpoint = if i == 0 {
            mount_dir.to_string_lossy().to_string()
        } else {
            format!("{}{}", mount_dir.to_string_lossy(), i + 1)
        };
        let _ = std::fs::create_dir_all(&mountpoint);
        let r = run_timeout("mount", &[part_dev, &mountpoint], 30_000).await;
        if r.code != 0 {
            let msg = format!("{} → {}: {}", part_dev, mountpoint, r.stderr.trim());
            mount_failures.push(msg.clone());
            output.push(format!("マウント失敗: {}", msg));
            continue;
        }
        mounts.push(json!({ "partition": part_dev, "mountpoint": mountpoint }));
        output.push(format!("マウント: {} → {}", part_dev, mountpoint));
    }

    if mounts.is_empty() {
        img_detach(&base_dev, Some(&mode)).await;
        if let Some(raw) = &temp_raw {
            let _ = std::fs::remove_file(raw);
        }
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "error": format!(
                    "マウントできるパーティションがありませんでした。 {}",
                    mount_failures.first().cloned().unwrap_or_default()
                ),
                "output": output.join("\n"),
            })),
        )
            .into_response();
    }

    save_img_mount_state(
        &vm_dir,
        &json!({
            "source": source,
            "mounts": mounts.clone(),
            "base_device": base_dev,
            "mode": mode,
            "temp_raw": temp_raw,
        }),
    );
    output.push(format!("{} 個のパーティションをマウントしました", mounts.len()));
    json_ok(json!({
        "success": true,
        "mounts": mounts,
        "mount_count": mounts.len(),
        "output": output.join("\n"),
    }))
}

/// マウントポイントを使用中のプロセス一覧 (人間可読)。
async fn busy_blockers(mountpoint: &str) -> String {
    let r = run_timeout("fuser", &["-vm", mountpoint], 10_000).await;
    let out = if !r.stderr.trim().is_empty() {
        r.stderr.trim().to_string()
    } else {
        r.stdout.trim().to_string()
    };
    let lines: Vec<String> = out
        .lines()
        .map(|ln| ln.trim().to_string())
        .filter(|ln| !ln.is_empty() && !ln.contains("PID"))
        .collect();
    if !lines.is_empty() {
        return lines.join("\n");
    }
    let r = run_timeout("lsof", &["+D", mountpoint], 10_000).await;
    let out = r.stdout.trim().to_string();
    if !out.is_empty() {
        return out.lines().take(10).collect::<Vec<_>>().join("\n");
    }
    String::new()
}

async fn api_image_to_mount_unmount(State(state): State<AppState>) -> Response {
    let vm_dir = state.cfg.vm_dir.clone();
    let mount_dir = img_mount_dir(&vm_dir);
    let mut output: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let state_val = img_mount_state(&vm_dir).unwrap_or_else(|| json!({}));

    let mut mounts: Vec<Value> = state_val
        .get("mounts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if mounts.is_empty() {
        if let Some(dev) = state_val.get("device") {
            if py_truthy(dev) {
                mounts = vec![json!({
                    "partition": dev.clone(),
                    "mountpoint": mount_dir.to_string_lossy(),
                })];
            }
        }
    }
    if mounts.is_empty() {
        let live = img_mount_points(&vm_dir);
        for mp in live {
            let mut src = String::new();
            if img_mounted(&mp) {
                if let (Some(s), _) = img_mount_fs_info(&mp) {
                    src = s;
                }
            }
            mounts.push(json!({
                "partition": if src.is_empty() { Value::Null } else { Value::String(src) },
                "mountpoint": mp,
            }));
        }
    }

    run_timeout("sync", &[], 60_000).await;

    for m in mounts.iter().rev() {
        let mp = match m.get("mountpoint").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };
        if img_mounted(&mp) {
            let mut last_code = -1;
            for _ in 0..3 {
                let r = run_timeout("umount", &[&mp], 30_000).await;
                last_code = r.code;
                if r.code == 0 || !r.stderr.to_lowercase().contains("busy") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            if last_code != 0 {
                let blockers = busy_blockers(&mp).await;
                let hint = if blockers.is_empty() {
                    String::new()
                } else {
                    format!("\n使用中のプロセス: {}", blockers)
                };
                errors.push(format!("アンマウントに失敗しました: {}{}", mp, hint));
            } else {
                output.push(format!("アンマウントしました: {}", mp));
            }
        } else {
            output.push(format!("マウントされていません: {}", mp));
        }
    }

    let mut base_dev = state_val
        .get("base_device")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if base_dev.as_deref().unwrap_or("").is_empty() {
        base_dev = None;
        for m in &mounts {
            if let Some(part) = m.get("partition").and_then(|v| v.as_str()) {
                if !part.is_empty() {
                    if let Some(b) = base_of_device(part).await {
                        base_dev = Some(b);
                        break;
                    }
                }
            }
        }
    }
    if let Some(dev) = &base_dev {
        let mode = state_val.get("mode").and_then(|v| v.as_str());
        img_detach(dev, mode).await;
        output.push(format!("デバイスを切断しました: {}", dev));
    }

    if let Some(temp_raw) = state_val.get("temp_raw").and_then(|v| v.as_str()) {
        if Path::new(temp_raw).is_file() {
            match std::fs::remove_file(temp_raw) {
                Ok(()) => output.push(format!("一時ファイルを削除しました: {}", temp_raw)),
                Err(e) => errors.push(format!("一時ファイルの削除に失敗: {}", e)),
            }
        }
    }

    let state_path = img_mount_state_path(&vm_dir);
    if state_path.is_file() {
        let _ = std::fs::remove_file(&state_path);
    }

    if !errors.is_empty() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "error": errors.join("; "),
                "output": output.join("\n"),
            })),
        )
            .into_response();
    }
    if output.is_empty() {
        output.push("アンマウント完了".to_string());
    }
    json_ok(json!({ "success": true, "output": output.join("\n") }))
}
