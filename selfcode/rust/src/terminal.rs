// WebSocket ターミナル（/terminal）。node-pty の代わりに portable-pty を使う。
// id ごとにプロセスを保持し、再接続時に保持出力を再送する挙動は server.js と同じ。

use crate::container::*;
use crate::installs::hermes_install_script_body;
use crate::*;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const TERM_BUF_MAX: usize = 512 * 1024;
const TERM_WELCOME: &str =
    "\r\n\x1b[90m— selfcode terminal (opencode も使えます、Shift+dragで選択 → 右クリックでコピー/貼り付け) —\x1b[0m\r\n";

pub struct TermInner {
    buf: Vec<u8>,
    cmd: String,
    user: Option<String>,
    generation: u64,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    cols: u16,
    rows: u16,
}

pub struct TermRecord {
    id: String,
    inner: Mutex<TermInner>,
    tx: tokio::sync::broadcast::Sender<String>,
}

impl TermRecord {
    fn broadcast(&self, v: Value) {
        let _ = self.tx.send(v.to_string());
    }
    fn broadcast_data(&self, data: &str) {
        self.broadcast(json!({"type": "data", "data": data}));
    }
}

pub fn kill_all(st: &Shared) {
    let records: Vec<Arc<TermRecord>> = {
        let mut map = st.terminals.lock().unwrap();
        map.drain().map(|(_, v)| v).collect()
    };
    for rec in records {
        kill_record(&rec);
    }
}

fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        unsafe {
            if libc::getpgid(pid as i32) == pid as i32 {
                libc::kill(-(pid as i32), libc::SIGHUP);
            }
        }
    }
}

fn kill_record(rec: &TermRecord) {
    let mut inner = rec.inner.lock().unwrap();
    kill_group(inner.pid);
    if let Some(k) = inner.killer.as_mut() {
        let _ = k.kill();
    }
}

fn make_shell_env(st: &Shared) -> HashMap<String, String> {
    // systemd 上の selfcode は DISPLAY / WAYLAND_DISPLAY を持たないため、デスクトップセッションから引き継ぐ
    // （opencode v2 は Wayland/X11 接続が無いと起動できない）。コンテナ内ターミナルには渡さない。
    // process.env 側に値がある場合はそちらを優先する。
    let mut env = if st.container().is_some() {
        HashMap::new()
    } else {
        crate::installs::desktop_session_env()
    };
    env.extend(process_env());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env.entry("HOME".into())
        .or_insert_with(|| home_dir().to_string_lossy().to_string());
    let term_home = user_home_of(&st.cfg.term_user);
    let resolved = find_bin(st, &st.cfg.oc_bin_raw, None, Some(&term_home))
        .unwrap_or_else(|| st.cfg.oc_bin_raw.clone());
    let oc_bin_dir = if std::env::var("OPENCODE_BIN").map(|v| v.starts_with('/')).unwrap_or(false) {
        PathBuf::from(std::env::var("OPENCODE_BIN").unwrap())
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        PathBuf::from(&resolved)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    let exe_dir = st.cfg.exe_dir.to_string_lossy().to_string();
    let mut path = env.get("PATH").cloned().unwrap_or_default();
    for dir in [oc_bin_dir, exe_dir] {
        if !dir.is_empty() && dir != "." && !path.split(':').any(|p| p == dir) {
            path = format!("{}:{}", dir, path);
        }
    }
    env.insert("PATH".into(), path);
    env
}

fn host_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| {
        if Path::new("/bin/bash").exists() {
            "/bin/bash".to_string()
        } else {
            "/bin/sh".to_string()
        }
    })
}

use std::path::Path;

