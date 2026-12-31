//! selfEx ファイル操作系 API（server.js.template 行373〜1126 の移植）。
//! browse/tree/disks/mount/unmount/thumbnail/view/download/download-batch/
//! move/copy/delete/rename/mkdir/createfile/upload/mkdirp/fetch-download/
//! info/chmod/chown/users/groups

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{now_ms, safe_resolve, send_err, sh, to_rel, AppState, Config, ShError};

const JSON_LIMIT: usize = 20 * 1024 * 1024;
const UPLOAD_FILE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const COPY_JOB_TTL_MS: i64 = 2 * 60 * 60 * 1000;
const ZIP_TEMP_THRESHOLD: u64 = 64 * 1024 * 1024;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/browse", get(browse))
        .route("/api/tree", get(tree))
        .route("/api/disks", get(disks))
        .route("/api/mount", post(mount).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route("/api/unmount", post(unmount).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route("/api/thumbnail", get(thumbnail))
        .route("/api/view", get(view))
        .route("/api/download", get(download))
        .route(
            "/api/download-batch",
            post(download_batch).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/api/move", post(move_one).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route(
            "/api/move-batch",
            post(move_batch).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route(
            "/api/copy-batch",
            post(copy_batch).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route(
            "/api/copy-batch/start",
            post(copy_batch_start).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/api/copy-batch/status", get(copy_batch_status))
        .route("/api/delete", post(delete_one).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route(
            "/api/delete-batch",
            post(delete_batch).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/api/rename", post(rename).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route("/api/mkdir", post(mkdir).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route(
            "/api/createfile",
            post(createfile).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/api/upload", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/api/mkdirp", post(mkdirp).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route(
            "/api/fetch-download",
            post(fetch_download).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route(
            "/api/fetch-download/cancel",
            post(fetch_download_cancel).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/api/fetch-download/status", get(fetch_download_status))
        .route("/api/info", get(info))
        .route("/api/chmod", post(chmod).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route("/api/chown", post(chown).layer(DefaultBodyLimit::max(JSON_LIMIT)))
        .route("/api/users", get(users))
        .route("/api/groups", get(groups))
}

/* ───────────────────────── 共通ヘルパ ───────────────────────── */

fn json_response(value: Value) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(value.to_string()))
        .unwrap()
}

fn success() -> Response {
    json_response(json!({ "success": true }))
}

fn resolve(cfg: &Config, p: &str) -> Result<PathBuf, Response> {
    safe_resolve(cfg, p).map_err(|(status, msg)| send_err(status, msg))
}

/// Node の fs エラー文言（"ENOENT: no such file or directory, stat '/x'"）に寄せる。
fn node_err(e: &io::Error, syscall: &str, path: &Path, dest: Option<&Path>) -> String {
    let code = match e.raw_os_error() {
        Some(1) => "EPERM",
        Some(2) => "ENOENT",
        Some(5) => "EIO",
        Some(13) => "EACCES",
        Some(17) => "EEXIST",
        Some(18) => "EXDEV",
        Some(20) => "ENOTDIR",
        Some(21) => "EISDIR",
        Some(22) => "EINVAL",
        Some(24) => "EMFILE",
        Some(28) => "ENOSPC",
        Some(30) => "EROFS",
        Some(36) => "ENAMETOOLONG",
        Some(39) => "ENOTEMPTY",
        Some(40) => "ELOOP",
        _ => return e.to_string(),
    };
    let raw = e.to_string();
    let msg = raw.split(" (os error").next().unwrap_or(&raw);
    let mut msg = msg.to_string();
    if let Some(first) = msg.get_mut(0..1) {
        first.make_ascii_lowercase();
    }
    match dest {
        Some(d) => format!(
            "{}: {}, {} '{}' -> '{}'",
            code,
            msg,
            syscall,
            path.display(),
            d.display()
        ),
        None => format!("{}: {}, {} '{}'", code, msg, syscall, path.display()),
    }
}

fn sh_err_msg(e: &ShError) -> String {
    let stderr = e.stderr.trim();
    if e.message.is_empty() {
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        let stdout = e.stdout.trim();
        if !stdout.is_empty() {
            return stdout.to_string();
        }
        return e.to_string();
    }
    // Node の execFile は message 末尾に stderr を含む。含まれていなければ補う。
    if !stderr.is_empty() && !e.message.contains(stderr) {
        format!("{}\n{}", e.message, stderr)
    } else {
        e.message.clone()
    }
}

async fn sh_owned(cmd: &str, args: &[String], timeout_ms: u64) -> Result<crate::common::ShOutput, ShError> {
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    sh(cmd, &refs, timeout_ms).await
}

fn body_json(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}))
}

/// `String(req.body[key] || '')` 相当。
fn body_string(body: &Value, key: &str) -> String {
    match body.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_f64().map(|v| v == 0.0).unwrap_or(false) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Bool(true)) => "true".to_string(),
        _ => String::new(),
    }
}

fn body_array(body: &Value, key: &str) -> Vec<Value> {
    match body.get(key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// safeResolve へ渡す文字列（`String(p || '')` 相当）。
fn value_to_path_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if n.as_f64().map(|x| x == 0.0).unwrap_or(false) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Value::Bool(true) => "true".to_string(),
        _ => String::new(),
    }
}

fn query_path(q: &HashMap<String, String>) -> &str {
    q.get("path").map(|s| s.as_str()).unwrap_or("")
}

fn basename_str(path: &Path) -> String {
    match path.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

/// path.extname 相当（小文字化済み）。
fn extname_lower(name: &str) -> String {
    if name.is_empty() || name.chars().all(|c| c == '.') {
        return String::new();
    }
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => name[i..].to_lowercase(),
    }
}

fn iso_time(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = t.into();
    dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn is_dir(path: &Path) -> io::Result<bool> {
    Ok(std::fs::metadata(path)?.is_dir())
}

/// 子フォルダを持つか（原本 hasChildren: stat 失敗で即 false）。
fn has_children(dir: &Path) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    for ent in entries {
        let ent = match ent {
            Ok(e) => e,
            Err(_) => return false,
        };
        match std::fs::metadata(ent.path()) {
            Ok(st) => {
                if st.is_dir() {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

fn mime_of(path: &Path) -> String {
    mime_guess::from_path(path)
        .first()
        .map(|m| m.essence_str().to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string())
}

/// encodeURIComponent 相当。
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~'
            | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

struct FileReadState {
    file: tokio::fs::File,
    buf: Vec<u8>,
}

fn file_body(file: tokio::fs::File) -> Body {
    let state = FileReadState {
        file,
        buf: vec![0u8; 64 * 1024],
    };
    let stream = futures_util::stream::unfold(state, |mut st| async move {
        match st.file.read(&mut st.buf).await {
            Ok(0) => None,
            Ok(n) => Some((Ok::<Bytes, io::Error>(Bytes::copy_from_slice(&st.buf[..n])), st)),
            Err(e) => Some((Err(e), st)),
        }
    });
    Body::from_stream(stream)
}

/// streamFile 相当（Content-Type + Content-Length 付きでファイル送信）。
async fn stream_file_response(file: &Path, disposition: Option<String>) -> Response {
    let st = match std::fs::metadata(file) {
        Ok(s) => s,
        Err(e) => return send_err(400, node_err(&e, "stat", file, None)),
    };
    let f = match tokio::fs::File::open(file).await {
        Ok(f) => f,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap()
        }
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_of(file))
        .header(header::CONTENT_LENGTH, st.len().to_string());
    if let Some(d) = disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, d);
    }
    builder.body(file_body(f)).unwrap()
}

/* ───────────────────────── browse / tree ───────────────────────── */

async fn browse(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cfg = &state.cfg;
    let dir = match resolve(cfg, query_path(&q)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match is_dir(&dir) {
        Ok(true) => {}
        Ok(false) => return send_err(400, "フォルダではありません"),
        Err(e) => return send_err(400, node_err(&e, "stat", &dir, None)),
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) => return send_err(400, node_err(&e, "scandir", &dir, None)),
    };
    let mut items = Vec::new();
    for ent in entries {
        let ent = match ent {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = ent.file_name().to_string_lossy().into_owned();
        let full = ent.path();
        let st = match std::fs::metadata(&full) {
            Ok(s) => s,
            Err(_) => continue,
        };
        // ent.isDirectory() は dirent 判定（シンボリックリンク先は辿らない）
        let ent_is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
        items.push(json!({
            "name": name,
            "path": to_rel(cfg, &full),
            "isDirectory": ent_is_dir,
            "size": if ent_is_dir { 0 } else { st.len() },
            "extension": if ent_is_dir { String::new() } else { extname_lower(&name) },
            "modified": st.modified().map(iso_time).unwrap_or_else(|_| iso_time(UNIX_EPOCH)),
            "hasChildren": if ent_is_dir { has_children(&full) } else { false },
        }));
    }
    json_response(json!({ "success": true, "items": items }))
}

async fn tree(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = &state.cfg;
    let dir = match resolve(cfg, query_path(&q)) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) => return send_err(400, node_err(&e, "scandir", &dir, None)),
    };
    let mut items = Vec::new();
    for ent in entries {
        let ent = match ent {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let full = ent.path();
        items.push(json!({
            "name": ent.file_name().to_string_lossy(),
            "path": to_rel(cfg, &full),
            "hasChildren": has_children(&full),
        }));
    }
    json_response(json!({ "success": true, "items": items }))
}

/* ───────────────────────── disks / mount / unmount ───────────────────────── */

async fn disks(State(_state): State<AppState>) -> Response {
    let result = match sh(
        "lsblk",
        &["-J", "-o", "NAME,MODEL,SIZE,TYPE,FSTYPE,MOUNTPOINT,UUID"],
        10000,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return send_err(400, sh_err_msg(&e)),
    };
    let parsed: Value = match serde_json::from_str(&result.stdout) {
        Ok(v) => v,
        Err(e) => return send_err(400, e.to_string()),
    };
    let mut drives = Vec::new();
    if let Some(devs) = parsed.get("blockdevices").and_then(|v| v.as_array()) {
        for d in devs {
            let name = d.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if d.get("type").and_then(|v| v.as_str()) != Some("disk") || name.starts_with("loop") {
                continue;
            }
            let mut partitions = Vec::new();
            if let Some(children) = d.get("children").and_then(|v| v.as_array()) {
                for c in children {
                    if c.get("type").and_then(|v| v.as_str()) != Some("part") {
                        continue;
                    }
                    let cname = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    partitions.push(json!({
                        "name": c.get("name").cloned().unwrap_or(Value::Null),
                        "device": format!("/dev/{}", cname),
                        "size": c.get("size").cloned().unwrap_or(Value::Null),
                        "fstype": c.get("fstype").cloned().unwrap_or(Value::Null),
                        "mountpoint": c.get("mountpoint").cloned().unwrap_or(Value::Null),
                        "uuid": c.get("uuid").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
            drives.push(json!({
                "name": d.get("name").cloned().unwrap_or(Value::Null),
                "device": format!("/dev/{}", name),
                "model": d.get("model").cloned().unwrap_or(Value::Null),
                "size": d.get("size").cloned().unwrap_or(Value::Null),
                "partitions": partitions,
            }));
        }
    }
    json_response(json!({ "success": true, "drives": drives }))
}

async fn mount(State(_state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let device = body_string(&body, "device").trim().to_string();
    let mountpoint = body_string(&body, "mountpoint").trim().to_string();
    if device.is_empty() || mountpoint.is_empty() {
        return send_err(400, "デバイスとマウント先を指定してください");
    }
    if !device.starts_with("/dev/") {
        return send_err(400, "デバイスパスが不正です");
    }
    if !mountpoint.starts_with('/') {
        return send_err(400, "マウント先が不正です");
    }
    if let Err(e) = std::fs::create_dir_all(&mountpoint) {
        return send_err(400, node_err(&e, "mkdir", Path::new(&mountpoint), None));
    }
    match sh_owned("mount", &[device, mountpoint], 15000).await {
        Ok(_) => success(),
        Err(e) => send_err(400, sh_err_msg(&e)),
    }
}

async fn unmount(State(_state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let device = body_string(&body, "device").trim().to_string();
    if device.is_empty() {
        return send_err(400, "デバイスを指定してください");
    }
    if !device.starts_with("/dev/") {
        return send_err(400, "デバイスパスが不正です");
    }
    match sh_owned("umount", &[device], 15000).await {
        Ok(_) => success(),
        Err(e) => send_err(400, sh_err_msg(&e)),
    }
}

/* ───────────────────────── thumbnail / view ───────────────────────── */

async fn thumbnail(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let file = match resolve(&state.cfg, query_path(&q)) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let mime = mime_of(&file);
    if !mime.starts_with("image/") {
        return send_err(415, "画像ではありません");
    }
    // 原本はそのままストリーム送信（縮小生成はしない）
    let f = match tokio::fs::File::open(&file).await {
        Ok(f) => f,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, mime)
                .body(Body::empty())
                .unwrap()
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .body(file_body(f))
        .unwrap()
}

async fn view(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let file = match resolve(&state.cfg, query_path(&q)) {
        Ok(f) => f,
        Err(r) => return r,
    };
    match is_dir(&file) {
        Ok(true) => return send_err(400, "フォルダです"),
        Ok(false) => {}
        Err(e) => return send_err(400, node_err(&e, "stat", &file, None)),
    }
    let disposition = format!(
        "inline; filename=\"{}\"",
        encode_uri_component(&basename_str(&file))
    );
    stream_file_response(&file, Some(disposition)).await
}

/* ───────────────────────── ZIP 生成（archiver 相当） ───────────────────────── */

enum ZipSource {
    Dir(PathBuf, String),
    File(PathBuf, String),
}

/// archiver の名前正規化に寄せる（"." や空セグメントを除去、".." を解決）。
fn normalize_zip_name(name: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in name.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn zip_options(meta: Option<&std::fs::Metadata>) -> zip::write::SimpleFileOptions {
    let mut opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(6));
    if let Some(m) = meta {
        let mode = m.mode() & 0o7777;
        if mode != 0 {
            opts = opts.unix_permissions(mode);
        }
        if let Ok(mtime) = m.modified() {
            let dt: chrono::DateTime<chrono::Local> = mtime.into();
            use chrono::{Datelike, Timelike};
            if let Ok(zdt) = zip::DateTime::from_date_and_time(
                dt.year().clamp(1980, 2107) as u16,
                dt.month() as u8,
                dt.day() as u8,
                dt.hour() as u8,
                dt.minute() as u8,
                dt.second() as u8,
            ) {
                opts = opts.last_modified_time(zdt);
            }
        }
    }
    opts
}

fn zip_add_dir<W: Write + Seek>(
    zw: &mut zip::ZipWriter<W>,
    abs: &Path,
    name: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > 512 {
        return Ok(());
    }
    let meta = std::fs::metadata(abs).ok();
    let dir_name = format!("{}/", name.trim_end_matches('/'));
    if !name.is_empty() {
        zw.add_directory(&dir_name, zip_options(meta.as_ref()))
            .map_err(|e| e.to_string())?;
    }
    let entries = match std::fs::read_dir(abs) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for child in paths {
        let child_name = basename_str(&child);
        let entry_name = if name.is_empty() {
            child_name
        } else {
            format!("{}/{}", name.trim_end_matches('/'), child_name)
        };
        match std::fs::metadata(&child) {
            Ok(m) if m.is_dir() => zip_add_dir(zw, &child, &entry_name, depth + 1)?,
            Ok(m) => {
                zw.start_file(&entry_name, zip_options(Some(&m)))
                    .map_err(|e| e.to_string())?;
                let mut f = std::fs::File::open(&child).map_err(|e| e.to_string())?;
                io::copy(&mut f, &mut *zw).map_err(|e| e.to_string())?;
            }
            Err(_) => {} // 壊れたシンボリックリンク等は archiver 同様スキップ
        }
    }
    Ok(())
}

fn zip_write<W: Write + Seek>(writer: W, sources: &[ZipSource]) -> Result<W, String> {
    let mut zw = zip::ZipWriter::new(writer);
    for src in sources {
        match src {
            ZipSource::Dir(abs, name) => {
                let name = normalize_zip_name(name);
                zip_add_dir(&mut zw, abs, &name, 0)?;
            }
            ZipSource::File(abs, name) => {
                let name = normalize_zip_name(name);
                if name.is_empty() {
                    continue;
                }
                let meta = std::fs::metadata(abs).ok();
                zw.start_file(&name, zip_options(meta.as_ref()))
                    .map_err(|e| e.to_string())?;
                let mut f = std::fs::File::open(abs).map_err(|e| e.to_string())?;
                io::copy(&mut f, &mut zw).map_err(|e| e.to_string())?;
            }
        }
    }
    zw.finish().map_err(|e| e.to_string())
}

fn estimate_zip_size(sources: &[ZipSource]) -> u64 {
    fn walk(path: &Path, depth: usize, total: &mut u64) {
        if depth > 512 || *total > ZIP_TEMP_THRESHOLD {
            return;
        }
        match std::fs::metadata(path) {
            Ok(m) if m.is_dir() => {
                if let Ok(entries) = std::fs::read_dir(path) {
                    for e in entries.flatten() {
                        walk(&e.path(), depth + 1, total);
                    }
                }
            }
            Ok(m) => *total = total.saturating_add(m.len()),
            Err(_) => {}
        }
    }
    let mut total = 0u64;
    for src in sources {
        let p = match src {
            ZipSource::Dir(p, _) | ZipSource::File(p, _) => p,
        };
        walk(p, 0, &mut total);
    }
    total
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        let seed = (now_ms() as u64) ^ ((std::process::id() as u64) << 32);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (seed >> ((i % 8) * 8)) as u8;
        }
    }
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

/// ZIP を生成してレスポンス化。大きい場合は一時ファイル経由（送信前に unlink）。
async fn zip_response(sources: Vec<ZipSource>, disposition: String) -> Response {
    let use_temp = estimate_zip_size(&sources) > ZIP_TEMP_THRESHOLD;
    let built = tokio::task::spawn_blocking(move || -> Result<ZipBuilt, String> {
        if use_temp {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp = std::env::temp_dir().join(format!(
                "selfex-zip-{}-{}-{}.zip",
                std::process::id(),
                n,
                random_hex(6)
            ));
            let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let writer = io::BufWriter::new(file);
            match zip_write(writer, &sources) {
                Ok(mut w) => {
                    w.flush().map_err(|e| e.to_string())?;
                    drop(w);
                    Ok(ZipBuilt::TempFile(tmp))
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    Err(e)
                }
            }
        } else {
            let cursor = io::Cursor::new(Vec::new());
            let cursor = zip_write(cursor, &sources)?;
            Ok(ZipBuilt::Memory(cursor.into_inner()))
        }
    })
    .await;
    let built = match built {
        Ok(Ok(b)) => b,
        _ => {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::empty())
                .unwrap()
        }
    };
    let (body, len) = match built {
        ZipBuilt::Memory(bytes) => {
            let len = bytes.len();
            (Body::from(bytes), Some(len))
        }
        ZipBuilt::TempFile(tmp) => {
            let len = std::fs::metadata(&tmp).map(|m| m.len() as usize).ok();
            match tokio::fs::File::open(&tmp).await {
                Ok(f) => {
                    // 開いた後に unlink すれば送信完了時に自動で消える（Linux）
                    let _ = std::fs::remove_file(&tmp);
                    (file_body(f), len)
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::empty())
                        .unwrap();
                }
            }
        }
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, disposition);
    if let Some(len) = len {
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
    }
    builder.body(body).unwrap()
}

enum ZipBuilt {
    Memory(Vec<u8>),
    TempFile(PathBuf),
}

/* ───────────────────────── download / download-batch ───────────────────────── */

async fn download(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let file = match resolve(&state.cfg, query_path(&q)) {
        Ok(f) => f,
        Err(r) => return r,
    };
    match is_dir(&file) {
        Ok(true) => {
            let base = basename_str(&file);
            let disposition = format!(
                "attachment; filename=\"{}.zip\"",
                encode_uri_component(&base)
            );
            zip_response(vec![ZipSource::Dir(file, base)], disposition).await
        }
        Ok(false) => {
            let disposition = format!(
                "attachment; filename=\"{}\"",
                encode_uri_component(&basename_str(&file))
            );
            stream_file_response(&file, Some(disposition)).await
        }
        Err(e) => send_err(400, node_err(&e, "stat", &file, None)),
    }
}

async fn download_batch(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let paths = body_array(&body, "paths");
    let mut sources = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in &paths {
        let p_str = value_to_path_str(p);
        let abs = match safe_resolve(&state.cfg, &p_str) {
            Ok(a) => a,
            Err(_) => continue,
        };
        // name = p || path.basename(abs)
        let name = if !p_str.is_empty() {
            p_str.clone()
        } else {
            basename_str(&abs)
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        match is_dir(&abs) {
            Ok(true) => sources.push(ZipSource::Dir(abs, name)),
            Ok(false) => sources.push(ZipSource::File(abs, name)),
            Err(_) => {}
        }
    }
    zip_response(
        sources,
        "attachment; filename=\"download.zip\"".to_string(),
    )
    .await
}

/* ───────────────────────── move / copy（同期版） ───────────────────────── */

async fn move_one(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let src = match resolve(&state.cfg, &body_string(&body, "sourcePath")) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let dest_dir = match resolve(&state.cfg, &body_string(&body, "destPath")) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match is_dir(&dest_dir) {
        Ok(true) => {}
        Ok(false) => return send_err(400, "移動先がフォルダではありません"),
        Err(e) => return send_err(400, node_err(&e, "stat", &dest_dir, None)),
    }
    let dest = dest_dir.join(basename_str(&src));
    if src != dest {
        if let Err(e) = std::fs::rename(&src, &dest) {
            return send_err(400, node_err(&e, "rename", &src, Some(&dest)));
        }
    }
    success()
}

async fn move_batch(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let paths = body_array(&body, "paths");
    let dest_dir = match safe_resolve(&state.cfg, &body_string(&body, "destPath")) {
        Ok(d) => d,
        Err((_, msg)) => return send_err(400, msg),
    };
    let mut errors = Vec::new();
    let mut moved = 0u64;
    for p in &paths {
        let result = (|| -> Result<bool, String> {
            let src = safe_resolve(&state.cfg, &value_to_path_str(p)).map_err(|(_, m)| m)?;
            let dest = dest_dir.join(basename_str(&src));
            if src == dest {
                return Ok(false);
            }
            std::fs::rename(&src, &dest)
                .map_err(|e| node_err(&e, "rename", &src, Some(&dest)))?;
            Ok(true)
        })();
        match result {
            Ok(true) => moved += 1,
            Ok(false) => {}
            Err(e) => errors.push(json!({ "path": p, "error": e })),
        }
    }
    json_response(json!({ "success": true, "moved": moved, "errors": errors }))
}

/// fs.cpSync(src, dest, {recursive:true, errorOnExist:true}) 相当。
/// シンボリックリンクはリンクとしてコピーする（cpSync 既定）。
fn copy_sync_recursive(src: &Path, dest: &Path, depth: usize) -> Result<(), String> {
    if depth > 512 {
        return Err(format!(
            "ELOOP: too many symbolic links encountered, cp '{}' -> '{}'",
            src.display(),
            dest.display()
        ));
    }
    let meta = std::fs::symlink_metadata(src).map_err(|e| node_err(&e, "lstat", src, None))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = std::fs::read_link(src).map_err(|e| node_err(&e, "readlink", src, None))?;
        std::os::unix::fs::symlink(&target, dest)
            .map_err(|e| node_err(&e, "symlink", &target, Some(dest)))?;
        return Ok(());
    }
    if ft.is_dir() {
        if dest.starts_with(src) {
            return Err(format!(
                "Invalid src or dest: dest is a subdir of src, cp '{}' -> '{}'",
                src.display(),
                dest.display()
            ));
        }
        std::fs::create_dir(dest).map_err(|e| node_err(&e, "mkdir", dest, None))?;
        let entries =
            std::fs::read_dir(src).map_err(|e| node_err(&e, "scandir", src, None))?;
        for ent in entries {
            let ent = ent.map_err(|e| e.to_string())?;
            copy_sync_recursive(&ent.path(), &dest.join(ent.file_name()), depth + 1)?;
        }
        let _ = std::fs::set_permissions(dest, meta.permissions());
        return Ok(());
    }
    // 通常ファイル（特殊ファイルもコピー試行）
    std::fs::copy(src, dest).map_err(|e| node_err(&e, "copyfile", src, Some(dest)))?;
    Ok(())
}

async fn copy_batch(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let paths = body_array(&body, "paths");
    let dest_dir = match safe_resolve(&state.cfg, &body_string(&body, "destPath")) {
        Ok(d) => d,
        Err((_, msg)) => return send_err(400, msg),
    };
    match is_dir(&dest_dir) {
        Ok(true) => {}
        _ => return send_err(400, "コピー先がフォルダではありません"),
    }
    let cfg = state.cfg.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut errors = Vec::new();
        let mut copied = 0u64;
        for p in &paths {
            let r = (|| -> Result<bool, String> {
                let src = safe_resolve(&cfg, &value_to_path_str(p)).map_err(|(_, m)| m)?;
                let dest = dest_dir.join(basename_str(&src));
                if src == dest {
                    return Ok(false);
                }
                if dest.exists() {
                    return Err(format!(
                        "同じ名前のファイルが既に存在します: {}",
                        basename_str(&src)
                    ));
                }
                copy_sync_recursive(&src, &dest, 0)?;
                Ok(true)
            })();
            match r {
                Ok(true) => copied += 1,
                Ok(false) => {}
                Err(e) => errors.push(json!({ "path": p, "error": e })),
            }
        }
        (copied, errors)
    })
    .await;
    match result {
        Ok((copied, errors)) => {
            json_response(json!({ "success": true, "copied": copied, "errors": errors }))
        }
        Err(e) => send_err(400, e.to_string()),
    }
}

/* ───────────────────────── 進捗付きコピージョブ ───────────────────────── */

struct CopyJob {
    running: bool,
    done: bool,
    total_files: usize,
    done_files: usize,
    total_bytes: u64,
    copied_bytes: u64,
    current_name: String,
    copied: u64,
    errors: Vec<Value>,
    #[allow(dead_code)]
    started_at: i64,
    #[allow(dead_code)]
    finished_at: i64,
    expires_at_ms: i64,
}

type CopyJobs = Mutex<HashMap<String, Arc<Mutex<CopyJob>>>>;

fn copy_jobs() -> &'static CopyJobs {
    static JOBS: OnceLock<CopyJobs> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn copy_job_touch(job: &Arc<Mutex<CopyJob>>) {
    if let Ok(mut j) = job.lock() {
        j.expires_at_ms = now_ms() + COPY_JOB_TTL_MS;
    }
}

/// ジョブ保持は2時間＋status参照毎に延長。期限切れで削除する見張りタスク。
fn spawn_copy_job_cleanup(job_id: String, job: Arc<Mutex<CopyJob>>) {
    tokio::spawn(async move {
        loop {
            let expires = match job.lock() {
                Ok(j) => j.expires_at_ms,
                Err(_) => return,
            };
            let wait = expires - now_ms();
            if wait <= 0 {
                if let Ok(mut map) = copy_jobs().lock() {
                    if let Some(existing) = map.get(&job_id) {
                        if Arc::ptr_eq(existing, &job) {
                            map.remove(&job_id);
                        }
                    }
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(wait.min(60_000) as u64)).await;
        }
    });
}

fn remove_partial(dest: &Path) {
    match std::fs::symlink_metadata(dest) {
        Ok(m) if m.is_dir() => {
            let _ = std::fs::remove_dir_all(dest);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(dest);
        }
        Err(_) => {}
    }
}

fn copy_job_total_size(abs: &Path, depth: usize) -> u64 {
    if depth > 512 {
        return 0;
    }
    let st = match std::fs::metadata(abs) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if !st.is_dir() {
        return st.len();
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(abs) {
        for ent in entries.flatten() {
            total = total.saturating_add(copy_job_total_size(&ent.path(), depth + 1));
        }
    }
    total
}

async fn copy_file_with_progress(
    src: &Path,
    dest: &Path,
    job: &Arc<Mutex<CopyJob>>,
) -> Result<(), String> {
    let mode = std::fs::metadata(src).map(|m| m.mode()).unwrap_or(0);
    let result = async {
        let mut rs = tokio::fs::File::open(src)
            .await
            .map_err(|e| node_err(&e, "open", src, None))?;
        let mut ws = tokio::fs::File::create(dest)
            .await
            .map_err(|e| node_err(&e, "open", dest, None))?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = rs
                .read(&mut buf)
                .await
                .map_err(|e| node_err(&e, "read", src, None))?;
            if n == 0 {
                break;
            }
            ws.write_all(&buf[..n])
                .await
                .map_err(|e| node_err(&e, "write", dest, None))?;
            if let Ok(mut j) = job.lock() {
                j.copied_bytes = j.copied_bytes.saturating_add(n as u64);
            }
        }
        ws.flush()
            .await
            .map_err(|e| node_err(&e, "write", dest, None))?;
        Ok::<(), String>(())
    }
    .await;
    match result {
        Ok(()) => {
            if mode != 0 {
                let _ = std::fs::set_permissions(
                    dest,
                    std::fs::Permissions::from_mode(mode & 0o7777),
                );
            }
            Ok(())
        }
        Err(e) => {
            // 部分ファイルを残すと次回リトライが同名存在で失敗するため削除
            remove_partial(dest);
            Err(e)
        }
    }
}

fn copy_recursive_with_progress<'a>(
    src: &'a Path,
    dest: &'a Path,
    job: &'a Arc<Mutex<CopyJob>>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 512 {
            return Err(format!(
                "ELOOP: too many symbolic links encountered, stat '{}'",
                src.display()
            ));
        }
        let st = std::fs::metadata(src).map_err(|e| node_err(&e, "stat", src, None))?;
        if st.is_dir() {
            if dest.starts_with(src) {
                return Err(format!(
                    "Invalid src or dest: dest is a subdir of src, cp '{}' -> '{}'",
                    src.display(),
                    dest.display()
                ));
            }
            std::fs::create_dir_all(dest).map_err(|e| node_err(&e, "mkdir", dest, None))?;
            let entries =
                std::fs::read_dir(src).map_err(|e| node_err(&e, "scandir", src, None))?;
            for ent in entries {
                let ent = ent.map_err(|e| e.to_string())?;
                copy_recursive_with_progress(
                    &ent.path(),
                    &dest.join(ent.file_name()),
                    job,
                    depth + 1,
                )
                .await?;
            }
            Ok(())
        } else {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| node_err(&e, "mkdir", parent, None))?;
            }
            copy_file_with_progress(src, dest, job).await
        }
    })
}

async fn run_copy_job(job: Arc<Mutex<CopyJob>>, pairs: Vec<(PathBuf, PathBuf, Value)>) {
    for (src, dest, rel) in &pairs {
        if let Ok(mut j) = job.lock() {
            j.current_name = basename_str(src);
        }
        match copy_recursive_with_progress(src, dest, &job, 0).await {
            Ok(()) => {
                if let Ok(mut j) = job.lock() {
                    j.copied += 1;
                }
            }
            Err(e) => {
                remove_partial(dest);
                if let Ok(mut j) = job.lock() {
                    j.errors.push(json!({ "path": rel, "error": e }));
                }
            }
        }
        if let Ok(mut j) = job.lock() {
            j.done_files += 1;
        }
    }
    if let Ok(mut j) = job.lock() {
        j.running = false;
        j.done = true;
        j.finished_at = now_ms();
    }
}

async fn copy_batch_start(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let paths = body_array(&body, "paths");
    let dest_dir = match safe_resolve(&state.cfg, &body_string(&body, "destPath")) {
        Ok(d) => d,
        Err((_, msg)) => return send_err(400, msg),
    };
    match is_dir(&dest_dir) {
        Ok(true) => {}
        _ => return send_err(400, "コピー先がフォルダではありません"),
    }
    let mut errors = Vec::new();
    let mut pairs: Vec<(PathBuf, PathBuf, Value)> = Vec::new();
    for p in &paths {
        let r = (|| -> Result<Option<(PathBuf, PathBuf)>, String> {
            let src = safe_resolve(&state.cfg, &value_to_path_str(p)).map_err(|(_, m)| m)?;
            let dest = dest_dir.join(basename_str(&src));
            if src == dest {
                return Ok(None);
            }
            if dest.exists() {
                return Err(format!(
                    "同じ名前のファイルが既に存在します: {}",
                    basename_str(&src)
                ));
            }
            Ok(Some((src, dest)))
        })();
        match r {
            Ok(Some((src, dest))) => pairs.push((src, dest, p.clone())),
            Ok(None) => {}
            Err(e) => errors.push(json!({ "path": p, "error": e })),
        }
    }
    let mut total_bytes = 0u64;
    for (src, _, _) in &pairs {
        total_bytes = total_bytes.saturating_add(copy_job_total_size(src, 0));
    }
    let job_id = random_hex(8);
    let total_files = pairs.len();
    let current_name = pairs
        .first()
        .map(|(src, _, _)| basename_str(src))
        .unwrap_or_default();
    let job = Arc::new(Mutex::new(CopyJob {
        running: true,
        done: false,
        total_files,
        done_files: 0,
        total_bytes,
        copied_bytes: 0,
        current_name,
        copied: 0,
        errors,
        started_at: now_ms(),
        finished_at: 0,
        expires_at_ms: now_ms() + COPY_JOB_TTL_MS,
    }));
    if let Ok(mut map) = copy_jobs().lock() {
        map.insert(job_id.clone(), job.clone());
    }
    spawn_copy_job_cleanup(job_id.clone(), job.clone());
    if pairs.is_empty() {
        if let Ok(mut j) = job.lock() {
            j.running = false;
            j.done = true;
            j.finished_at = now_ms();
        }
    } else {
        let job2 = job.clone();
        tokio::spawn(async move {
            run_copy_job(job2.clone(), pairs).await;
            // runCopyJob 自体の異常時も終了状態にする（原本 catch 相当）
            if let Ok(mut j) = job2.lock() {
                if j.running {
                    j.running = false;
                    j.done = true;
                    j.finished_at = now_ms();
                }
            }
        });
    }
    json_response(json!({
        "success": true,
        "jobId": job_id,
        "totalFiles": total_files,
        "totalBytes": total_bytes,
    }))
}

async fn copy_batch_status(
    State(_state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let job_id = q.get("jobId").cloned().unwrap_or_default();
    let job = {
        let map = match copy_jobs().lock() {
            Ok(m) => m,
            Err(_) => return send_err(404, "コピージョブが見つかりません"),
        };
        match map.get(&job_id) {
            Some(j) => j.clone(),
            None => return send_err(404, "コピージョブが見つかりません"),
        }
    };
    copy_job_touch(&job);
    let j = match job.lock() {
        Ok(j) => j,
        Err(_) => return send_err(404, "コピージョブが見つかりません"),
    };
    let mut percent: f64 = if j.total_bytes > 0 {
        ((j.copied_bytes as f64 / j.total_bytes as f64) * 100.0).min(100.0)
    } else if j.total_files > 0 {
        ((j.done_files as f64 / j.total_files as f64) * 100.0).min(100.0)
    } else {
        100.0
    };
    if !j.running {
        percent = 100.0;
    }
    let percent = (percent * 10.0).round() / 10.0;
    let percent_value = if percent.fract() == 0.0 {
        json!(percent as i64)
    } else {
        json!(percent)
    };
    json_response(json!({
        "success": true,
        "running": j.running,
        "done": j.done,
        "totalFiles": j.total_files,
        "doneFiles": j.done_files,
        "totalBytes": j.total_bytes,
        "copiedBytes": j.copied_bytes,
        "percent": percent_value,
        "currentName": j.current_name,
        "copied": j.copied,
        "errors": j.errors,
    }))
}

/* ───────────────────────── delete / rename / mkdir / createfile ───────────────────────── */

/// fs.rmSync(abs, {recursive:true, force:true}) 相当。
fn rm_recursive_force(abs: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(abs) {
        Ok(m) if m.is_dir() => {
            std::fs::remove_dir_all(abs).map_err(|e| node_err(&e, "rmdir", abs, None))
        }
        Ok(_) => std::fs::remove_file(abs).map_err(|e| node_err(&e, "unlink", abs, None)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(node_err(&e, "lstat", abs, None)),
    }
}

async fn delete_one(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let abs = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match rm_recursive_force(&abs) {
        Ok(()) => success(),
        Err(e) => send_err(400, e),
    }
}

async fn delete_batch(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    for p in &body_array(&body, "paths") {
        if let Ok(abs) = safe_resolve(&state.cfg, &value_to_path_str(p)) {
            let _ = rm_recursive_force(&abs);
        }
    }
    success()
}

async fn rename(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let old_abs = match resolve(&state.cfg, &body_string(&body, "oldPath")) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let new_name = body_string(&body, "newName").trim().to_string();
    if new_name.is_empty() || new_name.contains('/') || new_name.contains('\\') {
        return send_err(400, "名前が不正です");
    }
    let parent = old_abs.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let new_abs = parent.join(&new_name);
    if new_abs.exists() {
        return send_err(400, "同じ名前のファイルが存在します");
    }
    match std::fs::rename(&old_abs, &new_abs) {
        Ok(()) => success(),
        Err(e) => send_err(400, node_err(&e, "rename", &old_abs, Some(&new_abs))),
    }
}

async fn mkdir(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let dir = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let name = body_string(&body, "name").trim().to_string();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return send_err(400, "名前が不正です");
    }
    let target = dir.join(&name);
    if target.exists() {
        return send_err(400, "同じ名前のフォルダが存在します");
    }
    match std::fs::create_dir(&target) {
        Ok(()) => success(),
        Err(e) => send_err(400, node_err(&e, "mkdir", &target, None)),
    }
}

async fn createfile(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let dir = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let name = body_string(&body, "name").trim().to_string();
    let ty = body_string(&body, "type");
    let ty = if ty.is_empty() { ".txt".to_string() } else { ty };
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return send_err(400, "名前が不正です");
    }
    let ext = if ty.starts_with('.') {
        ty
    } else {
        format!(".{}", ty)
    };
    let target = dir.join(format!("{}{}", name, ext));
    if target.exists() {
        return send_err(400, "同じ名前のファイルが存在します");
    }
    match std::fs::write(&target, b"") {
        Ok(()) => success(),
        Err(e) => send_err(400, node_err(&e, "open", &target, None)),
    }
}

/* ───────────────────────── upload / mkdirp ───────────────────────── */

/// multer/busboy の latin1 文字化けを UTF-8 に戻す（往復チェックで判定）。
fn decode_upload_name(name: &str) -> String {
    // Buffer.from(s, 'latin1'): 各コードユニットの下位バイト
    let bytes: Vec<u8> = name.encode_utf16().map(|u| (u & 0xff) as u8).collect();
    // Buffer.toString('utf8'): 不正バイトは U+FFFD に置換
    let decoded = String::from_utf8_lossy(&bytes).into_owned();
    // Buffer.from(d, 'utf8').toString('latin1') === s ?
    let round_trip: String = decoded
        .as_bytes()
        .iter()
        .map(|&b| b as char)
        .collect();
    if round_trip == name {
        decoded
    } else {
        name.to_string()
    }
}

fn sanitize_upload_segment(s: &str) -> String {
    let replaced: String = s
        .chars()
        .map(|c| match c {
            '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let n = replaced.trim().to_string();
    if n.is_empty() || n == "." || n == ".." {
        String::new()
    } else {
        n
    }
}

struct UploadRel {
    dirs: Vec<String>,
    base: String,
}

fn parse_upload_rel(originalname: &str) -> UploadRel {
    let decoded = decode_upload_name(originalname);
    let mut segs: Vec<String> = Vec::new();
    for part in decoded.split('/') {
        let p = part.trim();
        if p.is_empty() || p == "." || p == ".." {
            continue;
        }
        let s = sanitize_upload_segment(p);
        if !s.is_empty() {
            segs.push(s);
        }
    }
    if segs.is_empty() {
        return UploadRel {
            dirs: Vec::new(),
            base: "upload".to_string(),
        };
    }
    let base = segs.pop().unwrap();
    UploadRel { dirs: segs, base }
}

fn resolve_upload_dir(base: &Path, dirs: &[String]) -> Result<PathBuf, String> {
    let mut target = base.to_path_buf();
    for d in dirs {
        target = target.join(d);
    }
    // サニタイズ済みのため通常は逸脱しないが、原本同様に検証する
    if !target.starts_with(base) {
        return Err("Invalid path".to_string());
    }
    std::fs::create_dir_all(&target).map_err(|e| node_err(&e, "mkdir", &target, None))?;
    Ok(target)
}

/// req.body.paths の現時点の値から相対パス一覧を取り出す（uploadPathsOf 相当）。
/// paths フィールドが1つの場合は JSON 配列文字列として解釈を試みる。
fn upload_paths_of(raw_fields: &[String]) -> Vec<String> {
    match raw_fields.len() {
        0 => Vec::new(),
        1 => {
            let raw = &raw_fields[0];
            if raw.is_empty() {
                return Vec::new();
            }
            match serde_json::from_str::<Value>(raw) {
                Ok(Value::Array(arr)) => arr.iter().map(value_to_path_str).collect(),
                _ => vec![raw.clone()],
            }
        }
        _ => raw_fields.to_vec(),
    }
}

async fn upload(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
    mut multipart: Multipart,
) -> Response {
    let base_query = query_path(&q).to_string();
    let mut paths_fields: Vec<String> = Vec::new();
    let mut upload_idx: usize = 0;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return send_err(400, e.to_string()),
        };
        let field_name = field.name().unwrap_or("").to_string();
        let file_name = field.file_name().map(|s| s.to_string());
        match file_name {
            None => {
                // テキストフィールド
                let text = match field.text().await {
                    Ok(t) => t,
                    Err(e) => return send_err(400, e.to_string()),
                };
                if field_name == "paths" {
                    paths_fields.push(text);
                }
            }
            Some(original_name) => {
                if field_name != "files" {
                    return send_err(400, "Unexpected field");
                }
                // destination 相当: ファイル毎にアップロード先を検証
                let base = match safe_resolve(&state.cfg, &base_query) {
                    Ok(b) => b,
                    Err((_, msg)) => return send_err(400, msg),
                };
                match is_dir(&base) {
                    Ok(true) => {}
                    Ok(false) => {
                        return send_err(400, "アップロード先がフォルダではありません")
                    }
                    Err(e) => return send_err(400, node_err(&e, "stat", &base, None)),
                }
                let paths = upload_paths_of(&paths_fields);
                let idx = upload_idx;
                upload_idx += 1;
                // paths が無ければ originalname（busboy がディレクトリ部分を落とすため basename）
                let src = if idx < paths.len() {
                    paths[idx].clone()
                } else {
                    original_name
                        .rsplit('/')
                        .next()
                        .unwrap_or(&original_name)
                        .to_string()
                };
                let rel = parse_upload_rel(&src);
                let dest_dir = match resolve_upload_dir(&base, &rel.dirs) {
                    Ok(d) => d,
                    Err(e) => return send_err(400, e),
                };
                let dest = dest_dir.join(&rel.base);
                let mut field = field;
                let mut out = match tokio::fs::File::create(&dest).await {
                    Ok(f) => f,
                    Err(e) => return send_err(400, node_err(&e, "open", &dest, None)),
                };
                let mut written: u64 = 0;
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            written = written.saturating_add(chunk.len() as u64);
                            if written > UPLOAD_FILE_LIMIT {
                                drop(out);
                                let _ = std::fs::remove_file(&dest);
                                return send_err(400, "File too large");
                            }
                            if let Err(e) = out.write_all(&chunk).await {
                                drop(out);
                                let _ = std::fs::remove_file(&dest);
                                return send_err(400, node_err(&e, "write", &dest, None));
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            drop(out);
                            let _ = std::fs::remove_file(&dest);
                            return send_err(400, e.to_string());
                        }
                    }
                }
                if let Err(e) = out.flush().await {
                    return send_err(400, node_err(&e, "write", &dest, None));
                }
            }
        }
    }
    success()
}

