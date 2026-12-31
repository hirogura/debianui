use crate::common::{now_ms, AppState};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::broadcast;

const TERM_BUF_MAX: usize = 512 * 1024;
const TERM_WELCOME: &str = "\r\n\x1b[90m— selfEx terminal —\x1b[0m\r\n";

struct Session {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    buf: Arc<Mutex<String>>,
    tx: broadcast::Sender<String>,
    cwd: PathBuf,
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    static S: OnceLock<Mutex<HashMap<String, Arc<Session>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Deserialize)]
struct TermQuery {
    id: Option<String>,
    cwd: Option<String>,
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/ws/terminal", get(ws_handler))
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(st): State<AppState>,
    Query(q): Query<TermQuery>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle(socket, st, q))
}

fn spawn_session(id: &str, dir: PathBuf) -> Result<Arc<Session>, String> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new("bash");
    cmd.arg("-l");
    cmd.cwd(&dir);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let (tx, _) = broadcast::channel::<String>(256);
    let buf = Arc::new(Mutex::new(String::new()));
    let sess = Arc::new(Session {
        writer: Arc::new(Mutex::new(writer)),
        master: Arc::new(Mutex::new(pair.master)),
        child: Arc::new(Mutex::new(child)),
        buf: buf.clone(),
        tx: tx.clone(),
        cwd: dir,
    });
    let id_owned = id.to_string();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = String::from_utf8_lossy(&chunk[..n]).to_string();
                    {
                        let mut b = buf.lock().unwrap();
                        b.push_str(&data);
                        if b.len() > TERM_BUF_MAX {
                            let cut = b.len() - TERM_BUF_MAX;
                            let mut idx = cut;
                            while idx < b.len() && !b.is_char_boundary(idx) {
                                idx += 1;
                            }
                            *b = b[idx..].to_string();
                        }
                    }
                    let _ = tx.send(
                        serde_json::json!({"type": "data", "data": data}).to_string(),
                    );
                }
            }
        }
        // 終了通知
        let code = {
            let mut map = sessions().lock().unwrap();
            if let Some(s) = map.get(&id_owned) {
                let c = s
                    .child
                    .lock()
                    .unwrap()
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|st| st.exit_code() as i64);
                map.remove(&id_owned);
                c
            } else {
                None
            }
        };
        let _ = tx.send(serde_json::json!({"type": "exit", "code": code}).to_string());
    });
    Ok(sess)
}

async fn handle(socket: WebSocket, st: AppState, q: TermQuery) {
    let id = q.id.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        format!(
            "t-{:x}-{:x}",
            now_ms(),
            (now_ms() as u64).wrapping_mul(2654435761) & 0xffffff
        )
    });
    let mut start_dir = st.cfg.root_dir.clone();
    if let Some(c) = q.cwd.as_deref().filter(|s| !s.is_empty()) {
        let resolved = crate::common::normalize_join(&st.cfg.root_dir, c);
        if resolved.is_dir() {
            start_dir = resolved;
        }
    }
    let existing = { sessions().lock().unwrap().get(&id).cloned() };
    let (sess, fresh) = if let Some(s) = existing {
        (s, false)
    } else {
        match spawn_session(&id, start_dir) {
            Ok(s) => {
                sessions().lock().unwrap().insert(id.clone(), s.clone());
                (s, true)
            }
            Err(e) => {
                let (mut sender, _) = socket.split();
                let msg = serde_json::json!({"type":"data","data":format!("\r\n\x1b[31m[selfEx] {}\x1b[0m\r\n", e)}).to_string();
                let _ = sender.send(Message::Text(msg.into())).await;
                let _ = sender.close().await;
                return;
            }
        }
    };
    let (mut sender, mut receiver) = socket.split();
    let initial = if fresh {
        TERM_WELCOME.to_string()
    } else {
        sess.buf.lock().unwrap().clone()
    };
    let _ = sender
        .send(Message::Text(
            serde_json::json!({"type":"data","data":initial}).to_string().into(),
        ))
        .await;
    let mut rx = sess.tx.subscribe();
    let send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(m) => {
                    if sender.send(Message::Text(m.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
    while let Some(Ok(msg)) = receiver.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("input") => {
                if let Some(d) = v.get("data").and_then(|d| d.as_str()) {
                    let mut w = sess.writer.lock().unwrap();
                    let _ = w.write_all(d.as_bytes());
                    let _ = w.flush();
                }
            }
            Some("resize") => {
                let cols = v.get("cols").and_then(|c| c.as_u64()).unwrap_or(80) as u16;
                let rows = v.get("rows").and_then(|c| c.as_u64()).unwrap_or(24) as u16;
                let m = sess.master.lock().unwrap();
                let _ = m.resize(PtySize {
                    rows: rows.max(1),
                    cols: cols.max(1),
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            Some("cd") => {
                let dir = v.get("path").and_then(|d| d.as_str()).unwrap_or("");
                if !dir.is_empty() {
                    let mut w = sess.writer.lock().unwrap();
                    let _ = w.write_all(
                        format!("cd {} && clear\n", serde_json::to_string(dir).unwrap())
                            .as_bytes(),
                    );
                    let _ = w.flush();
                }
            }
            Some("kill") => {
                {
                    let mut child = sess.child.lock().unwrap();
                    if let Some(pid) = child.process_id() {
                        unsafe {
                            libc::killpg(pid as i32, libc::SIGHUP);
                        }
                    }
                    let _ = child.kill();
                }
                sessions().lock().unwrap().remove(&id);
                break;
            }
            _ => {}
        }
    }
    send_task.abort();
    let _ = sess.cwd.clone();
}