// ターミナルプロセスを起動する（ホスト: シェル直接 or setpriv、コンテナ: incus/docker exec）
fn spawn_term_proc(
    st: &Shared,
    rec: &Arc<TermRecord>,
    dir: &str,
    proc_cmd: &str,
    proc_args: &[String],
    proc_user: Option<&str>,
) -> Result<(), String> {
    let (cols, rows, generation) = {
        let mut inner = rec.inner.lock().unwrap();
        // 古いプロセスを終了し、世代を進めて終了通知を抑止する
        kill_group(inner.pid);
        if let Some(k) = inner.killer.as_mut() {
            let _ = k.kill();
        }
        inner.generation += 1;
        inner.buf.clear();
        (inner.cols, inner.rows, inner.generation)
    };

    let env = make_shell_env(st);
    let (bin, args, cwd, proc_env): (String, Vec<String>, PathBuf, HashMap<String, String>) =
        if let Some(ctx) = st.container() {
            let arg_str = if proc_args.is_empty() {
                String::new()
            } else {
                format!(" {}", proc_args.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" "))
            };
            let inner_cmd = format!(
                "{}export PATH=\"$HOME/.opencode/bin:$HOME/.local/bin:$HOME/.kilo/bin:$PATH\"; exec {}{}",
                if dir.is_empty() {
                    String::new()
                } else {
                    format!("cd {} 2>/dev/null || true; ", shq(dir))
                },
                proc_cmd,
                arg_str
            );
            let mut a = container_exec_args(st, &ctx.runtime, &ctx.name, true);
            a.extend(["sh".into(), "-c".into(), inner_cmd]);
            (container_bin(st, &ctx.runtime), a, st.cfg.root.clone(), env)
        } else {
            let cur_user = current_username();
            let target_user = proc_user.filter(|u| *u != cur_user);
            let uid = user_uid_of(target_user.unwrap_or(&cur_user));
            let run_user_dir = format!("/run/user/{}", uid);
            let mut keyring: HashMap<String, String> = HashMap::new();
            if Path::new(&run_user_dir).exists() {
                keyring.insert("XDG_RUNTIME_DIR".into(), run_user_dir.clone());
                if Path::new(&format!("{}/bus", run_user_dir)).exists() {
                    keyring.insert(
                        "DBUS_SESSION_BUS_ADDRESS".into(),
                        format!("unix:path={}/bus", run_user_dir),
                    );
                }
                if Path::new(&format!("{}/keyring", run_user_dir)).exists() {
                    keyring.insert(
                        "GNOME_KEYRING_CONTROL".into(),
                        format!("{}/keyring", run_user_dir),
                    );
                }
            }
            if let Some(user) = target_user {
                if !st.cfg.is_root {
                    return Err(format!("ユーザー {} への切り替えは root 権限が必要です", user));
                }
                let home = user_home_of(user);
                let mut e = env.clone();
                e.extend(keyring);
                e.insert("HOME".into(), home.clone());
                e.insert("USER".into(), user.to_string());
                e.insert("LOGNAME".into(), user.to_string());
                e.insert("SHELL".into(), proc_cmd.to_string());
                let path = e.get("PATH").cloned().unwrap_or_default();
                e.insert(
                    "PATH".into(),
                    format!("{}/.opencode/bin:{}/.local/bin:{}/.kilo/bin:{}", home, home, home, path),
                );
                let mut a = vec![
                    format!("--reuid={}", user),
                    format!("--regid={}", user),
                    "--init-groups".into(),
                    "--".into(),
                    proc_cmd.to_string(),
                ];
                a.extend(proc_args.iter().cloned());
                ("setpriv".to_string(), a, PathBuf::from(dir), e)
            } else {
                let home = user_home_of(&cur_user);
                let mut e = env.clone();
                e.extend(keyring);
                let path = e.get("PATH").cloned().unwrap_or_default();
                e.insert(
                    "PATH".into(),
                    format!("{}/.opencode/bin:{}/.local/bin:{}/.kilo/bin:{}", home, home, home, path),
                );
                (proc_cmd.to_string(), proc_args.to_vec(), PathBuf::from(dir), e)
            }
        };

    let pty_system = portable_pty::native_pty_system();
    let pair = pty_system
        .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
        .map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new(&bin);
    cmd.args(&args);
    cmd.cwd(&cwd);
    for (k, v) in &proc_env {
        cmd.env(k, v);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| e.to_string())?;
    drop(pair.slave);
    let pid = child.process_id();
    let killer = child.clone_killer();
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

    {
        let mut inner = rec.inner.lock().unwrap();
        inner.writer = Some(writer);
        inner.master = Some(pair.master);
        inner.killer = Some(killer);
        inner.pid = pid;
    }

    // 出力リーダースレッド
    {
        let rec2 = rec.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        {
                            let mut inner = rec2.inner.lock().unwrap();
                            if inner.generation != generation {
                                break;
                            }
                            inner.buf.extend_from_slice(chunk);
                            if inner.buf.len() > TERM_BUF_MAX {
                                let excess = inner.buf.len() - TERM_BUF_MAX;
                                inner.buf.drain(..excess);
                            }
                        }
                        rec2.broadcast_data(&String::from_utf8_lossy(chunk));
                    }
                    Err(_) => break,
                }
            }
        });
    }
    // 終了監視スレッド
    {
        let rec2 = rec.clone();
        let st2 = st.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            let code = status.map(|s| s.exit_code() as i64).unwrap_or(-1);
            let is_current = {
                let inner = rec2.inner.lock().unwrap();
                inner.generation == generation
            };
            if !is_current {
                return; // 入れ替え時の古いプロセス
            }
            {
                let mut map = st2.terminals.lock().unwrap();
                if map.get(&rec2.id).map(|r| Arc::ptr_eq(r, &rec2)).unwrap_or(false) {
                    map.remove(&rec2.id);
                }
            }
            kill_group(pid);
            rec2.broadcast(json!({"type": "exit", "code": code}));
        });
    }
    Ok(())
}