async fn mkdirp(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let base = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(b) => b,
        Err(r) => return r,
    };
    match is_dir(&base) {
        Ok(true) => {}
        Ok(false) => return send_err(400, "フォルダではありません"),
        Err(e) => return send_err(400, node_err(&e, "stat", &base, None)),
    }
    let mut created = 0u64;
    for d in &body_array(&body, "dirs") {
        let raw = value_to_path_str(d);
        let raw_parts: Vec<&str> = raw.split('/').collect();
        if raw_parts.iter().any(|p| p.trim() == "..") {
            continue;
        }
        let parts: Vec<String> = raw_parts
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty() && *p != ".")
            .map(sanitize_upload_segment)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            continue;
        }
        if let Err(e) = resolve_upload_dir(&base, &parts) {
            return send_err(400, e);
        }
        created += 1;
    }
    json_response(json!({ "success": true, "created": created }))
}

/* ───────────────────────── fetch-download（Webからダウンロード） ───────────────────────── */

struct FetchDlState {
    running: bool,
    success: Option<bool>,
    filename: String,
    path: String,
    total: i64,
    cancelled: bool,
    log: String,
    pid: Option<u32>,
}

impl Default for FetchDlState {
    fn default() -> Self {
        FetchDlState {
            running: false,
            success: None,
            filename: String::new(),
            path: String::new(),
            total: -1,
            cancelled: false,
            log: String::new(),
            pid: None,
        }
    }
}

