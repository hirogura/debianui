// beacon.sh / Hermes Agent / ヘッドレスブラウザの導入・状態管理。
// インストールスクリプト本文は server.js のものと同一。

use crate::container::*;
use crate::*;
use axum::{body::Bytes, extract::State, Json};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

// ================= 共通: バックグラウンドインストール =================

pub enum InstallKind {
    Beacon,
    Hermes,
    Headless,
    Font,
}

fn state_of<'a>(st: &'a Shared, kind: &InstallKind) -> &'a std::sync::Mutex<InstallState> {
    match kind {
        InstallKind::Beacon => &st.beacon_install,
        InstallKind::Hermes => &st.hermes_install,
        InstallKind::Headless => &st.headless_install,
        InstallKind::Font => &st.font_install,
    }
}

fn log_max(kind: &InstallKind) -> usize {
    let _ = kind;
    200
}

// インストールスクリプトをバックグラウンド実行し、ログを InstallState に積む。
// 完了時の追加ログと後処理は on_done で行う。
pub fn start_install(
    st: &Shared,
    kind: InstallKind,
    host_script: String,
    container_script: String,
    use_bash_lc: bool,
    env: Option<HashMap<String, String>>,
    done_log_ok: &'static str,
    done_log_ng_prefix: &'static str,
    label: &'static str,
) {
    let target = st.container();
    {
        let mut s = state_of(st, &kind).lock().unwrap();
        if s.running {
            return;
        }
        s.running = true;
        s.started_at = Some(now_ms());
        s.finished_at = None;
        s.ok = None;
        s.log = Vec::new();
        s.target = target.as_ref().map(|c| json!({"name": c.name, "runtime": c.runtime}));
    }
    println!(
        "[selfcode] {} install started{}",
        label,
        target.as_ref().map(|c| format!(" (container: {})", c.name)).unwrap_or_default()
    );
    let st2 = st.clone();
    tokio::spawn(async move {
        let (bin, args): (String, Vec<String>) = if let Some(ctx) = &target {
            let mut a = container_exec_args(&st2, &ctx.runtime, &ctx.name, false);
            if use_bash_lc {
                a.extend(["bash".into(), "-lc".into(), container_script]);
            } else {
                a.extend(["sh".into(), "-c".into(), container_script]);
            }
            (container_bin(&st2, &ctx.runtime), a)
        } else if use_bash_lc {
            ("bash".to_string(), vec!["-lc".to_string(), host_script])
        } else {
            ("bash".to_string(), vec!["-c".to_string(), host_script])
        };
        let mut cmd = tokio::process::Command::new(&bin);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if target.is_none() {
            if let Some(e) = &env {
                cmd.envs(e.iter());
            }
        }
        let code = match cmd.spawn() {
            Ok(mut child) => {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut tasks = Vec::new();
                if let Some(out) = child.stdout.take() {
                    let st3 = st2.clone();
                    let kind_ref = match kind {
                        InstallKind::Beacon => 0,
                        InstallKind::Hermes => 1,
                        InstallKind::Headless => 2,
                        InstallKind::Font => 3,
                    };
                    tasks.push(tokio::spawn(async move {
                        let mut lines = BufReader::new(out).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let k = match kind_ref {
                                0 => InstallKind::Beacon,
                                1 => InstallKind::Hermes,
                                2 => InstallKind::Headless,
                                _ => InstallKind::Font,
                            };
                            state_of(&st3, &k).lock().unwrap().push_log(&line, log_max(&k));
                        }
                    }));
                }
                if let Some(err) = child.stderr.take() {
                    let st3 = st2.clone();
                    let kind_ref = match kind {
                        InstallKind::Beacon => 0,
                        InstallKind::Hermes => 1,
                        InstallKind::Headless => 2,
                        InstallKind::Font => 3,
                    };
                    tasks.push(tokio::spawn(async move {
                        let mut lines = BufReader::new(err).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let k = match kind_ref {
                                0 => InstallKind::Beacon,
                                1 => InstallKind::Hermes,
                                2 => InstallKind::Headless,
                                _ => InstallKind::Font,
                            };
                            state_of(&st3, &k).lock().unwrap().push_log(&line, log_max(&k));
                        }
                    }));
                }
                let status = child.wait().await;
                for t in tasks {
                    let _ = t.await;
                }
                status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
            }
            Err(e) => {
                state_of(&st2, &kind)
                    .lock()
                    .unwrap()
                    .push_log(&format!("[selfcode] インストールの起動に失敗しました: {}", e), 200);
                -1
            }
        };
        let ok = code == 0;
        {
            let mut s = state_of(&st2, &kind).lock().unwrap();
            if ok {
                s.push_log(done_log_ok, 200);
            } else {
                s.push_log(&format!("{} (exit {})", done_log_ng_prefix, code), 200);
            }
            s.running = false;
            s.ok = Some(ok);
            s.finished_at = Some(now_ms());
        }
        println!("[selfcode] {} install {}", label, if ok { "finished" } else { "failed" });
        if ok && matches!(kind, InstallKind::Hermes) {
            let _ = apply_hermes_api_key(&st2).await;
        }
    });
}

fn install_running(st: &Shared, kind: &InstallKind) -> bool {
    state_of(st, kind).lock().unwrap().running
}

// ================= beacon.sh =================

const LEGACY_BEACON_BIN_DIR: &str = "/opt/beacon/bin";

fn beacon_bin_path(st: &Shared) -> Option<String> {
    if st.cfg.beacon_bin_raw.starts_with('/') {
        return find_bin(st, &st.cfg.beacon_bin_raw, None, None);
    }
    let term_home = user_home_of(&st.cfg.term_user);
    find_bin(st, &st.cfg.beacon_bin_raw, None, Some(&term_home))
}