fn install_cmd(st: &Shared, cmd: &str) -> Option<String> {
    let npm_install = |pkg: &str| -> String {
        format!(
            "if ! command -v npm >/dev/null 2>&1; then echo '[selfcode] npm が見つかりません。nodejs / npm をインストールします…'; if command -v pacman >/dev/null 2>&1; then pacman -Sy --noconfirm nodejs npm; elif command -v apt-get >/dev/null 2>&1; then apt-get update -qq && apt-get install -y -qq nodejs npm; elif command -v apk >/dev/null 2>&1; then apk add --no-cache nodejs npm; elif command -v dnf >/dev/null 2>&1; then dnf install -y nodejs npm; elif command -v yum >/dev/null 2>&1; then yum install -y nodejs npm; else echo '[selfcode] 対応するパッケージマネージャがありません。nodejs / npm を手動でインストールしてください'; exit 1; fi; fi; {}if [ \"$(id -u)\" = \"0\" ]; then npm install -g {}; else sudo npm install -g {}; fi",
            if pkg == "freebuff" {
                "if ! command -v node >/dev/null 2>&1 || ! node -e \"if(Number(process.versions.node.split('.')[0])<18)process.exit(1)\"; then echo '[selfcode] Node.js 18 以上が必要です。古い Node が入っている場合は更新してください'; exit 1; fi; "
            } else {
                ""
            },
            pkg,
            pkg
        )
    };
    match cmd {
        "opencode" => Some("export PATH=\"$HOME/.opencode/bin:$PATH\"; curl -fsSL https://opencode.ai/v2/install | bash; touch \"$HOME/.bashrc\"; grep -qF '.opencode/bin' \"$HOME/.bashrc\" || echo 'export PATH=\"$HOME/.opencode/bin:$PATH\"' >> \"$HOME/.bashrc\"; [ -n \"${BASH_VERSION:-}\" ] && . \"$HOME/.bashrc\" >/dev/null 2>&1 || true; if [ \"$(id -u)\" = \"0\" ] && [ -f /root/.opencode/bin/opencode ]; then cp -f /root/.opencode/bin/opencode /usr/local/bin/opencode 2>/dev/null && chmod 755 /usr/local/bin/opencode 2>/dev/null || true; fi; opencode --version".into()),
        "freebuff" => Some(npm_install("freebuff")),
        "cline" => Some(npm_install("cline")),
        "agy" => Some("export PATH=\"$HOME/.local/bin:$PATH\"; curl -fsSL https://antigravity.google/cli/install.sh | bash; if [ \"$(id -u)\" = \"0\" ] && [ -f /root/.local/bin/agy ]; then cp -f /root/.local/bin/agy /usr/local/bin/agy 2>/dev/null && chmod 755 /usr/local/bin/agy 2>/dev/null || true; fi".into()),
        "copilot" => Some("export PATH=\"$HOME/.local/bin:$PATH\"; curl -fsSL https://gh.io/copilot-install | bash; echo '[selfcode] Copilot CLI を起動したら /login で GitHub に認証してください'".into()),
        "kilo" => Some("export PATH=\"$HOME/.kilo/bin:$HOME/.local/bin:$PATH\"; curl -fsSL https://kilo.ai/cli/install | bash; if [ \"$(id -u)\" = \"0\" ] && [ -f /root/.kilo/bin/kilo ]; then cp -f /root/.kilo/bin/kilo /usr/local/bin/kilo 2>/dev/null && chmod 755 /usr/local/bin/kilo 2>/dev/null || true; fi; if command -v kilo >/dev/null 2>&1; then echo \"[selfcode] kilo auth login を実行します…\"; kilo auth login; fi".into()),
        "beacon" => Some(crate::installs::beacon_terminal_install_cmd(st)),
        "hermes" => Some(hermes_install_script_body().replace('\n', "; ")),
        _ => None,
    }
}