fn fetch_dl_state() -> &'static Mutex<FetchDlState> {
    static STATE: OnceLock<Mutex<FetchDlState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(FetchDlState::default()))
}

fn fetch_dl_filename_from_url(url: &str) -> String {
    // new URL(url).pathname の basename
    let after_scheme = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => return String::new(),
    };
    let path_start = match after_scheme.find('/') {
        Some(i) => i,
        None => return String::new(),
    };
    let mut pathname = &after_scheme[path_start..];
    if let Some(i) = pathname.find(['?', '#']) {
        pathname = &pathname[..i];
    }
    let base = pathname.rsplit('/').next().unwrap_or("");
    // decodeURIComponent（不正な場合は生のまま）
    let name = match percent_encoding::percent_decode_str(base).decode_utf8() {
        Ok(d) => d.into_owned(),
        Err(_) => base.to_string(),
    };
    let name = name.trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        return String::new();
    }
    let replaced: String = name
        .chars()
        .map(|c| match c {
            '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let name = replaced.trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        return String::new();
    }
    name
}

async fn fetch_download(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let url = body_string(&body, "url").trim().to_string();
    if url.is_empty() {
        return send_err(400, "URLを入力してください");
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return send_err(400, "http:// または https:// で始まるURLを指定してください");
    }
    let dest_dir = match safe_resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(d) => d,
        Err(_) => return send_err(400, "保存先が不正です"),
    };
    match is_dir(&dest_dir) {
        Ok(true) => {}
        Ok(false) => return send_err(400, "保存先がフォルダではありません"),
        Err(_) => return send_err(400, "保存先フォルダが見つかりません"),
    }
    let filename = fetch_dl_filename_from_url(&url);
    if filename.is_empty() {
        return send_err(400, "URLからファイル名を取得できませんでした");
    }
    let dest = dest_dir.join(&filename);
    if !dest.starts_with(&dest_dir) {
        return send_err(400, "ファイル名が不正です");
    }
    if dest.exists() {
        return send_err(400, format!("同名のファイルが既に存在します: {}", filename));
    }
    {
        let st = fetch_dl_state().lock().unwrap();
        if st.running {
            return send_err(409, "ダウンロードが既に実行中です");
        }
    }
    // 合計サイズ取得（HEAD、失敗時は -1）
    let mut total: i64 = -1;
    if let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(15000))
        .user_agent("selfEx")
        .build()
    {
        if let Ok(resp) = client.head(&url).send().await {
            if let Some(length) = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
            {
                if !length.is_empty() && length.chars().all(|c| c.is_ascii_digit()) {
                    total = length.parse::<i64>().unwrap_or(-1);
                }
            }
        }
    }
    let spawn_result = std::process::Command::new("wget")
        .arg("-O")
        .arg(&dest)
        .arg(&url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut proc = match spawn_result {
        Ok(p) => p,
        Err(e) => {
            // 原本は spawn の error イベントで状態を失敗にし、レスポンスは成功を返す
            {
                let mut st = fetch_dl_state().lock().unwrap();
                st.running = false;
                st.success = Some(false);
                st.filename = filename.clone();
                st.path = dest.to_string_lossy().into_owned();
                st.total = total;
                st.cancelled = false;
                st.log = e.to_string().chars().take(2000).collect();
                st.pid = None;
            }
            let _ = std::fs::remove_file(&dest);
            return json_response(json!({ "success": true, "filename": filename }));
        }
    };
    let pid = proc.id();
    {
        let mut st = fetch_dl_state().lock().unwrap();
        st.running = true;
        st.success = None;
        st.filename = filename.clone();
        st.path = dest.to_string_lossy().into_owned();
        st.total = total;
        st.cancelled = false;
        st.log = String::new();
        st.pid = Some(pid);
    }
    let err_tail = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = proc.stderr.take() {
        let tail = err_tail.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut t) = tail.lock() {
                            t.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if t.chars().count() > 5000 {
                                *t = t.chars().skip(t.chars().count() - 5000).collect();
                            }
                        }
                    }
                }
            }
        });
    }
    let dest2 = dest.clone();
    std::thread::spawn(move || {
        let code = proc.wait().ok().and_then(|s| s.code());
        let cancelled = {
            let mut st = fetch_dl_state().lock().unwrap();
            // 自分が現行ジョブの場合のみ状態を更新する
            if st.pid != Some(pid) {
                return;
            }
            let cancelled = st.cancelled;
            st.running = false;
            st.success = Some(code == Some(0) && !cancelled);
            let tail = err_tail.lock().map(|t| t.clone()).unwrap_or_default();
            let tail = tail.trim();
            st.log = tail
                .chars()
                .skip(tail.chars().count().saturating_sub(5000))
                .collect();
            st.pid = None;
            cancelled
        };
        if code != Some(0) || cancelled {
            let _ = std::fs::remove_file(&dest2);
        }
    });
    json_response(json!({ "success": true, "filename": filename }))
}