fn beacon_env(st: &Shared) -> HashMap<String, String> {
    let mut env = process_env();
    env.insert("BEACON_DATA_DIR".into(), st.cfg.beacon_data_dir.to_string_lossy().to_string());
    let home = home_dir();
    for dir in [
        home.join(".local/bin"),
        st.cfg.beacon_bin_dir.clone(),
        Path::new(LEGACY_BEACON_BIN_DIR).to_path_buf(),
        Path::new("/usr/local/bin").to_path_buf(),
    ] {
        if dir.exists() {
            let d = dir.to_string_lossy().to_string();
            let path = env.get("PATH").cloned().unwrap_or_default();
            if !path.split(':').any(|p| p == d) {
                env.insert("PATH".into(), format!("{}:{}", d, path));
            }
        }
    }
    let run_user = format!("/run/user/{}", current_uid());
    if Path::new(&run_user).exists() {
        env.entry("XDG_RUNTIME_DIR".into()).or_insert(run_user.clone());
        if Path::new(&format!("{}/bus", run_user)).exists() {
            env.entry("DBUS_SESSION_BUS_ADDRESS".into())
                .or_insert(format!("unix:path={}/bus", run_user));
        }
        if Path::new(&format!("{}/keyring", run_user)).exists() {
            env.entry("GNOME_KEYRING_CONTROL".into())
                .or_insert(format!("{}/keyring", run_user));
        }
    }
    env
}

async fn beacon_service_info(st: &Shared) -> Value {
    if !Path::new("/run/systemd/system").exists() {
        return json!({"name": st.cfg.beacon_service, "available": false, "active": false, "state": null});
    }
    match run_out("systemctl", &["is-active", &st.cfg.beacon_service], 5000, None, None, None).await {
        Ok(r) => {
            let state = r
                .out()
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .last()
                .unwrap_or("unknown")
                .to_string();
            json!({"name": st.cfg.beacon_service, "available": true, "active": state == "active", "state": state})
        }
        Err(e) => json!({"name": st.cfg.beacon_service, "available": true, "active": false, "state": "unknown", "error": e.message}),
    }
}

fn beacon_container_probe(st: &Shared) -> String {
    format!(
        "export PATH=\"$HOME/.local/bin:{}:{}:/usr/local/bin:$PATH\"; B=\"$(command -v beacon)\"; echo \"bin:$B\"; if [ -n \"$B\" ]; then echo \"ver:$(\"$B\" version 2>/dev/null | head -n 1)\"; fi; if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then echo \"sysd:1\"; echo \"svc:$(systemctl is-active {} 2>/dev/null || true)\"; else echo \"sysd:0\"; fi; [ -d {} ] && echo \"data:1\" || echo \"data:0\"",
        st.cfg.beacon_bin_dir.display(),
        LEGACY_BEACON_BIN_DIR,
        st.cfg.beacon_service,
        shq(&st.cfg.beacon_data_dir.to_string_lossy())
    )
}

async fn beacon_container_status(st: &Shared) -> Value {
    let mut bin_path: Option<String> = None;
    let mut version: Option<String> = None;
    let mut systemd = false;
    let mut service: Option<String> = None;
    let mut data_exists = false;
    let mut probe_error: Option<String> = None;
    match run_container(st, &["sh", "-c", &beacon_container_probe(st)], 20000, None).await {
        Ok(r) => {
            let raw = format!("{}\n{}", r.out(), r.err());
            for line in raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                if let Some(v) = line.strip_prefix("bin:") {
                    bin_path = if v.is_empty() { None } else { Some(v.to_string()) };
                } else if let Some(v) = line.strip_prefix("ver:") {
                    version = if v.trim().is_empty() { None } else { Some(v.trim().to_string()) };
                } else if line == "sysd:1" {
                    systemd = true;
                } else if let Some(v) = line.strip_prefix("svc:") {
                    service = if v.trim().is_empty() { None } else { Some(v.trim().to_string()) };
                } else if line == "data:1" {
                    data_exists = true;
                }
            }
        }
        Err(e) => probe_error = Some(e.message),
    }
    let active = service.as_deref() == Some("active");
    json!({
        "installed": bin_path.is_some(),
        "binPath": bin_path,
        "version": version,
        "versionError": null,
        "harnesses": st.cfg.beacon_harnesses,
        "dataDir": {"path": st.cfg.beacon_data_dir.to_string_lossy(), "exists": data_exists},
        "service": {
            "name": st.cfg.beacon_service,
            "available": systemd,
            "active": active,
            "state": service,
            "stopped": !systemd || !active,
        },
        "probeError": probe_error,
    })
}

const BEACON_TARBALL_STEPS: &[&str] = &[
    "b_ver=\"$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/asymptote-labs/agent-beacon/releases/latest)\"",
    "b_ver=\"${b_ver##*/}\"",
    "b_ver=\"${b_ver#v}\"",
    "case \"$(uname -m)\" in x86_64|amd64) b_arch=amd64 ;; aarch64|arm64) b_arch=arm64 ;; *) echo \"[selfcode] 未対応のCPUアーキテクチャです: $(uname -m)\" >&2; exit 1 ;; esac",
    "b_dir=\"$(mktemp -d)\"",
    "cd \"$b_dir\" || exit 1",
    "curl -fsSL -o \"beacon_${b_ver}_linux_${b_arch}.tar.gz\" \"https://github.com/asymptote-labs/agent-beacon/releases/download/v${b_ver}/beacon_${b_ver}_linux_${b_arch}.tar.gz\"",
    "curl -fsSL -o checksums.txt \"https://github.com/asymptote-labs/agent-beacon/releases/download/v${b_ver}/checksums.txt\"",
    "grep \"beacon_${b_ver}_linux_${b_arch}.tar.gz\" checksums.txt | sha256sum -c - || echo \"[selfcode] checksums.txt の検証に失敗しました（このまま進めます）\"",
    "tar -xzf \"beacon_${b_ver}_linux_${b_arch}.tar.gz\"",
    "mkdir -p \"$HOME/.local/bin\"",
    "for b_bin in beacon beacon-hooks beacon-otelcol; do if [ -f \"$b_bin\" ]; then mv -f \"$b_bin\" \"$HOME/.local/bin/\"; fi; done",
    "echo \"[selfcode] beacon ${b_ver} を $HOME/.local/bin に導入しました\"",
];

fn beacon_endpoint_step(st: &Shared) -> String {
    let log_path = format!("{}/runtime.jsonl", st.cfg.beacon_data_dir.display());
    format!(
        "mkdir -p \"$BEACON_DATA_DIR\" 2>/dev/null || true; if ! \"$B\" endpoint install --log-path '{}' --harness '{}'; then echo '[selfcode] user モードでの設定に失敗したため、--system で再試行します…'; if [ \"$(id -u)\" = \"0\" ]; then \"$B\" endpoint install --log-path '{}' --harness '{}' --system || echo '[selfcode] beacon endpoint install に失敗しました（beacon endpoint doctor で確認できます）'; else sudo -n \"$B\" endpoint install --log-path '{}' --harness '{}' --system || echo '[selfcode] beacon endpoint install に失敗しました（beacon endpoint doctor で確認、または手動で再試行してください）'; fi; fi",
        log_path, st.cfg.beacon_harnesses, log_path, st.cfg.beacon_harnesses, log_path, st.cfg.beacon_harnesses
    )
}

