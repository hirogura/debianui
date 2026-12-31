mod common;
mod files;
mod shares;
mod system;
mod terminal;

use axum::Router;
use common::{env_or, read_legacy_server_js, AppState, Config};
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::ServeDir;

fn detect_base_dir() -> PathBuf {
    if let Some(d) = env_or("SELFEX_BASE_DIR") {
        return PathBuf::from(d);
    }
    // バイナリ配置: <base>/selfex、開発時: <base>/rust/target/release/selfex
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(d) = dir.clone() {
                if d.join("public").is_dir() && d.join("server").is_dir() {
                    return d;
                }
                dir = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("public").is_dir() {
        return cwd;
    }
    if cwd.join("../public").is_dir() {
        return cwd.join("..");
    }
    cwd
}

#[tokio::main]
async fn main() {
    let base_dir = detect_base_dir();
    let server_dir = env_or("SELFEX_SERVER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join("server"));
    let public_dir = env_or("SELFEX_PUBLIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join("public"));
    let legacy = read_legacy_server_js(&server_dir);

    let port: u16 = env_or("PORT")
        .and_then(|v| v.parse().ok())
        .or(legacy.port)
        .unwrap_or(3362);
    let oo_port: u16 = env_or("ONLYOFFICE_PORT")
        .and_then(|v| v.parse().ok())
        .or(legacy.oo_port)
        .unwrap_or(3322);
    let web_port: u16 = env_or("WEB_SERVER_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3358);
    let root_dir = env_or("ROOT_DIR")
        .or(legacy.root_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let root_dir = common::normalize_join(&PathBuf::from("/"), &root_dir.to_string_lossy());
    let version = std::fs::read_to_string(base_dir.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let cfg = Arc::new(Config {
        port,
        oo_port,
        web_port,
        root_dir,
        onlyoffice_url: env_or("ONLYOFFICE_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string(),
        onlyoffice_secret: env_or("ONLYOFFICE_SECRET")
            .or(legacy.onlyoffice_secret)
            .unwrap_or_default(),
        public_url: env_or("PUBLIC_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string(),
        base_dir,
        server_dir,
        public_dir: public_dir.clone(),
        version,
    });
    let state = AppState { cfg: cfg.clone() };

    let app = Router::new()
        .merge(files::routes())
        .merge(system::routes())
        .merge(shares::routes())
        .merge(terminal::routes())
        .fallback_service(ServeDir::new(&public_dir))
        .layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024))
        .with_state(state);

    shares::boot(cfg.clone());
    tokio::spawn(system::boot_restore(cfg.clone()));
    tokio::spawn(system::ensure_bridge_listen(cfg.clone(), app.clone()));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind failed");
    println!("selfEx listening on http://127.0.0.1:{}", port);
    println!("Root: {}", cfg.root_dir.display());
    axum::serve(listener, app).await.expect("serve failed");
}