async fn fetch_download_cancel(State(_state): State<AppState>, _body: Bytes) -> Response {
    let pid = {
        let mut st = fetch_dl_state().lock().unwrap();
        if !st.running || st.pid.is_none() {
            return send_err(400, "ダウンロードは実行中ではありません");
        }
        st.cancelled = true;
        st.pid.unwrap()
    };
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5000)).await;
        let still = {
            let st = fetch_dl_state().lock().unwrap();
            st.running && st.pid == Some(pid)
        };
        if still {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    });
    success()
}

async fn fetch_download_status(State(_state): State<AppState>) -> Response {
    let (running, success_v, filename, path, total, cancelled, log) = {
        let st = fetch_dl_state().lock().unwrap();
        (
            st.running,
            st.success,
            st.filename.clone(),
            st.path.clone(),
            st.total,
            st.cancelled,
            st.log.clone(),
        )
    };
    let mut received: u64 = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    };
    if !running && filename.is_empty() {
        received = 0;
    }
    json_response(json!({
        "running": running,
        "success": success_v,
        "filename": filename,
        "path": path,
        "total": total,
        "cancelled": cancelled,
        "log": log,
        "received": received,
        "size_bytes": received,
        "size_mb": received / (1024 * 1024),
    }))
}

/* ───────────────────────── info / chmod / chown / users / groups ───────────────────────── */