fn beacon_path_export(st: &Shared) -> String {
    format!(
        "export PATH=\"$HOME/.local/bin:{}:{}:/usr/local/bin:$PATH\"",
        st.cfg.beacon_bin_dir.display(),
        LEGACY_BEACON_BIN_DIR
    )
}

fn build_beacon_install_script(st: &Shared) -> String {
    let mut lines: Vec<String> = vec![
        "set -e".into(),
        format!("export BEACON_DATA_DIR={}", shq(&st.cfg.beacon_data_dir.to_string_lossy())),
        beacon_path_export(st),
        "echo '[selfcode] beacon.sh (Agent Beacon) のインストールを開始します…'".into(),
        "if ! command -v beacon >/dev/null 2>&1; then".into(),
        "echo '[selfcode] 公式インストーラ（.deb/.rpm）を試します…'".into(),
        "curl -fsSL https://github.com/asymptote-labs/agent-beacon/releases/latest/download/install.sh | bash || true".into(),
        "fi".into(),
        "if ! command -v beacon >/dev/null 2>&1; then".into(),
        "echo '[selfcode] パッケージマネージャが非対応のため tarball からインストールします…'".into(),
    ];
    lines.extend(BEACON_TARBALL_STEPS.iter().map(|s| s.to_string()));
    lines.extend([
        "fi".into(),
        "if command -v beacon >/dev/null 2>&1; then".into(),
        "B=\"$(command -v beacon || echo beacon)\"".into(),
        "$B version".into(),
        "echo '[selfcode] エンドポイント（ハーネス計測）を設定します…'".into(),
        beacon_endpoint_step(st),
        "if command -v systemctl >/dev/null 2>&1 && [ -f /etc/systemd/system/beacon-collector.service ]; then".into(),
        "systemctl enable --now beacon-collector 2>/dev/null || [ \"$(id -u)\" = \"0\" ] || (command -v sudo >/dev/null 2>&1 && sudo -n systemctl enable --now beacon-collector) || true".into(),
        "echo \"[selfcode] beacon-collector サービス: $(systemctl is-active beacon-collector 2>/dev/null || echo 不明)\"".into(),
        "fi".into(),
        format!(
            "echo \"[selfcode] セッション記録の書き込み先: $(ls \\\"{}/runtime.jsonl\\\" 2>/dev/null || echo \\\"{}/runtime.jsonl（最初のイベント検出時に作成）\\\")\"",
            st.cfg.beacon_data_dir.display(),
            st.cfg.beacon_data_dir.display()
        ),
        "echo '[selfcode] インストールが完了しました'".into(),
        "else".into(),
        "echo '[selfcode] beacon CLI が見つかりません。インストールに失敗した可能性があります' >&2".into(),
        "exit 1".into(),
        "fi".into(),
    ]);
    lines.join("\n")
}

fn build_beacon_container_install_script(st: &Shared) -> String {
    let mut lines: Vec<String> = vec![
        "set -e".into(),
        format!("export BEACON_DATA_DIR={}", shq(&st.cfg.beacon_data_dir.to_string_lossy())),
        beacon_path_export(st),
        "echo '[selfcode] beacon.sh (Agent Beacon) をコンテナ内にインストールします…'".into(),
    ];
    lines.extend(BEACON_TARBALL_STEPS.iter().map(|s| s.to_string()));
    lines.extend([
        "B=\"$(command -v beacon || echo beacon)\"".into(),
        "$B version".into(),
        "echo '[selfcode] エンドポイント（ハーネス計測）を設定します…'".into(),
        beacon_endpoint_step(st),
        "echo '[selfcode] インストールが完了しました'".into(),
    ]);
    lines.join("\n")
}

async fn beacon_status(st: &Shared) -> Value {
    let target = st.container_json();
    let (installed, bin_path, version, version_error, service, data_dir, probe_error);
    if st.container().is_some() {
        let c = beacon_container_status(st).await;
        installed = c["installed"].clone();
        bin_path = c["binPath"].clone();
        version = c["version"].clone();
        version_error = Value::Null;
        service = c["service"].clone();
        data_dir = c["dataDir"].clone();
        probe_error = c["probeError"].clone();
    } else {
        let bp = beacon_bin_path(st);
        installed = json!(bp.is_some());
        data_dir = json!({"path": st.cfg.beacon_data_dir.to_string_lossy(), "exists": st.cfg.beacon_data_dir.exists()});
        service = beacon_service_info(st).await;
        let (mut ver, mut verr) = (Value::Null, Value::Null);
        if let Some(b) = &bp {
            match run_out(b, &["version"], 8000, None, None, None).await {
                Ok(r) => {
                    let text = format!("{}{}", r.out(), r.err());
                    ver = text
                        .lines()
                        .map(|l| l.trim())
                        .find(|l| !l.is_empty())
                        .map(|l| json!(l))
                        .unwrap_or(Value::Null);
                }
                Err(e) => verr = json!(e.message),
            }
        }
        bin_path = bp.map(|b| json!(b)).unwrap_or(Value::Null);
        version = ver;
        version_error = verr;
        probe_error = Value::Null;
    }
    json!({
        "installed": installed,
        "binPath": bin_path,
        "version": version,
        "versionError": version_error,
        "harnesses": st.cfg.beacon_harnesses,
        "dataDir": data_dir,
        "target": target,
        "service": service,
        "probeError": probe_error,
        "install": st.beacon_install.lock().unwrap().summary(),
    })
}

pub async fn beacon_status_route(State(st): State<Shared>) -> Json<Value> {
    Json(beacon_status(&st).await)
}