fn spawn_install_flow(
    st: &Shared,
    rec: &Arc<TermRecord>,
    dir: &str,
    cmd: &str,
    install: &str,
    proc_user: Option<&str>,
) -> Result<(), String> {
    let proc_shell = st
        .container()
        .map(|c| c.shell)
        .unwrap_or_else(host_shell);
    let after = if cmd == "beacon" {
        "      echo '[selfcode] インストールが完了しました。beacon-collector サービスの状態は「AI設定」の beacon.sh カードで確認できます'".to_string()
    } else {
        format!(
            "      echo '[selfcode] インストールが完了しました。{} を起動します…'\n      exec {}",
            cmd, cmd
        )
    };
    let script = [
        format!(
            "printf '\\r\\n\\x1b[33m[selfcode] {} がインストールされていません。インストールしますか？ [Y/n] \\x1b[0m'",
            cmd
        ),
        "IFS= read -r ans".to_string(),
        "case \"${ans:-y}\" in".to_string(),
        "  y|Y|'')".to_string(),
        "    echo '[selfcode] インストールを開始します…'".to_string(),
        format!("    {}", install),
        format!("    if command -v {} >/dev/null 2>&1; then", cmd),
        after,
        "    else".to_string(),
        "    echo '[selfcode] インストールに失敗しました。もう一度お試しください'".to_string(),
        "    fi".to_string(),
        "    ;;".to_string(),
        "  *)".to_string(),
        "    echo '[selfcode] インストールをスキップしました'".to_string(),
        "    ;;".to_string(),
        "esac".to_string(),
        format!("exec {}", proc_shell),
    ]
    .join("\n");
    spawn_term_proc(st, rec, dir, &proc_shell, &["-c".to_string(), script], proc_user)
}

async fn set_term_cwd(st: &Shared, rec: &Arc<TermRecord>, target: &str) -> Result<(), String> {
    if let Some(ctx) = st.container() {
        let dir = target.to_string();
        run_container(
            st,
            &["sh", "-c", &format!("test -d {}", shq(if dir.is_empty() { "." } else { &dir }))],
            10000,
            None,
        )
        .await
        .map_err(|e| e.message)?;
        spawn_term_proc(st, rec, &dir, &ctx.shell, &[], None)?;
        rec.inner.lock().unwrap().cmd = String::new();
        rec.broadcast(json!({"type": "reset", "cwd": dir}));
        rec.broadcast_data(TERM_WELCOME);
        return Ok(());
    }
    let dir = st.cfg.resolve_rel(target).map_err(|e| e.message)?;
    let meta = tokio::fs::metadata(&dir).await.map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a directory".to_string());
    }
    let shell = host_shell();
    let args: Vec<String> = if shell.ends_with("bash") { vec!["-l".into()] } else { vec![] };
    let user = rec.inner.lock().unwrap().user.clone();
    spawn_term_proc(st, rec, &dir.to_string_lossy(), &shell, &args, user.as_deref())?;
    rec.inner.lock().unwrap().cmd = String::new();
    rec.broadcast(json!({"type": "reset", "cwd": dir.to_string_lossy()}));
    rec.broadcast_data(TERM_WELCOME);
    Ok(())
}

