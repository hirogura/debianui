mod common;
mod console;
mod gpu;
mod tools;
mod vm;
mod xmlbuild;

use axum::Router;
use common::{env_or, primary_home, AppState, Config};
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::ServeDir;

fn detect_base_dir() -> PathBuf {
    if let Some(d) = env_or("VMMANAGER_BASE_DIR") {
        return PathBuf::from(d);
    }
    // バイナリ配置: <base>/vmmanager、開発時: <base>/rust/target/release/vmmanager
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(d) = dir.clone() {
                if d.join("templates").is_dir() && d.join("static").is_dir() {
                    return d;
                }
                dir = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("templates").is_dir() {
        return cwd;
    }
    if cwd.join("../templates").is_dir() {
        return cwd.join("..");
    }
    cwd
}

#[tokio::main]
async fn main() {
    let base_dir = detect_base_dir();
    let home = primary_home();
    let workspace = env_or("CACHY_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("workspace"));
    let app_dir = env_or("VMMANAGER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join("vmmanager").join("vmmanager-main"));
    let vm_dir = env_or("VMMANAGER_VM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join("vmmanager").join("vm"));
    let port: u16 = env_or("PORT").and_then(|v| v.parse().ok()).unwrap_or(8090);

    let cfg = Arc::new(Config {
        port,
        base_dir: base_dir.clone(),
        primary_home: home,
        workspace,
        app_dir,
        vm_dir,
    });
    let state = AppState { cfg: cfg.clone() };

    let app = Router::new()
        .merge(vm::routes())
        .merge(console::routes())
        .merge(tools::routes())
        .merge(gpu::routes())
        .nest_service("/static", ServeDir::new(base_dir.join("static")))
        .layer(axum::extract::DefaultBodyLimit::max(200 * 1024 * 1024 * 1024usize))
        .layer(axum::middleware::map_response(no_cache))
        .layer(axum::middleware::from_fn(request_path_scope))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind failed");
    println!("VMmanager (Rust) listening on http://127.0.0.1:{}", port);
    axum::serve(listener, app).await.expect("serve failed");
}

async fn no_cache(mut res: axum::response::Response) -> axum::response::Response {
    let ct = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if ct.starts_with("text/html") || ct.starts_with("text/javascript") {
        res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            "no-store, no-cache, must-revalidate, max-age=0".parse().unwrap(),
        );
        res.headers_mut()
            .insert(axum::http::header::PRAGMA, "no-cache".parse().unwrap());
        res.headers_mut()
            .insert(axum::http::header::EXPIRES, "0".parse().unwrap());
    }
    res
}

async fn request_path_scope(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    common::REQUEST_PATH.scope(path, next.run(req)).await
}