async fn beacon_service_action(st: &Shared, action: &str) -> ApiResult<Value> {
    // action: "restart" | "disable --now"
    if let Some(ctx) = st.container() {
        let info = beacon_container_status(st).await;
        if info["installed"].as_bool() != Some(true) {
            let msg = if action == "restart" {
                format!("コンテナ「{}」内に beacon がインストールされていません。「インストール」ボタンから導入してください", ctx.name)
            } else {
                format!("コンテナ「{}」内に beacon がインストールされていません", ctx.name)
            };
            return Err(ApiError::new(400, msg));
        }
        if info["service"]["available"].as_bool() != Some(true) {
            let verb = if action == "restart" { "再起動" } else { "停止" };
            return Err(ApiError::msg(format!(
                "コンテナ「{}」内では systemd が利用できないため {} を{}できません",
                ctx.name, st.cfg.beacon_service, verb
            )));
        }
        run_container(st, &["sh", "-c", &format!("systemctl {} {}", action, st.cfg.beacon_service)], 60000, None).await?;
    } else {
        if beacon_bin_path(st).is_none() {
            let msg = if action == "restart" {
                "beacon がインストールされていません。「AI設定」の「インストール」ボタンから導入してください".to_string()
            } else {
                "beacon がインストールされていません".to_string()
            };
            return Err(ApiError::new(400, msg));
        }
        let svc = beacon_service_info(st).await;
        if svc["available"].as_bool() != Some(true) {
            let verb = if action == "restart" { "再起動" } else { "停止" };
            return Err(ApiError::msg(format!(
                "systemd が利用できないため {} を{}できません",
                st.cfg.beacon_service, verb
            )));
        }
        let mut args: Vec<&str> = Vec::new();
        if !st.cfg.is_root {
            args.push("-n");
            args.push("systemctl");
        }
        args.extend(action.split(' '));
        args.push(&st.cfg.beacon_service);
        run_cmd(if st.cfg.is_root { "systemctl" } else { "sudo" }, &args, 60000).await?;
    }
    Ok(json!({"ok": true, "target": st.container_json()}))
}

pub async fn beacon_restart(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    match beacon_service_action(&st, "restart").await {
        Ok(v) => {
            println!("[selfcode] beacon collector restart requested");
            Ok(Json(v))
        }
        Err(e) if e.status.as_u16() == 400 => Err(e),
        Err(e) => Err(ApiError::msg(format!(
            "{} の再起動に失敗しました: {}",
            st.cfg.beacon_service, e.message
        ))),
    }
}

pub async fn beacon_stop(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    match beacon_service_action(&st, "disable --now").await {
        Ok(v) => {
            println!("[selfcode] beacon collector stop requested");
            Ok(Json(v))
        }
        Err(e) if e.status.as_u16() == 400 => Err(e),
        Err(e) => Err(ApiError::msg(format!(
            "{} の停止に失敗しました: {}",
            st.cfg.beacon_service, e.message
        ))),
    }
}

pub async fn beacon_install_route(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    if install_running(&st, &InstallKind::Beacon) {
        return Err(ApiError::new(409, "beacon のインストールが進行中です"));
    }
    start_install(
        &st,
        InstallKind::Beacon,
        build_beacon_install_script(&st),
        build_beacon_container_install_script(&st),
        false,
        Some(beacon_env(&st)),
        "[selfcode] インストールが完了しました。AI設定パネルの「状態更新」で反映されます",
        "[selfcode] インストールに失敗しました",
        "beacon",
    );
    Ok(Json(json!({"ok": true})))
}

// ================= Hermes / ヘッドレスブラウザ =================

async fn load_hermes_config(st: &Shared) -> Value {
    if let Some(c) = st.hermes_cfg.lock().unwrap().clone() {
        return c;
    }
    let mut cfg = read_state_file(&st.cfg.hermes_config(), json!({"geminiApiKey": ""})).await;
    if !cfg.is_object() {
        cfg = json!({"geminiApiKey": ""});
    }
    if !cfg["geminiApiKey"].is_string() {
        cfg["geminiApiKey"] = json!("");
    }
    *st.hermes_cfg.lock().unwrap() = Some(cfg.clone());
    cfg
}

async fn save_hermes_config(st: &Shared) -> ApiResult<()> {
    let cfg = st
        .hermes_cfg
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| json!({"geminiApiKey": ""}));
    write_state_file(&st.cfg.hermes_config(), &cfg).await
}

fn hermes_browser_script_body() -> String {
    r#"#!/bin/bash
# 使い方: start-browser.sh [headless|desktop]  (省略時は headless)
MODE="${1:-headless}"
export PATH="$HOME/.local/bin:$PATH"
mkdir -p "$HOME/.hermes"
CHROME_BIN="$(command -v cachyos-browser || command -v chromium-browser || command -v chromium || command -v google-chrome || command -v google-chrome-stable || true)"
if [ -z "$CHROME_BIN" ]; then echo 'Chromium 系ブラウザが見つかりません' >&2; exit 1; fi

wait_cdp() {
  for i in $(seq 1 20); do
    if curl -fsS --max-time 1 http://localhost:9222/json/version >/dev/null 2>&1; then
      echo "CDP ready: http://localhost:9222"
      return 0
    fi
    sleep 0.5
  done
  echo 'CDP ポートに応答がありません。ブラウザのログ:' >&2
  if [ -f "$HOME/.hermes/browser.log" ]; then tail -n 15 "$HOME/.hermes/browser.log" >&2; fi
  return 1
}

start_headless() {
  pkill -f 'remote-debugging-port=9222' >/dev/null 2>&1 || true
  pkill -f 'Xvfb :99' >/dev/null 2>&1 || true
  if command -v Xvfb >/dev/null 2>&1; then
    Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
    export DISPLAY=:99
  fi
  "$CHROME_BIN" --no-sandbox --disable-dev-shm-usage --remote-debugging-port=9222 --headless=new --user-data-dir="$HOME/.hermes/chrome-profile" about:blank >/dev/null 2>&1 &
  echo headless > "$HOME/.hermes/browser-mode"
  echo 'browser started (headless)'
}

start_desktop() {
  if curl -fsS --max-time 2 http://localhost:9222/json/version >/dev/null 2>&1; then
    echo 'CDP ポート 9222 は既に使用されています。先に「停止」を押してください。' >&2
    return 1
  fi
  if [ -f "$HOME/.hermes/desktop-env" ]; then . "$HOME/.hermes/desktop-env"; fi
  DESKTOP_USER="$(cat "$HOME/.hermes/desktop-user" 2>/dev/null || true)"
  PROFILE_BASE="${DESKTOP_HOME:-$HOME}"
  if [ -n "$DESKTOP_USER" ] && [ "$(id -u)" = "0" ]; then runuser -u "$DESKTOP_USER" -- mkdir -p "$PROFILE_BASE/.hermes" 2>/dev/null || true; fi
  ENV_ARGS=()
  for k in DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS XDG_SESSION_TYPE XDG_DATA_DIRS; do
    v="$(printenv "$k" 2>/dev/null || true)"
    if [ -n "$v" ]; then ENV_ARGS+=("$k=$v"); fi
  done
  if [ -n "$DESKTOP_USER" ] && [ "$(id -u)" = "0" ] && command -v runuser >/dev/null 2>&1; then
    runuser -u "$DESKTOP_USER" -- env "${ENV_ARGS[@]}" "$CHROME_BIN" --no-sandbox --disable-dev-shm-usage --remote-debugging-port=9222 --user-data-dir="$PROFILE_BASE/.hermes/chrome-profile-desktop" --no-first-run --no-default-browser-check about:blank > "$HOME/.hermes/browser.log" 2>&1 &
  else
    "$CHROME_BIN" --no-sandbox --disable-dev-shm-usage --remote-debugging-port=9222 --user-data-dir="$PROFILE_BASE/.hermes/chrome-profile-desktop" --no-first-run --no-default-browser-check about:blank > "$HOME/.hermes/browser.log" 2>&1 &
  fi
  echo desktop > "$HOME/.hermes/browser-mode"
  echo 'browser started (desktop)'
}

case "$MODE" in
  headless) start_headless || exit 1 ;;
  desktop)  start_desktop  || exit 1 ;;
  *) echo "使い方: $0 [headless|desktop]" >&2; exit 2 ;;