async fn set_term_user(st: &Shared, rec: &Arc<TermRecord>, target_user: &str, target: &str) -> Result<(), String> {
    if st.container().is_some() {
        return Err("コンテナ内ではユーザー切り替えはできません".to_string());
    }
    let valid = !target_user.is_empty()
        && target_user
            .chars()
            .enumerate()
            .all(|(i, c)| {
                if i == 0 {
                    c.is_ascii_alphabetic() || c == '_'
                } else {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                }
            });
    if !valid {
        return Err("invalid user".to_string());
    }
    let dir = st.cfg.resolve_rel(target).map_err(|e| e.message)?;
    let meta = tokio::fs::metadata(&dir).await.map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a directory".to_string());
    }
    rec.inner.lock().unwrap().user = Some(target_user.to_string());
    let shell = host_shell();
    let args: Vec<String> = if shell.ends_with("bash") { vec!["-l".into()] } else { vec![] };
    spawn_term_proc(st, rec, &dir.to_string_lossy(), &shell, &args, Some(target_user))?;
    rec.inner.lock().unwrap().cmd = String::new();
    rec.broadcast(json!({"type": "reset", "cwd": dir.to_string_lossy(), "user": target_user}));
    rec.broadcast_data(TERM_WELCOME);
    Ok(())
}