async fn info(State(state): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let abs = match resolve(&state.cfg, query_path(&q)) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let st = match std::fs::metadata(&abs) {
        Ok(s) => s,
        Err(e) => return send_err(400, node_err(&e, "stat", &abs, None)),
    };
    let mut owner = "unknown".to_string();
    let mut group = "unknown".to_string();
    if let Ok(result) = sh_owned(
        "stat",
        &[
            "-c".to_string(),
            "%U:%G".to_string(),
            abs.to_string_lossy().into_owned(),
        ],
        5000,
    )
    .await
    {
        let out = result.stdout.trim().to_string();
        let mut parts = out.split(':');
        if let Some(o) = parts.next() {
            if !o.is_empty() {
                owner = o.to_string();
            }
        }
        if let Some(g) = parts.next() {
            if !g.is_empty() {
                group = g.to_string();
            }
        }
    }
    json_response(json!({
        "success": true,
        "info": {
            "name": basename_str(&abs),
            "path": to_rel(&state.cfg, &abs),
            "isDirectory": st.is_dir(),
            "size": st.len(),
            "modified": st.modified().map(iso_time).unwrap_or_else(|_| iso_time(UNIX_EPOCH)),
            "created": st.created().map(iso_time).unwrap_or_else(|_| iso_time(UNIX_EPOCH)),
            "permissions": format!("{:o}", st.mode() & 0o777),
            "owner": owner,
            "group": group,
        }
    }))
}