esac
wait_cdp"#
        .to_string()
}

fn hermes_stop_browser_script_body() -> String {
    r#"#!/bin/bash
# Hermes 専用プロファイルのブラウザだけを停止する（KDE セッションの既存ブラウザは残す）
pkill -f 'chrome-profile' >/dev/null 2>&1 || true
pkill -f 'remote-debugging-port=9222' >/dev/null 2>&1 || true
pkill -f 'Xvfb :99' >/dev/null 2>&1 || true
rm -f "$HOME/.hermes/browser-mode"
echo stopped"#
        .to_string()
}

fn browser_deps_lines() -> Vec<&'static str> {
    vec![
        "if command -v apt-get >/dev/null 2>&1; then",
        "  (sudo -n apt-get update || apt-get update || true)",
        "  (sudo -n apt-get install -y chromium-browser xvfb libnss3 libatk1.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || apt-get install -y chromium-browser xvfb libnss3 libatk1.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || sudo -n apt-get install -y chromium xvfb libnss3 libatk1.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || apt-get install -y chromium xvfb libnss3 libatk1.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || sudo -n apt-get install -y chromium xvfb libnss3 libatk1.0-0t64 libcups2t64 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || apt-get install -y chromium xvfb libnss3 libatk1.0-0t64 libcups2t64 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 libxrandr2 libgbm1 libpango-1.0-0 libcairo2 curl git || true)",
        "elif command -v pacman >/dev/null 2>&1; then",
        "  (sudo -n pacman -Sy --noconfirm chromium xorg-server-xvfb nss atk cups libdrm libxkbcommon libxcomposite libxdamage libxrandr mesa pango cairo curl git || pacman -Sy --noconfirm chromium xorg-server-xvfb nss atk cups libdrm libxkbcommon libxcomposite libxdamage libxrandr mesa pango cairo curl git || true)",
        "elif command -v apk >/dev/null 2>&1; then",
        "  (apk add --no-cache chromium xvfb nss atk cups-libs libdrm libxkbcommon libxcomposite libxdamage libxrandr mesa-gbm pango cairo curl git bash || true)",
        "elif command -v dnf >/dev/null 2>&1; then",
        "  (sudo -n dnf install -y chromium xvfb nss atk cups-libs libdrm libxkbcommon libXcomposite libXdamage libXrandr mesa-libgbm pango cairo curl git || dnf install -y chromium xvfb nss atk cups-libs libdrm libxkbcommon libXcomposite libXdamage libXrandr mesa-libgbm pango cairo curl git || true)",
        "elif command -v yum >/dev/null 2>&1; then",
        "  (sudo -n yum install -y chromium xvfb nss atk cups-libs libdrm libxkbcommon libXcomposite libXdamage libXrandr mesa-libgbm pango cairo curl git || yum install -y chromium xvfb nss atk cups-libs libdrm libxkbcommon libXcomposite libXdamage libXrandr mesa-libgbm pango cairo curl git || true)",
        "fi",
    ]
}

pub fn hermes_install_script_body() -> String {
    let mut lines: Vec<String> = vec![
        "set -e".into(),
        "export PATH=\"$HOME/.local/bin:$PATH\"".into(),
        "echo '[selfcode] Hermes Agent のインストールを開始します…'".into(),
    ];
    lines.extend(browser_deps_lines().iter().map(|s| s.to_string()));
    lines.extend([
        "echo '[selfcode] Hermes Agent 本体をセットアップします…'".into(),
        "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash".into(),
        "mkdir -p \"$HOME/.hermes\"".into(),
        format!("cat > \"$HOME/.hermes/start-browser.sh\" <<'SH'\n{}\nSH", hermes_browser_script_body()),
        format!("cat > \"$HOME/.hermes/stop-browser.sh\" <<'SH'\n{}\nSH", hermes_stop_browser_script_body()),
        "chmod +x \"$HOME/.hermes/start-browser.sh\" \"$HOME/.hermes/stop-browser.sh\"".into(),
        "if command -v hermes >/dev/null 2>&1; then".into(),
        "  hermes config set browser.cdp_url http://localhost:9222 || true".into(),
        "fi".into(),
        "echo '[selfcode] Hermes のインストール処理が完了しました'".into(),
    ]);
    lines.join("\n")
}

