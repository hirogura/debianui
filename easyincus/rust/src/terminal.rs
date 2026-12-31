//! WebSocket ターミナル（共有セッション＋リプレイバッファ＋セッション保持）。
//! Node版 server.js の node-pty 実装と互換の挙動を portable-pty で再現する。
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

const MAX_BUFFER: usize = 65536;
const SESSION_GRACE_MS: u64 = 86400000;

pub struct Session {
    pub instance_name: String,
    pub run_cmd: Option<String>,
    pub started_at: u64,
    inner: Mutex<Inner>,
}

struct Inner {
    clients: HashMap<u64, mpsc::UnboundedSender<String>>,
    buffer: String,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    grace_gen: u64,
    resize_gen: u64,
}

pub type Terminals = Arc<Mutex<HashMap<String, Arc<Session>>>>;

pub fn new_terminals() -> Terminals {
    Arc::new(Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn broadcast(session: &Session, msg: &str) {
    let clients: Vec<_> = {
        let inner = session.inner.lock().unwrap();
        inner.clients.values().cloned().collect()
    };
    for c in clients {
        let _ = c.send(msg.to_string());
    }
}

pub fn kill_session(terminals: &Terminals, key: &str) {
    let session = terminals.lock().unwrap().remove(key);
    if let Some(session) = session {
        let mut inner = session.inner.lock().unwrap();
        inner.grace_gen += 1;
        if let Some(mut child) = inner.child.take() {
            let _ = child.kill();
        }
    }
}

pub fn reset_sessions(terminals: &Terminals, inst_name: &str) -> usize {
    let keys: Vec<String> = terminals
        .lock()
        .unwrap()
        .keys()
        .filter(|k| k.as_str() == inst_name || k.starts_with(&format!("{}::run:", inst_name)))
        .cloned()
        .collect();
    for k in &keys {
        if let Some(session) = terminals.lock().unwrap().get(k).cloned() {
            broadcast(&session, &json!({"type": "exit"}).to_string());
        }
        kill_session(terminals, k);
    }
    keys.len()
}

pub fn list_sessions(terminals: &Terminals) -> Value {
    let sessions: Vec<Value> = terminals
        .lock()
        .unwrap()
        .values()
        .map(|s| {
            let inner = s.inner.lock().unwrap();
            let tail: String = inner
                .buffer
                .chars()
                .rev()
                .take(2000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            json!({
                "instance": s.instance_name,
                "runCmd": s.run_cmd,
                "clients": inner.clients.len(),
                "startedAt": s.started_at,
                "tail": tail,
            })
        })
        .collect();
    json!({ "sessions": sessions })
}

pub async fn handle_socket(
    socket: WebSocket,
    terminals: Terminals,
    instance_name: String,
    cols: u16,
    rows: u16,
    run_cmd: Option<String>,
) {
    let session_key = match &run_cmd {
        Some(cmd) => {
            let hash = format!("{:x}", Sha256::digest(cmd.as_bytes()));
            format!("{}::run:{}", instance_name, &hash[..12])
        }
        None => instance_name.clone(),
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let client_id = now_ms() ^ (std::process::id() as u64) << 20 ^ (tx.is_closed() as u64);
    // client_id の衝突を避けるため単調増加カウンタも混ぜる
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let client_id = client_id
        ^ COUNTER
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_mul(0x9e3779b97f4a7c15);

    let existing = terminals.lock().unwrap().get(&session_key).cloned();
    let session = match existing {
        Some(session) => {
            let buffer = {
                let mut inner = session.inner.lock().unwrap();
                inner.grace_gen += 1; // 猶予タイマーを無効化
                inner.clients.insert(client_id, tx.clone());
                inner.buffer.clone()
            };
            if !buffer.is_empty() {
                let _ = tx.send(json!({"type": "output", "data": buffer}).to_string());
            }
            let _ = tx.send(
                json!({"type": "output", "data": "\u{1b}[33m[セッションに再接続しました]\u{1b}[0m\r\n"})
                    .to_string(),
            );
            session
        }
        None => {
            let pty_system = native_pty_system();
            let pair = match pty_system.openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            }) {
                Ok(p) => p,
                Err(_) => return,
            };
            let mut cmd = CommandBuilder::new("incus");
            cmd.arg("exec");
            cmd.arg(&instance_name);
            cmd.arg("--");
            match &run_cmd {
                Some(c) => {
                    cmd.arg("bash");
                    cmd.arg("-c");
                    cmd.arg(c);
                }
                None => {
                    cmd.arg("/bin/bash");
                }
            }
            cmd.cwd(std::env::var("HOME").unwrap_or_else(|_| "/root".to_string()));
            for (k, v) in std::env::vars() {
                cmd.env(k, v);
            }
            cmd.env("TERM", "xterm-256color");
            cmd.env("LC_ALL", "en_US.UTF-8");
            let child = match pair.slave.spawn_command(cmd) {
                Ok(c) => c,
                Err(_) => return,
            };
            drop(pair.slave);
            let mut reader = match pair.master.try_clone_reader() {
                Ok(r) => r,
                Err(_) => return,
            };
            let writer = match pair.master.take_writer() {
                Ok(w) => w,
                Err(_) => return,
            };
            let session = Arc::new(Session {
                instance_name: instance_name.clone(),
                run_cmd: run_cmd.clone(),
                started_at: now_ms(),
                inner: Mutex::new(Inner {
                    clients: HashMap::from([(client_id, tx.clone())]),
                    buffer: String::new(),
                    writer: Some(writer),
                    master: Some(pair.master),
                    child: Some(child),
                    grace_gen: 0,
                    resize_gen: 0,
                }),
            });
            terminals
                .lock()
                .unwrap()
                .insert(session_key.clone(), session.clone());

            // pty 出力を読み取り、バッファ蓄積＋全クライアントへ配信する
            let reader_session = session.clone();
            let reader_terminals = terminals.clone();
            let reader_key = session_key.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let data = String::from_utf8_lossy(&buf[..n]).into_owned();
                            {
                                let mut inner = reader_session.inner.lock().unwrap();
                                inner.buffer.push_str(&data);
                                if inner.buffer.chars().count() > MAX_BUFFER {
                                    let skip = inner.buffer.chars().count() - MAX_BUFFER;
                                    inner.buffer = inner.buffer.chars().skip(skip).collect();
                                }
                            }
                            broadcast(
                                &reader_session,
                                &json!({"type": "output", "data": data}).to_string(),
                            );
                        }
                    }
                }
                broadcast(&reader_session, &json!({"type": "exit"}).to_string());
                reader_terminals.lock().unwrap().remove(&reader_key);
            });
            session
        }
    };

    let (mut sink, mut stream) = socket.split();
    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sink.send(Message::Text(msg.into())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = stream.next().await {
        if let Message::Text(text) = msg {
            if let Ok(m) = serde_json::from_str::<Value>(&text) {
                match m.get("type").and_then(|v| v.as_str()) {
                    Some("input") => {
                        if let Some(data) = m.get("data").and_then(|v| v.as_str()) {
                            let mut inner = session.inner.lock().unwrap();
                            if let Some(w) = inner.writer.as_mut() {
                                let _ = w.write_all(data.as_bytes());
                                let _ = w.flush();
                            }
                        }
                    }
                    Some("resize") => {
                        let c = m.get("cols").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                        let r = m.get("rows").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                        if c > 0 && r > 0 {
                            let gen = {
                                let mut inner = session.inner.lock().unwrap();
                                inner.resize_gen += 1;
                                inner.resize_gen
                            };
                            let resize_session = session.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                let inner = resize_session.inner.lock().unwrap();
                                if inner.resize_gen == gen {
                                    if let Some(master) = inner.master.as_ref() {
                                        let _ = master.resize(PtySize {
                                            rows: r,
                                            cols: c,
                                            pixel_width: 0,
                                            pixel_height: 0,
                                        });
                                    }
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    send_task.abort();
    // クライアント切断: 最後の一人なら猶予期間後にセッションを終了する
    let gen = {
        let mut inner = session.inner.lock().unwrap();
        inner.clients.remove(&client_id);
        if inner.clients.is_empty() {
            inner.grace_gen += 1;
            Some(inner.grace_gen)
        } else {
            None
        }
    };
    if let Some(gen) = gen {
        let grace_terminals = terminals.clone();
        let grace_session = session.clone();
        let grace_key = session_key.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(SESSION_GRACE_MS)).await;
            let should_kill = {
                let inner = grace_session.inner.lock().unwrap();
                inner.clients.is_empty() && inner.grace_gen == gen
            };
            if should_kill {
                kill_session(&grace_terminals, &grace_key);
            }
        });
    }
}