async fn chmod(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let abs = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let perms = body_string(&body, "permissions").trim().to_string();
    let valid = (perms.len() == 3 || perms.len() == 4)
        && perms.chars().all(|c| ('0'..='7').contains(&c));
    if !valid {
        return send_err(400, "権限の形式が不正です");
    }
    match sh_owned(
        "chmod",
        &[perms, abs.to_string_lossy().into_owned()],
        10000,
    )
    .await
    {
        Ok(_) => success(),
        Err(e) => send_err(400, sh_err_msg(&e)),
    }
}

async fn chown(State(state): State<AppState>, body: Bytes) -> Response {
    let body = body_json(&body);
    let abs = match resolve(&state.cfg, &body_string(&body, "path")) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let owner = body_string(&body, "owner").trim().to_string();
    let group = body_string(&body, "group").trim().to_string();
    if owner.is_empty() && group.is_empty() {
        return send_err(400, "所有者またはグループを指定してください");
    }
    let spec = if !owner.is_empty() && !group.is_empty() {
        format!("{}:{}", owner, group)
    } else if !owner.is_empty() {
        owner
    } else {
        format!(":{}", group)
    };
    match sh_owned(
        "chown",
        &[spec, abs.to_string_lossy().into_owned()],
        10000,
    )
    .await
    {
        Ok(_) => success(),
        Err(e) => send_err(400, sh_err_msg(&e)),
    }
}