fn headless_install_script_body() -> String {
    let mut lines: Vec<String> = vec![
        "set -e".into(),
        "export PATH=\"$HOME/.local/bin:$PATH\"".into(),
        "echo '[selfcode] ヘッドレスブラウザ環境のインストールを開始します…'".into(),
    ];
    lines.extend(browser_deps_lines().iter().map(|s| s.to_string()));
    lines.extend([
        "mkdir -p \"$HOME/.hermes\"".into(),
        format!("cat > \"$HOME/.hermes/start-browser.sh\" <<'SH'\n{}\nSH", hermes_browser_script_body()),
        format!("cat > \"$HOME/.hermes/stop-browser.sh\" <<'SH'\n{}\nSH", hermes_stop_browser_script_body()),
        "chmod +x \"$HOME/.hermes/start-browser.sh\" \"$HOME/.hermes/stop-browser.sh\"".into(),
        "if command -v hermes >/dev/null 2>&1; then hermes config set browser.cdp_url http://localhost:9222 || true; fi".into(),
        "echo '[selfcode] ヘッドレスブラウザ環境のインストールが完了しました'".into(),
    ]);
    lines.join("\n")
}

fn font_install_script_body() -> String {
    [
        "set -e",
        "export PATH=\"$HOME/.local/bin:$PATH\"",
        "echo '[selfcode] 日本語フォント (fonts-noto-cjk) のインストールを開始します…'",
        "if command -v apt-get >/dev/null 2>&1; then",
        "  (sudo -n apt-get update || apt-get update || true)",
        "  sudo -n apt-get install -y fonts-noto-cjk || apt-get install -y fonts-noto-cjk",
        "elif command -v pacman >/dev/null 2>&1; then",
        "  sudo -n pacman -Sy --noconfirm noto-fonts-cjk || pacman -Sy --noconfirm noto-fonts-cjk",
        "elif command -v apk >/dev/null 2>&1; then",
        "  apk add --no-cache font-noto-cjk",
        "elif command -v dnf >/dev/null 2>&1; then",
        "  sudo -n dnf install -y google-noto-sans-cjk-fonts || dnf install -y google-noto-sans-cjk-fonts",
        "elif command -v yum >/dev/null 2>&1; then",
        "  sudo -n yum install -y google-noto-sans-cjk-fonts || yum install -y google-noto-sans-cjk-fonts",
        "else",
        "  echo '[selfcode] 対応するパッケージマネージャーが見つかりません' >&2",
        "  exit 1",
        "fi",
        "echo '[selfcode] 日本語フォントのインストールが完了しました'",
    ]
    .join("\n")
}

async fn apply_hermes_api_key(st: &Shared) -> ApiResult<()> {
    let cfg = load_hermes_config(st).await;
    let key = cfg["geminiApiKey"].as_str().unwrap_or("").trim().to_string();
    if key.is_empty() {
        return Ok(());
    }
    let cmd = format!(
        "mkdir -p \"$HOME/.hermes\"; export PATH=\"$HOME/.local/bin:$PATH\"; if command -v hermes >/dev/null 2>&1; then hermes config set GOOGLE_API_KEY {} >/dev/null 2>&1 || true; fi; touch \"$HOME/.hermes/.env\"; tmp=\"$HOME/.hermes/.env.tmp\"; grep -v '^GOOGLE_API_KEY=' \"$HOME/.hermes/.env\" > \"$tmp\" 2>/dev/null || true; echo {} >> \"$tmp\"; mv \"$tmp\" \"$HOME/.hermes/.env\"",
        shq(&key),
        shq(&format!("GOOGLE_API_KEY={}", key))
    );
    if st.container().is_some() {
        let _ = run_container(st, &["sh", "-c", &cmd], 30000, None).await;
    } else {
        let _ = run_cmd("bash", &["-c", &cmd], 30000).await;
    }
    Ok(())
}

async fn hermes_browser_status(st: &Shared) -> Value {
    let cdp_url = "http://localhost:9222";
    let script = format!(
        "curl -fsS --max-time 2 {} 2>/dev/null || true; printf \"\\nMODE:\"; cat \"$HOME/.hermes/browser-mode\" 2>/dev/null || true",
        shq(&format!("{}/json/version", cdp_url))
    );
    let mut raw = String::new();
    if st.container().is_some() {
        if let Ok(r) = run_container(st, &["sh", "-c", &script], 8000, None).await {
            raw = r.out();
        }
    } else if let Ok(r) = run_out("bash", &["-c", &script], 8000, None, None, None).await {
        raw = r.out();
    }
    let mut mode: Option<String> = None;
    for line in raw.lines() {
        if let Some(m) = line.strip_prefix("MODE:") {
            let m = m.trim();
            if m == "headless" || m == "desktop" {
                mode = Some(m.to_string());
            }
        }
    }
    let (mut version, mut running) = (Value::Null, false);
    if let (Some(first), Some(last)) = (raw.find('{'), raw.rfind('}')) {
        if last > first {
            if let Ok(j) = serde_json::from_str::<Value>(&raw[first..=last]) {
                version = j["Browser"].clone();
                running = true;
            }
        }
    }
    json!({"cdpUrl": cdp_url, "running": running, "version": version, "mode": mode})
}

async fn run_hermes_browser_script(st: &Shared, script_path: &str, extra: &[&str], timeout_ms: u64) -> (bool, String, String) {
    let mut cmd = format!("bash {}", script_path);
    for a in extra {
        cmd.push(' ');
        cmd.push_str(&shq(a));
    }
    if st.container().is_some() {
        match run_container(st, &["sh", "-c", &cmd], timeout_ms, None).await {
            Ok(r) => (true, r.out(), r.err()),
            Err(e) => (false, String::new(), e.message),
        }
    } else {
        match run_out("bash", &["-c", &cmd], timeout_ms, None, None, None).await {
            Ok(r) => (r.code == 0, r.out(), r.err()),
            Err(e) => (false, String::new(), e.message),
        }
    }
}

fn user_name_of_uid(uid: u32) -> Option<String> {
    passwd_entries()
        .into_iter()
        .find(|p| p.len() >= 3 && p[2].parse::<u32>().ok() == Some(uid))
        .map(|p| p[0].clone())
}

struct DesktopSession {
    user: String,
    env: HashMap<String, String>,
}