async fn exec_cmd(
    st: &Shared,
    rec: &Arc<TermRecord>,
    target: &str,
    cmd_raw: &str,
    force_root: bool,
    args_raw: &Value,
) -> Result<(), String> {
    let cmd = if cmd_raw.is_empty() { "freebuff" } else { cmd_raw }.to_string();
    if !cmd
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._/+-".contains(c))
    {
        return Err("invalid command".to_string());
    }
    let args: Vec<String> = args_raw
        .as_array()
        .map(|a| a.iter().map(|v| js_string(v)).collect())
        .unwrap_or_default();
    let full = if args.is_empty() {
        cmd.clone()
    } else {
        format!("{} {}", cmd, args.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" "))
    };
    if st.container().is_some() {
        let dir = target.to_string();
        run_container(
            st,
            &["sh", "-c", &format!("test -d {}", shq(if dir.is_empty() { "." } else { &dir }))],
            10000,
            None,
        )
        .await
        .map_err(|e| e.message)?;
        if let Some(install) = install_cmd(st, &cmd) {
            // opencode は Desktop の GUI バイナリ (rune) と同名のため、--version で CLI かどうかも判定する (ホスト側の find_bin と同様)
            let probe = if cmd == "opencode" {
                "export PATH=\"$HOME/.opencode/bin:$HOME/.local/bin:$HOME/.kilo/bin:$PATH\"; B=\"$(command -v opencode 2>/dev/null)\"; [ -n \"$B\" ] || exit 0; \"$B\" --version 2>/dev/null | grep -qi rune && exit 0; echo \"$B\"" .to_string()
            } else {
                format!(
                    "export PATH=\"$HOME/.opencode/bin:$HOME/.local/bin:$HOME/.kilo/bin:$PATH\"; command -v {}",
                    cmd
                )
            };
            let found = run_container(st, &["sh", "-c", &probe], 8000, None)
            .await
            .map(|r| !r.out().trim().is_empty())
            .unwrap_or(false);
            if !found {
                spawn_install_flow(st, rec, &dir, &cmd, &install, None)?;
                rec.inner.lock().unwrap().cmd = cmd.clone();
                rec.broadcast(json!({"type": "started", "cmd": cmd, "cwd": dir, "installing": true}));
                return Ok(());
            }
        }
        spawn_term_proc(st, rec, &dir, &cmd, &args, None)?;
        rec.inner.lock().unwrap().cmd = cmd.clone();
        rec.broadcast(json!({"type": "started", "cmd": cmd, "cwd": dir}));
        return Ok(());
    }
    let dir = st.cfg.resolve_rel(target).map_err(|e| e.message)?;
    let meta = tokio::fs::metadata(&dir).await.map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a directory".to_string());
    }
    let rec_user = rec.inner.lock().unwrap().user.clone();
    let exec_user = if force_root && st.cfg.is_root {
        Some("root".to_string())
    } else {
        rec_user
    };
    let env = make_shell_env(st);
    let user_home = exec_user
        .as_deref()
        .map(user_home_of)
        .unwrap_or_else(|| home_dir().to_string_lossy().to_string());
    let found_bin = find_bin(st, &cmd, env.get("PATH").map(|s| s.as_str()), Some(&user_home));
    if found_bin.is_none() {
        if let Some(install) = install_cmd(st, &cmd) {
            spawn_install_flow(st, rec, &dir.to_string_lossy(), &cmd, &install, exec_user.as_deref())?;
            rec.inner.lock().unwrap().cmd = cmd.clone();
            rec.broadcast(json!({"type": "started", "cmd": cmd, "cwd": dir.to_string_lossy(), "installing": true}));
            return Ok(());
        }
    }
    let shell = host_shell();
    // opencode はログインシェルの profile (/etc/profile) が PATH をリセットするため、
    // spawn_term_proc で先頭に付けた ~/.opencode/bin が無効になり、Desktop の
    // /usr/bin/opencode (GUI) を拾ってしまう。profile 読み込み後に CLI のある
    // ディレクトリを PATH 先頭へ戻してから起動する。
    let launch_full = if cmd == "opencode" {
        match found_bin.as_deref().and_then(|b| Path::new(b).parent()) {
            Some(parent) => format!("export PATH={}:\"$PATH\"; {}", shq(&parent.to_string_lossy()), full),
            None => full,
        }
    } else {
        full
    };
    spawn_term_proc(
        st,
        rec,
        &dir.to_string_lossy(),
        &shell,
        &["-l".to_string(), "-c".to_string(), launch_full],
        exec_user.as_deref(),
    )?;
    rec.inner.lock().unwrap().cmd = cmd.clone();
    rec.broadcast(json!({"type": "started", "cmd": cmd, "cwd": dir.to_string_lossy()}));
    Ok(())
}

pub async fn ws_handler(
    State(st): State<Shared>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let query = query_map(&uri);
    ws.on_upgrade(move |socket| handle_socket(st, socket, query))
}