/// parseInt 相当（先頭の整数部分のみ）。
fn parse_int_prefix(s: Option<&str>) -> Option<i64> {
    let s = s?.trim_start();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if i == 0 && (c == '-' || c == '+') {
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
    s[..end].parse::<i64>().ok()
}

async fn users(State(_state): State<AppState>) -> Response {
    let mut users = Vec::new();
    if let Ok(result) = sh("getent", &["passwd"], 5000).await {
        for line in result.stdout.split('\n').filter(|l| !l.is_empty()) {
            let parts: Vec<&str> = line.split(':').collect();
            let uid = parse_int_prefix(parts.get(2).copied());
            let gid = parse_int_prefix(parts.get(3).copied());
            if let Some(uid) = uid {
                if (0..65534).contains(&uid) {
                    users.push(json!({
                        "name": parts.first().copied().unwrap_or(""),
                        "uid": uid,
                        "gid": gid,
                    }));
                }
            }
        }
    }
    json_response(json!({ "success": true, "users": users }))
}

async fn groups(State(_state): State<AppState>) -> Response {
    let mut groups = Vec::new();
    if let Ok(result) = sh("getent", &["group"], 5000).await {
        for line in result.stdout.split('\n').filter(|l| !l.is_empty()) {
            let parts: Vec<&str> = line.split(':').collect();
            if let Some(gid) = parse_int_prefix(parts.get(2).copied()) {
                if (0..65534).contains(&gid) {
                    groups.push(json!({
                        "name": parts.first().copied().unwrap_or(""),
                        "gid": gid,
                    }));
                }
            }
        }
    }
    json_response(json!({ "success": true, "groups": groups }))
}