fn detect_desktop_session() -> Option<DesktopSession> {
    let rd = std::fs::read_dir("/proc").ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{}/environ", name)) else { continue };
        let mut env = HashMap::new();
        for kv in raw.split(|b| *b == 0) {
            let s = String::from_utf8_lossy(kv);
            if let Some((k, v)) = s.split_once('=') {
                env.insert(k.to_string(), v.to_string());
            }
        }
        if !env.contains_key("DISPLAY") && !env.contains_key("WAYLAND_DISPLAY") {
            continue;
        }
        if !env.contains_key("XAUTHORITY") && !env.contains_key("XDG_RUNTIME_DIR") {
            continue;
        }
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(format!("/proc/{}", name)) else { continue };
        let uid = meta.uid();
        if uid == 0 {
            continue;
        }
        let Some(user) = user_name_of_uid(uid) else { continue };
        return Some(DesktopSession { user, env });
    }
    None
}

// 検出したデスクトップセッション環境のうち、GUI を必要とするツール（opencode v2 など）に
// 必要なキーを返す。selfcode が systemd (root) で動いていて DISPLAY を持たない場合に使う
// （desktopSessionEnv 相当）。
pub fn desktop_session_env() -> HashMap<String, String> {
    let Some(session) = detect_desktop_session() else {
        return HashMap::new();
    };
    let keys = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "XDG_SESSION_TYPE", "XDG_DATA_DIRS"];
    keys.iter()
        .filter_map(|k| session.env.get(*k).filter(|v| !v.is_empty()).map(|v| (k.to_string(), v.clone())))
        .collect()
}

async fn write_desktop_session(st: &Shared, session: &DesktopSession) {
    let keys = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "XDG_SESSION_TYPE", "XDG_DATA_DIRS"];
    let mut lines: Vec<String> = keys
        .iter()
        .filter_map(|k| session.env.get(*k).map(|v| format!("export {}={}", k, shq(v))))
        .collect();
    if let Some(home) = session.env.get("HOME") {
        lines.push(format!("export DESKTOP_HOME={}", shq(home)));
    }
    let cmds = format!(
        "mkdir -p \"$HOME/.hermes\"\ncat > \"$HOME/.hermes/desktop-env\" <<'SC'\n{}\nSC\nprintf '%s\\n' {} > \"$HOME/.hermes/desktop-user\"",
        lines.join("\n"),
        shq(&session.user)
    );
    if st.container().is_some() {
        let _ = run_container(st, &["sh", "-c", &cmds], 10000, None).await;
    } else {
        let _ = run_out("bash", &["-c", &cmds], 10000, None, None, None).await;
    }
}

async fn ensure_hermes_browser_scripts(st: &Shared) {
    let cmds = format!(
        "mkdir -p \"$HOME/.hermes\"\ncat > \"$HOME/.hermes/start-browser.sh\" <<'SC'\n{}\nSC\ncat > \"$HOME/.hermes/stop-browser.sh\" <<'SC'\n{}\nSC\nchmod +x \"$HOME/.hermes/start-browser.sh\" \"$HOME/.hermes/stop-browser.sh\"",
        hermes_browser_script_body(),
        hermes_stop_browser_script_body()
    );
    if st.container().is_some() {
        let _ = run_container(st, &["sh", "-c", &cmds], 10000, None).await;
    } else {
        let _ = run_out("bash", &["-c", &cmds], 10000, None, None, None).await;
    }
}

async fn hermes_status(st: &Shared) -> Value {
    let cfg = load_hermes_config(st).await;
    let script = "export PATH=\"$HOME/.local/bin:$HOME/.hermes/bin:$PATH\"; B=\"$(command -v hermes 2>/dev/null || true)\"; echo \"bin:$B\"; if [ -n \"$B\" ]; then \"$B\" --version 2>/dev/null | head -n 1 || \"$B\" version 2>/dev/null | head -n 1 || true; fi";
    let mut bin_path: Option<String> = None;
    let mut version: Option<String> = None;
    let out = if st.container().is_some() {
        run_container(st, &["sh", "-lc", script], 15000, None).await.map(|r| r.out()).unwrap_or_default()
    } else {
        run_out("bash", &["-lc", script], 15000, None, None, None)
            .await
            .map(|r| format!("{}\n{}", r.out(), r.err()))
            .unwrap_or_default()
    };
    for line in out.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        if let Some(v) = line.strip_prefix("bin:") {
            bin_path = if v.is_empty() { None } else { Some(v.to_string()) };
        } else if version.is_none() {
            version = Some(line.to_string());
        }
    }
    json!({
        "installed": bin_path.is_some(),
        "binPath": bin_path,
        "version": version,
        "hasKey": !cfg["geminiApiKey"].as_str().unwrap_or("").trim().is_empty(),
        "target": st.container_json(),
        "install": st.hermes_install.lock().unwrap().summary(),
        "browser": hermes_browser_status(st).await,
    })
}

pub async fn hermes_status_route(State(st): State<Shared>) -> Json<Value> {
    Json(hermes_status(&st).await)
}

pub async fn hermes_install_route(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    if install_running(&st, &InstallKind::Hermes) {
        return Err(ApiError::new(409, "Hermes のインストールが進行中です"));
    }
    let script = hermes_install_script_body();
    start_install(
        &st,
        InstallKind::Hermes,
        script.clone(),
        script,
        true,
        Some(process_env()),
        "[selfcode] インストールが完了しました。APIキー設定やターミナル起動を行ってください。",
        "[selfcode] インストールに失敗しました",
        "hermes",
    );
    Ok(Json(json!({"ok": true})))
}

pub async fn hermes_browser_start(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let mode = if b["mode"].as_str() == Some("desktop") { "desktop" } else { "headless" };
    ensure_hermes_browser_scripts(&st).await;
    if mode == "desktop" {
        let session = detect_desktop_session();
        if session.is_none() && st.container().is_none() {
            return Err(ApiError::msg(
                "KDE デスクトップセッションが見つかりません。デスクトップモードにはログイン中の KDE セッションが必要です。",
            ));
        }
        if let Some(s) = &session {
            write_desktop_session(&st, s).await;
        }
    }
    let (ok, out, err) = run_hermes_browser_script(&st, "\"$HOME/.hermes/start-browser.sh\"", &[mode], 40000).await;
    if !ok {
        let msg = if !err.trim().is_empty() { err } else if !out.trim().is_empty() { out } else { "CDP ブラウザの起動に失敗しました".to_string() };
        let trimmed: String = msg.trim().chars().rev().take(1200).collect::<String>().chars().rev().collect();
        return Err(ApiError::msg(trimmed));
    }
    Ok(Json(json!({
        "ok": true,
        "mode": mode,
        "output": out.trim(),
        "browser": hermes_browser_status(&st).await,
    })))
}