async fn handle_socket(st: Shared, socket: WebSocket, query: HashMap<String, String>) {
    let id = query.get("id").cloned().unwrap_or_else(rand_id);
    let shell = host_shell();
    let container = st.container();
    let mut start_dir = if container.is_some() {
        query.get("cwd").cloned().unwrap_or_default()
    } else {
        st.cfg.root.to_string_lossy().to_string()
    };
    if container.is_none() {
        if let Some(c) = query.get("cwd") {
            if let Ok(d) = st.cfg.resolve_rel(c) {
                start_dir = d.to_string_lossy().to_string();
            }
        }
    }
    let user = if container.is_some() {
        None
    } else {
        Some(query.get("user").cloned().unwrap_or_else(|| st.cfg.term_user.clone()))
    };

    let (rec, fresh) = {
        let mut map = st.terminals.lock().unwrap();
        if let Some(existing) = map.get(&id) {
            (existing.clone(), false)
        } else {
            let (tx, _) = tokio::sync::broadcast::channel(1024);
            let rec = Arc::new(TermRecord {
                id: id.clone(),
                inner: Mutex::new(TermInner {
                    buf: Vec::new(),
                    cmd: String::new(),
                    user: user.clone(),
                    generation: 0,
                    writer: None,
                    master: None,
                    killer: None,
                    pid: None,
                    cols: 100,
                    rows: 30,
                }),
                tx,
            });
            map.insert(id.clone(), rec.clone());
            (rec, true)
        }
    };

    let (mut sender, mut receiver) = socket.split();
    let mut rx = rec.tx.subscribe();

    if fresh {
        let proc_shell = container
            .as_ref()
            .map(|c| c.shell.clone())
            .unwrap_or_else(|| shell.clone());
        let args: Vec<String> = if container.is_none() && shell.ends_with("bash") {
            vec!["-l".into()]
        } else {
            vec![]
        };
        if let Err(e) = spawn_term_proc(&st, &rec, &start_dir, &proc_shell, &args, user.as_deref()) {
            let msg = json!({"type": "data", "data": format!("\r\n\x1b[31m[selfcode] {}\x1b[0m\r\n", e)});
            let _ = sender.send(Message::Text(msg.to_string().into())).await;
            st.terminals.lock().unwrap().remove(&id);
            return;
        }
    }

    // 初回はウェルカム、再接続は保持出力を再送
    let (initial, cmd_state) = {
        let inner = rec.inner.lock().unwrap();
        (
            if fresh {
                TERM_WELCOME.to_string()
            } else {
                String::from_utf8_lossy(&inner.buf).to_string()
            },
            inner.cmd.clone(),
        )
    };
    let _ = sender
        .send(Message::Text(
            json!({"type": "data", "data": initial}).to_string().into(),
        ))
        .await;
    let _ = sender
        .send(Message::Text(json!({"type": "state", "cmd": cmd_state}).to_string().into()))
        .await;

    let rec2 = rec.clone();
    let st2 = st.clone();
    let id2 = id.clone();
    let mut send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(msg) => {
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        let Message::Text(text) = msg else {
            if matches!(msg, Message::Close(_)) {
                break;
            }
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            rec.broadcast_data("\r\n[selfcode] invalid message\r\n");
            continue;
        };
        match v["type"].as_str() {
            Some("input") => {
                let data = js_string(&v["data"]);
                let mut inner = rec.inner.lock().unwrap();
                if let Some(w) = inner.writer.as_mut() {
                    let _ = w.write_all(data.as_bytes());
                    let _ = w.flush();
                }
            }
            Some("resize") => {
                let cols = v["cols"].as_u64().unwrap_or(80) as u16;
                let rows = v["rows"].as_u64().unwrap_or(24) as u16;
                let mut inner = rec.inner.lock().unwrap();
                inner.cols = if cols == 0 { 80 } else { cols };
                inner.rows = if rows == 0 { 24 } else { rows };
                let (r, c) = (inner.rows, inner.cols);
                if let Some(m) = inner.master.as_mut() {
                    let _ = m.resize(PtySize {
                        rows: r,
                        cols: c,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
            }
            Some("cwd") => {
                if let Err(e) = set_term_cwd(&st2, &rec2, &js_string(&v["cwd"])).await {
                    rec.broadcast_data(&format!("\r\n\x1b[31m[selfcode] {}\x1b[0m\r\n", e));
                }
            }
            Some("exec") => {
                if let Err(e) = exec_cmd(
                    &st2,
                    &rec2,
                    &js_string(&v["cwd"]),
                    &js_string(&v["cmd"]),
                    v["root"].as_bool().unwrap_or(false),
                    &v["args"],
                )
                .await
                {
                    rec.broadcast_data(&format!("\r\n\x1b[31m[selfcode] {}\x1b[0m\r\n", e));
                }
            }
            Some("user") => {
                if let Err(e) =
                    set_term_user(&st2, &rec2, &js_string(&v["user"]), &js_string(&v["cwd"])).await
                {
                    rec.broadcast_data(&format!("\r\n\x1b[31m[selfcode] {}\x1b[0m\r\n", e));
                }
            }
            Some("kill") => {
                kill_record(&rec);
                st.terminals.lock().unwrap().remove(&id2);
                break;
            }
            _ => {}
        }
    }
    send_task.abort();
    let _ = &mut send_task;
}