pub async fn hermes_browser_stop(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    ensure_hermes_browser_scripts(&st).await;
    let (ok, out, err) = run_hermes_browser_script(&st, "\"$HOME/.hermes/stop-browser.sh\"", &[], 20000).await;
    if !ok {
        let msg = if !err.trim().is_empty() { err } else if !out.trim().is_empty() { out } else { "CDP ブラウザの停止に失敗しました".to_string() };
        let trimmed: String = msg.trim().chars().rev().take(1200).collect::<String>().chars().rev().collect();
        return Err(ApiError::msg(trimmed));
    }
    Ok(Json(json!({
        "ok": true,
        "output": out.trim(),
        "browser": hermes_browser_status(&st).await,
    })))
}

pub async fn hermes_settings_put(State(st): State<Shared>, body: Bytes) -> ApiResult<Json<Value>> {
    let b = body_json(&body);
    let mut cfg = load_hermes_config(&st).await;
    if b.get("geminiApiKey").is_some() {
        cfg["geminiApiKey"] = json!(js_string(&b["geminiApiKey"]).trim());
        *st.hermes_cfg.lock().unwrap() = Some(cfg.clone());
        save_hermes_config(&st).await?;
        if !cfg["geminiApiKey"].as_str().unwrap_or("").is_empty() {
            let _ = apply_hermes_api_key(&st).await;
        }
    }
    Ok(Json(json!({
        "ok": true,
        "hasKey": !cfg["geminiApiKey"].as_str().unwrap_or("").is_empty(),
    })))
}

pub async fn hermes_settings_delete(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    let mut cfg = load_hermes_config(&st).await;
    cfg["geminiApiKey"] = json!("");
    *st.hermes_cfg.lock().unwrap() = Some(cfg);
    save_hermes_config(&st).await?;
    Ok(Json(json!({"ok": true, "hasKey": false})))
}

async fn headless_status(st: &Shared) -> Value {
    let script = [
        "export PATH=\"$HOME/.local/bin:$PATH\"",
        "B=\"$(command -v cachyos-browser || command -v chromium-browser || command -v chromium || command -v google-chrome || command -v google-chrome-stable || true)\"",
        "echo \"bin:$B\"",
        "if [ -n \"$B\" ]; then echo \"ver:$(\"$B\" --version 2>/dev/null | head -n 1)\"; fi",
        "if command -v Xvfb >/dev/null 2>&1; then echo \"xvfb:1\"; else echo \"xvfb:0\"; fi",
        "if command -v fc-list >/dev/null 2>&1 && fc-list 2>/dev/null | grep -qi \"noto.*cjk\"; then echo \"font:1\"; else echo \"font:0\"; fi",
    ]
    .join("; ");
    let mut bin_path: Option<String> = None;
    let mut version: Option<String> = None;
    let mut xvfb = false;
    let mut font = false;
    let raw = if st.container().is_some() {
        run_container(st, &["sh", "-lc", &script], 15000, None).await.map(|r| r.out()).unwrap_or_default()
    } else {
        run_out("bash", &["-lc", &script], 15000, None, None, None)
            .await
            .map(|r| format!("{}\n{}", r.out(), r.err()))
            .unwrap_or_default()
    };
    for line in raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        if let Some(v) = line.strip_prefix("bin:") {
            bin_path = if v.is_empty() { None } else { Some(v.to_string()) };
        } else if let Some(v) = line.strip_prefix("ver:") {
            version = if v.is_empty() { None } else { Some(v.to_string()) };
        } else if line == "xvfb:1" {
            xvfb = true;
        } else if line == "font:1" {
            font = true;
        }
    }
    json!({
        "installed": bin_path.is_some(),
        "binPath": bin_path,
        "version": version,
        "xvfb": xvfb,
        "target": st.container_json(),
        "install": st.headless_install.lock().unwrap().summary(),
        "japaneseFont": {
            "installed": font,
            "install": st.font_install.lock().unwrap().summary(),
        },
        "cdp": hermes_browser_status(st).await,
    })
}

pub async fn headless_status_route(State(st): State<Shared>) -> Json<Value> {
    Json(headless_status(&st).await)
}

pub async fn headless_install_route(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    if install_running(&st, &InstallKind::Headless) {
        return Err(ApiError::new(409, "ヘッドレスブラウザのインストールが進行中です"));
    }
    let script = headless_install_script_body();
    start_install(
        &st,
        InstallKind::Headless,
        script.clone(),
        script,
        true,
        Some(process_env()),
        "[selfcode] インストールが完了しました。Hermes パネルの「CDPブラウザ起動」から起動できます。",
        "[selfcode] インストールに失敗しました",
        "headless browser",
    );
    Ok(Json(json!({"ok": true})))
}

pub async fn font_install_route(State(st): State<Shared>) -> ApiResult<Json<Value>> {
    if install_running(&st, &InstallKind::Font) {
        return Err(ApiError::new(409, "日本語フォントのインストールが進行中です"));
    }
    let script = font_install_script_body();
    start_install(
        &st,
        InstallKind::Font,
        script.clone(),
        script,
        true,
        Some(process_env()),
        "[selfcode] インストールが完了しました。ヘッドレスブラウザで日本語が表示できるようになります。",
        "[selfcode] インストールに失敗しました",
        "japanese font",
    );
    Ok(Json(json!({"ok": true})))
}

pub async fn log_clear(State(st): State<Shared>) -> Json<Value> {
    st.headless_install.lock().unwrap().log.clear();
    st.font_install.lock().unwrap().log.clear();
    Json(json!({"ok": true}))
}

// ターミナルから beacon をインストールする際のコマンド（INSTALL_CMDS.beacon 相当）
pub fn beacon_terminal_install_cmd(st: &Shared) -> String {
    let mut parts: Vec<String> = vec![beacon_path_export(st)];
    parts.extend(BEACON_TARBALL_STEPS.iter().map(|s| s.to_string()));
    parts.push("B=\"$(command -v beacon || echo beacon)\"".into());
    parts.push("$B version".into());
    parts.push(beacon_endpoint_step(st));
    parts.join("; ")
}
