// VM 一覧・詳細・作成・編集・操作・ストレージ・ネットワーク・
// スナップショット等のルートハンドラ。
// Flask 版 app.py の該当範囲を virsh 経由に置き換えて移植したもの。
// リクエストは全て JSON ボディ (Flask 版でも request.form / request.args の
// 使用はこの範囲には無い)。

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::Router;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path as FsPath;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::common::{
    attr, child, find_all_descendants, find_descendant, flash, json_err, json_ok, render,
    run_timeout, virsh, xml_escape, AppState,
};

// Debian 版 app.py と同じく QEMU の版に依存しない "q35" エイリアス。
// 作成フォームではホストで使える最新 Q35 が選択され明示指定される。
const DEFAULT_MACHINE_TYPE: &str = "q35";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/vm/create", get(vm_create).post(vm_create))
        .route("/vm/create-xml", post(vm_create_xml))
        .route("/vm/{name}", get(vm_detail))
        .route("/vm/{name}/edit", get(vm_edit).post(vm_edit))
        .route("/api/usb-devices", get(api_usb_devices))
        .route("/api/vm/{name}/autostart", post(vm_autostart))
        .route("/api/vm/{name}/action", post(vm_action))
        .route("/api/vm/{name}/xml", get(vm_xml).put(vm_xml))
        .route("/api/vm/{name}/disks", get(vm_disks))
        .route("/api/vm/{name}/bootorder", get(vm_bootorder).put(vm_bootorder))
        .route("/api/storage", get(api_storage))
        .route("/api/block-devices", get(api_block_devices))
        .route("/api/storage-pool-volumes", get(api_storage_pool_volumes))
        .route("/api/iso-files", get(api_iso_files))
        .route("/api/networks", get(api_networks))
        .route("/api/networks/{name}/repair", post(api_network_repair))
        .route("/api/vm/{name}/snapshots", get(api_snapshots))
        .route("/api/vm/{name}/snapshot-create", post(api_snapshot_create))
        .route("/api/vm/{name}/snapshot-delete", post(api_snapshot_delete))
        .route("/api/vm/{name}/snapshot-revert", post(api_snapshot_revert))
        .route("/api/vm/{name}/vnc-info", get(api_vnc_info))
        .route("/api/vm/{name}/status", get(api_vm_status))
        .route("/api/vm/{name}/ip", get(api_vm_ip))
        .route("/api/vm/{name}/serv-ui", get(api_vm_serv_ui))
}

// ============================================================
// 共通ヘルパー
// ============================================================

/// JSON ボディをオブジェクトとして読む。オブジェクトでなければ None。
fn parse_json_object(body: &Bytes) -> Option<Value> {
    let v: Value = serde_json::from_slice(body).ok()?;
    if v.is_object() {
        Some(v)
    } else {
        None
    }
}

/// JSON ボディをオブジェクトとして読む。不正・非オブジェクトは空オブジェクト
/// (Flask の `request.json or {}` 相当)。
fn parse_json_or_empty(body: &Bytes) -> Value {
    parse_json_object(body).unwrap_or_else(|| json!({}))
}

/// Python の bool(value) 相当の真偽判定。
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// payload の値を文字列として取り出す (数値等は Python の f-string 相当に変換)。
fn v_str(payload: &Value, key: &str) -> String {
    match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        _ => String::new(),
    }
}

fn v_str_or(payload: &Value, key: &str, default: &str) -> String {
    match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        _ => default.to_string(),
    }
}

/// URL パスセグメント用パーセントエンコード (リダイレクト先生成用)。
fn url_encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn not_found_vm(name: &str) -> Response {
    json_err(
        StatusCode::NOT_FOUND,
        format!("VM '{}' が見つかりません", name),
    )
}

fn err_value(msg: impl Into<String>) -> Value {
    json!({ "error": msg.into() })
}

/// virsh dominfo の解析結果。
struct DomInfo {
    id: Option<i64>,
    state: String,
    autostart: bool,
    uuid: String,
}

impl DomInfo {
    fn is_active(&self) -> bool {
        self.id.is_some()
    }
}

async fn dom_info(name: &str) -> Result<DomInfo, String> {
    let out = virsh(&["dominfo", name]).await?;
    let mut info = DomInfo {
        id: None,
        state: String::new(),
        autostart: false,
        uuid: String::new(),
    };
    for line in out.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "Id" => info.id = v.parse::<i64>().ok(),
                "State" => info.state = v.to_string(),
                "Autostart" => info.autostart = v == "enable",
                "UUID" => info.uuid = v.to_string(),
                _ => {}
            }
        }
    }
    Ok(info)
}

async fn dom_xml(name: &str) -> Result<String, String> {
    virsh(&["dumpxml", name]).await
}

/// VM の存在確認。見つからなければ 404 レスポンスを返す。
async fn require_dom(name: &str) -> Result<DomInfo, Response> {
    dom_info(name).await.map_err(|_| not_found_vm(name))
}

/// 一時 XML ファイルを介してコマンドを実行する
/// (Flask 版の NamedTemporaryFile + subprocess 相当)。
async fn run_with_xml_file(
    cmd: &str,
    pre_args: &[&str],
    xml: &str,
    post_args: &[&str],
) -> crate::common::CmdOut {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "vmmanager-{}-{}.xml",
        std::process::id(),
        n
    ));
    if let Err(e) = std::fs::write(&tmp, xml) {
        return crate::common::CmdOut {
            code: -1,
            stdout: String::new(),
            stderr: e.to_string(),
        };
    }
    let tmp_str = tmp.to_string_lossy().to_string();
    let mut args: Vec<&str> = pre_args.to_vec();
    args.push(&tmp_str);
    args.extend_from_slice(post_args);
    let out = run_timeout(cmd, &args, 15_000).await;
    let _ = std::fs::remove_file(&tmp);
    out
}

/// sudo virsh attach-device / detach-device (Flask 版と同じ呼び出し形)。
async fn sudo_virsh_device(
    sub: &str,
    name: &str,
    xml: &str,
    flags: &[&str],
) -> Result<(), String> {
    let out = run_with_xml_file("sudo", &["virsh", sub, name, "--file"], xml, flags).await;
    if out.code == 0 {
        Ok(())
    } else {
        let msg = out.stderr.trim();
        Err(if msg.is_empty() {
            out.stdout.trim().to_string()
        } else {
            msg.to_string()
        })
    }
}

/// libvirt-qemu が親ディレクトリを辿れるよう o+x を補う (_ensure_qemu_traverse)。
fn ensure_qemu_traverse(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let abs = if FsPath::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    };
    let mut dir = match abs.parent() {
        Some(d) => d.to_path_buf(),
        None => return,
    };
    loop {
        match std::fs::metadata(&dir) {
            Ok(st) => {
                let mode = st.permissions().mode();
                if st.is_dir() && mode & 0o001 == 0 {
                    let _ = std::fs::set_permissions(
                        &dir,
                        std::fs::Permissions::from_mode(mode | 0o001),
                    );
                }
            }
            Err(_) => return,
        }
        match dir.parent() {
            Some(p) if p != dir => dir = p.to_path_buf(),
            _ => return,
        }
    }
}

/// ボリュームのパーミッション修正 (_fix_vol_perms)。
async fn fix_vol_perms(path: &str) {
    ensure_qemu_traverse(path);
    for owner in [
        "libvirt-qemu:kvm",
        "libvirt-qemu:libvirt",
        "qemu:kvm",
        "root:kvm",
    ] {
        let out = run_timeout("chown", &[owner, path], 10_000).await;
        if out.code == 0 {
            break;
        }
    }
    let _ = run_timeout("chmod", &["0644", path], 10_000).await;
}

/// Secure Boot 要求か (_want_secure_boot)。
fn want_secure_boot(config: &Value) -> bool {
    truthy(config.get("uefi")) && truthy(config.get("secure_boot"))
}

/// Secure Boot に非対応のマシンタイプならエラーメッセージ
/// (_secure_boot_machine_error)。
fn secure_boot_machine_error(machine: &str) -> Option<String> {
    if !machine.is_empty() && machine.contains("q35") {
        None
    } else {
        Some(
            "Secure BootにはQ35マシンタイプが必要です（例: pc-q35-11.1）。マシンタイプをQ35系に変更してください"
                .to_string(),
        )
    }
}

/// AppArmor が実際に有効なホストか (_has_apparmor)。
fn has_apparmor() -> bool {
    if let Ok(lsm) = std::fs::read_to_string("/sys/kernel/security/lsm") {
        if !lsm.to_lowercase().contains("apparmor") {
            return false;
        }
    }
    FsPath::new("/sys/kernel/security/apparmor").is_dir()
}

// ---- XML 文字列の部分編集 (roxmltree の range を使った切り貼り) ----

fn remove_ranges(xml: &str, mut ranges: Vec<Range<usize>>) -> String {
    ranges.sort_by_key(|r| std::cmp::Reverse(r.start));
    let mut out = xml.to_string();
    for r in ranges {
        if r.end <= out.len() {
            out.replace_range(r, "");
        }
    }
    out
}

/// 親要素の閉じタグ直前に断片を挿入する (自己終了タグにも対応)。
fn insert_before_close(xml: &str, parent_range: Range<usize>, parent_tag: &str, snippet: &str) -> String {
    let segment = &xml[parent_range.clone()];
    if segment.trim_end().ends_with("/>") {
        if let Some(pos) = xml[..parent_range.end].rfind("/>") {
            return format!(
                "{}>{}</{}>{}",
                &xml[..pos],
                snippet,
                parent_tag,
                &xml[pos + 2..]
            );
        }
    }
    let close = format!("</{}>", parent_tag);
    if let Some(pos) = xml[..parent_range.end].rfind(&close) {
        let mut out = String::with_capacity(xml.len() + snippet.len());
        out.push_str(&xml[..pos]);
        out.push_str(snippet);
        out.push_str(&xml[pos..]);
        return out;
    }
    xml.to_string()
}

/// ホスト未対応の seclabel (apparmor) を除去する
/// (_strip_unsupported_seclabels)。
fn strip_unsupported_seclabels(xml: &str) -> String {
    if has_apparmor() {
        return xml.to_string();
    }
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(_) => return xml.to_string(),
    };
    let ranges: Vec<Range<usize>> = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name("seclabel")
                && attr(*n, "model").to_lowercase() == "apparmor"
        })
        .map(|n| n.range())
        .collect();
    if ranges.is_empty() {
        xml.to_string()
    } else {
        remove_ranges(xml, ranges)
    }
}

/// 旧形式 Secure Boot 定義の修復 (_repair_secure_boot_xml)。
/// 修正が発生した場合のみ修復後 XML を返す。
fn repair_secure_boot_xml(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let os_el = child(root, "os")?;
    let machine = child(os_el, "type")
        .map(|t| attr(t, "machine"))
        .unwrap_or_default();
    if !machine.is_empty() && !machine.contains("q35") {
        return None;
    }
    let mut changed = false;
    let mut out = xml.to_string();

    // enrolled-keys=yes の feature を除去
    if let Some(fw) = child(os_el, "firmware") {
        let ranges: Vec<Range<usize>> = fw
            .children()
            .filter(|n| {
                n.has_tag_name("feature")
                    && attr(*n, "name").to_lowercase() == "enrolled-keys"
                    && attr(*n, "enabled").to_lowercase() == "yes"
            })
            .map(|n| n.range())
            .collect();
        if !ranges.is_empty() {
            out = remove_ranges(&out, ranges);
            changed = true;
        }
    }

    // <features><smm state='on'/></features> を保証する
    let doc2 = roxmltree::Document::parse(&out).ok()?;
    let root2 = doc2.root_element();
    match child(root2, "features") {
        None => {
            let range = root2.range();
            out = insert_before_close(&out, range, "domain", "<features><smm state='on'/></features>");
            changed = true;
        }
        Some(features) => match child(features, "smm") {
            None => {
                let range = features.range();
                out = insert_before_close(&out, range, "features", "<smm state='on'/>");
                changed = true;
            }
            Some(smm) => {
                if attr(smm, "state").to_lowercase() != "on" {
                    // 他の属性は保持して state だけ差し替える
                    let mut tag = String::from("<smm state='on'");
                    for a in smm.attributes() {
                        if a.name() != "state" {
                            tag.push_str(&format!(" {}='{}'", a.name(), xml_escape(a.value())));
                        }
                    }
                    tag.push_str("/>");
                    let range = smm.range();
                    out.replace_range(range, &tag);
                    changed = true;
                }
            }
        },
    }
    if changed {
        Some(out)
    } else {
        None
    }
}

// ============================================================
// VM 一覧・詳細
// ============================================================

/// メモリ量要素 (unit 属性付き) を KiB に換算する。
fn memory_kib(el: Option<roxmltree::Node>) -> i64 {
    let el = match el {
        Some(e) => e,
        None => return 0,
    };
    let value: f64 = el
        .text()
        .unwrap_or("0")
        .trim()
        .parse()
        .unwrap_or(0.0);
    let unit = attr(el, "unit");
    let kib = match unit.as_str() {
        "bytes" | "byte" | "B" => value / 1024.0,
        "KB" => value * 1000.0 / 1024.0,
        "MB" => value * 1000.0 * 1000.0 / 1024.0,
        "GB" => value * 1e9 / 1024.0,
        "TB" => value * 1e12 / 1024.0,
        "MiB" => value * 1024.0,
        "GiB" => value * 1024.0 * 1024.0,
        "TiB" => value * 1024.0 * 1024.0 * 1024.0,
        _ => value, // KiB (既定)
    };
    kib as i64
}

/// _vm_info 相当。vcpus / memory_mb は dumpxml の現在値から取る
/// (dom.info() の nrVirtCpu / memory に対応)。
fn vm_info_value(name: &str, info: &DomInfo, xml: &str) -> Value {
    let (mut vcpus, mut memory_mb) = (0i64, 0i64);
    let (mut domain_type, mut machine) = (String::new(), String::new());
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let root = doc.root_element();
        domain_type = attr(root, "type");
        if let Some(os_el) = child(root, "os") {
            if let Some(type_el) = child(os_el, "type") {
                machine = attr(type_el, "machine");
            }
        }
        if let Some(vcpu_el) = child(root, "vcpu") {
            let current = attr(vcpu_el, "current");
            vcpus = if !current.is_empty() {
                current.parse().unwrap_or(0)
            } else {
                vcpu_el.text().unwrap_or("0").trim().parse().unwrap_or(0)
            };
        }
        let mem_el = child(root, "currentMemory").or_else(|| child(root, "memory"));
        memory_mb = memory_kib(mem_el) / 1024;
    }
    json!({
        "id": info.id,
        "name": name,
        "state": if info.is_active() { "running" } else { "stopped" },
        "vcpus": vcpus,
        "memory_mb": memory_mb,
        "domain_type": domain_type,
        "machine": machine,
    })
}

/// 全 VM の _vm_info 配列 (name の小文字順)。common::sidebar_vms が使う。
pub async fn list_vms() -> Result<Vec<Value>, String> {
    let out = virsh(&["list", "--all", "--name"]).await?;
    let mut vms = Vec::new();
    for name in out.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        // 一覧取得後に消えた VM は読み飛ばす
        let info = match dom_info(name).await {
            Ok(i) => i,
            Err(_) => continue,
        };
        let xml = dom_xml(name).await.unwrap_or_default();
        vms.push(vm_info_value(name, &info, &xml));
    }
    vms.sort_by_key(|v| {
        v.get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_lowercase()
    });
    Ok(vms)
}

async fn index(State(state): State<AppState>) -> Response {
    match list_vms().await {
        Ok(vms) => render(&state.cfg, "index.html", json!({ "vms": vms })).await,
        Err(_) => {
            flash(
                "libvirtへの接続に失敗しました。libvirtdの状態を確認してください",
                "error",
            );
            render(&state.cfg, "index.html", json!({ "vms": [] })).await
        }
    }
}

/// _machine_types 相当。virsh capabilities から Q35 / i440fx の
/// pc-* マシンタイプを新しい順に並べる。
async fn machine_types() -> Vec<Value> {
    let caps = match virsh(&["capabilities"]).await {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let doc = match roxmltree::Document::parse(&caps) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut machines: HashSet<String> = HashSet::new();
    for guest in doc.root_element().children().filter(|n| n.has_tag_name("guest")) {
        let arch = match child(guest, "arch") {
            Some(a) => a,
            None => continue,
        };
        if !matches!(attr(arch, "name").as_str(), "x86_64" | "i686") {
            continue;
        }
        for m in arch.children().filter(|n| n.has_tag_name("machine")) {
            let name = m.text().unwrap_or("").trim().to_string();
            if name.is_empty() || attr(m, "deprecated") == "yes" {
                continue;
            }
            let parts: Vec<&str> = name.split('-').collect();
            if parts.len() == 3 && parts[0] == "pc" && matches!(parts[1], "q35" | "i440fx") {
                let ver: Vec<&str> = parts[2].split('.').collect();
                if ver.len() == 2 && ver.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) {
                    machines.insert(name);
                }
            }
        }
    }
    let mut sorted: Vec<String> = machines.into_iter().collect();
    sorted.sort_by_key(|m| {
        let fam = if m.contains("q35") { 0 } else { 1 };
        let ver = m.rsplit('-').next().unwrap_or("0.0");
        let mut it = ver.split('.');
        let major: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (fam, -major, -minor)
    });
    sorted
        .into_iter()
        .map(|m| {
            let label = if m.contains("q35") {
                format!("{} (Q35)", m)
            } else {
                m.clone()
            };
            json!({ "name": m, "label": label })
        })
        .collect()
}

/// 稼働中ネットワーク一覧 (libvirt の listNetworks は稼働中のみ)。
async fn active_networks() -> Vec<Value> {
    match virsh(&["net-list", "--name"]).await {
        Ok(out) => out
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(|name| json!({ "name": name, "active": true }))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// vfio-pci ドライバにバインドされたホストデバイス一覧。
/// detailed=true のとき domain/bus/slot/function も含める (vm_detail 用)。
async fn vfio_hostdevs(detailed: bool) -> Vec<Value> {
    let mut result = Vec::new();
    let names = match virsh(&["nodedev-list", "--cap", "pci"]).await {
        Ok(out) => out,
        Err(_) => return result,
    };
    for nd_name in names.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        let nd_xml = match virsh(&["nodedev-dumpxml", nd_name]).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let doc = match roxmltree::Document::parse(&nd_xml) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let root = doc.root_element();
        let is_vfio = child(root, "driver")
            .map(|d| attr(d, "name") == "vfio-pci")
            .unwrap_or(false);
        if !is_vfio {
            continue;
        }
        let cap = child(root, "capability");
        let cap_child_attr = |tag: &str| -> String {
            cap.and_then(|c| child(c, tag))
                .map(|e| attr(e, "id"))
                .unwrap_or_default()
        };
        let cap_child_text = |tag: &str, default: &str| -> String {
            cap.and_then(|c| child(c, tag))
                .and_then(|e| e.text())
                .map(|t| t.trim().to_string())
                .unwrap_or_else(|| default.to_string())
        };
        let mut entry = json!({
            "name": nd_name,
            "vendor_id": cap_child_attr("vendor"),
            "product_id": cap_child_attr("product"),
            "description": cap.map(|c| attr(c, "id")).unwrap_or_else(|| nd_name.to_string()),
        });
        if detailed {
            entry["domain"] = json!(cap_child_text("domain", "0x0000"));
            entry["bus"] = json!(cap_child_text("bus", ""));
            entry["slot"] = json!(cap_child_text("slot", ""));
            entry["function"] = json!(cap_child_text("function", ""));
        }
        result.push(entry);
    }
    result
}

/// ホスト情報 (conn.getInfo 相当): max_vcpus / max_memory_mb。
async fn host_info() -> Value {
    let out = match virsh(&["nodeinfo"]).await {
        Ok(o) => o,
        Err(_) => return json!({}),
    };
    let mut info = json!({});
    for line in out.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "CPU(s)" => {
                    if let Ok(n) = v.parse::<i64>() {
                        info["max_vcpus"] = json!(n);
                    }
                }
                "Memory size" => {
                    // 例: "16777216 KiB"
                    let mut parts = v.split_whitespace();
                    if let Some(num) = parts.next().and_then(|s| s.parse::<f64>().ok()) {
                        let unit = parts.next().unwrap_or("KiB");
                        let mb = match unit {
                            "KiB" => num / 1024.0,
                            "MiB" => num,
                            "GiB" => num * 1024.0,
                            "bytes" => num / 1024.0 / 1024.0,
                            _ => num / 1024.0,
                        };
                        info["max_memory_mb"] = json!(mb as i64);
                    }
                }
                _ => {}
            }
        }
    }
    info
}

/// _parse_devices 相当。
fn parse_devices(xml: &str) -> Value {
    let mut disks = Vec::new();
    let mut graphics = Vec::new();
    let mut networks = Vec::new();
    let mut hostdevs = Vec::new();
    let mut usb_hostdevs = Vec::new();
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(_) => {
            return json!({
                "disks": disks, "graphics": graphics,
                "networks": networks, "hostdevs": hostdevs,
            })
        }
    };
    let root = doc.root_element();

    for disk in find_all_descendants(root, "disk") {
        if disk == root {
            continue;
        }
        let target = child(disk, "target");
        let source = child(disk, "source");
        let driver = child(disk, "driver");
        disks.push(json!({
            "type": attr(disk, "type"),
            "device": ({
                let d = attr(disk, "device");
                if d.is_empty() { "disk".to_string() } else { d }
            }),
            "target_dev": target.map(|t| attr(t, "dev")).unwrap_or_default(),
            "target_bus": target.map(|t| attr(t, "bus")).unwrap_or_default(),
            "source_file": source.map(|s| attr(s, "file")).unwrap_or_default(),
            "source_dev": source.map(|s| attr(s, "dev")).unwrap_or_default(),
            "source_protocol": source.map(|s| attr(s, "protocol")).unwrap_or_default(),
            "source_name": source.map(|s| attr(s, "name")).unwrap_or_default(),
            "driver_type": driver.map(|d| attr(d, "type")).unwrap_or_default(),
        }));
    }

    for g in find_all_descendants(root, "graphics") {
        let mut entry = json!({
            "type": attr(g, "type"),
            "port": attr(g, "port"),
            "tlsPort": attr(g, "tlsPort"),
            "autoport": attr(g, "autoport"),
            "listen": attr(g, "listen"),
            "keymap": attr(g, "keymap"),
        });
        if let Some(listen_el) = child(g, "listen") {
            entry["listen_type"] = json!(attr(listen_el, "type"));
            entry["listen_address"] = json!(attr(listen_el, "address"));
        }
        graphics.push(entry);
    }

    for iface in find_all_descendants(root, "interface") {
        let mac = child(iface, "mac");
        let source = child(iface, "source");
        let model = child(iface, "model");
        let source_network = source
            .map(|s| {
                let n = attr(s, "network");
                if n.is_empty() { attr(s, "bridge") } else { n }
            })
            .unwrap_or_default();
        networks.push(json!({
            "type": attr(iface, "type"),
            "mac": mac.map(|m| attr(m, "address")).unwrap_or_default(),
            "source_network": source_network,
            "model": model.map(|m| attr(m, "type")).unwrap_or_default(),
        }));
    }

    for hostdev in find_all_descendants(root, "hostdev") {
        let mut entry = json!({
            "type": attr(hostdev, "type"),
            "mode": attr(hostdev, "mode"),
        });
        if let Some(address) = child(hostdev, "source").and_then(|s| child(s, "address")) {
            entry["domain"] = json!(attr(address, "domain"));
            entry["bus"] = json!(attr(address, "bus"));
            entry["slot"] = json!(attr(address, "slot"));
            entry["function"] = json!(attr(address, "function"));
        }
        hostdevs.push(entry);
    }

    for hostdev in find_all_descendants(root, "hostdev") {
        if attr(hostdev, "type") == "usb" {
            let source = child(hostdev, "source");
            usb_hostdevs.push(json!({
                "vendor_id": source.and_then(|s| child(s, "vendor")).map(|v| attr(v, "id")).unwrap_or_default(),
                "product_id": source.and_then(|s| child(s, "product")).map(|p| attr(p, "id")).unwrap_or_default(),
            }));
        }
    }

    let mut devices = json!({
        "disks": disks,
        "graphics": graphics,
        "networks": networks,
        "hostdevs": hostdevs,
    });
    if !usb_hostdevs.is_empty() {
        devices["usb_hostdevs"] = json!(usb_hostdevs);
    }
    devices
}

async fn vm_detail(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    let info = match dom_info(&name).await {
        Ok(i) => i,
        Err(_) => {
            flash(&format!("VM '{}' が見つかりません", name), "error");
            return Redirect::to("/").into_response();
        }
    };
    let xml = dom_xml(&name).await.unwrap_or_default();
    let devices = parse_devices(&xml);
    let is_active = info.is_active();

    // XML から vm_config / os_info を組み立てる
    let mut os_info = json!({ "domain_type": "", "arch": "", "machine": "" });
    let mut vm_config = json!({
        "uefi": false,
        "secure_boot": false,
        "tpm_enabled": false,
        "video_model": crate::xmlbuild::video_model_from_xml(&xml),
        "monitor_resolution": "",
        "vnc_enabled": false,
        "vnc_port": "-1",
        "vnc_listen": "127.0.0.1",
        "vnc_keymap": "en-us",
        "spice_enabled": false,
        "spice_port": "-1",
        "spice_listen": "127.0.0.1",
        "sound_enabled": false,
        "channel_spice": false,
        "usb_tablet": false,
        "usb_redirector_1": false,
        "usb_redirector_2": false,
        "hyperv_enabled": false,
        "clock_tuning": false,
        "cpu_pinning": false,
        "cpu_pinning_set": "",
        "autostart": info.autostart,
        "secure_boot_enrolled": Value::Null,
    });
    if let Some((w, h)) = crate::xmlbuild::monitor_resolution_from_xml(&xml) {
        vm_config["monitor_resolution"] = json!(format!("{}x{}", w, h));
    }
    if let Ok(doc) = roxmltree::Document::parse(&xml) {
        let root = doc.root_element();
        let os_el = child(root, "os");
        let type_el = os_el.and_then(|o| child(o, "type"));
        let loader_el = os_el.and_then(|o| child(o, "loader"));
        os_info = json!({
            "domain_type": attr(root, "type"),
            "arch": type_el.map(|t| attr(t, "arch")).unwrap_or_default(),
            "machine": type_el.map(|t| attr(t, "machine")).unwrap_or_default(),
        });
        vm_config["uefi"] = json!(loader_el.is_some());
        vm_config["tpm_enabled"] = json!(find_descendant(root, "tpm").is_some());
        vm_config["sound_enabled"] = json!(find_descendant(root, "sound").is_some());
        vm_config["channel_spice"] = json!(find_all_descendants(root, "channel")
            .iter()
            .any(|c| matches!(attr(*c, "type").as_str(), "spicevmc" | "qemu-vdagent")));
        vm_config["usb_tablet"] = json!(find_all_descendants(root, "input")
            .iter()
            .any(|i| attr(*i, "type") == "tablet"));
        vm_config["hyperv_enabled"] = json!(child(root, "features")
            .and_then(|f| child(f, "hyperv"))
            .is_some());
        vm_config["clock_tuning"] = json!(child(root, "clock")
            .map(|c| {
                c.children().any(|t| {
                    t.has_tag_name("timer") && attr(t, "name") == "hypervclock"
                })
            })
            .unwrap_or(false));
        let vcpupin = child(root, "cputune").and_then(|c| child(c, "vcpupin"));
        vm_config["cpu_pinning"] = json!(vcpupin.is_some());
        if let Some(pin) = vcpupin {
            vm_config["cpu_pinning_set"] = json!(attr(pin, "cpuset"));
        }
        // Secure Boot 判定 (firmware/feature 形式と旧 loader secure 形式)
        let mut secure_boot = false;
        if let Some(firmware) = find_descendant(root, "firmware") {
            for feat in firmware.children().filter(|n| n.has_tag_name("feature")) {
                if attr(feat, "name") == "secure-boot" && attr(feat, "enabled") == "yes" {
                    secure_boot = true;
                    break;
                }
            }
        }
        if !secure_boot {
            if let Some(loader) = loader_el {
                if attr(loader, "secure").to_lowercase() == "yes" {
                    secure_boot = true;
                }
            }
        }
        vm_config["secure_boot"] = json!(secure_boot);
        if secure_boot {
            let nvram_path = find_descendant(root, "nvram")
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_string();
            vm_config["secure_boot_enrolled"] =
                json!(!nvram_path.is_empty() && crate::xmlbuild::sb_nvram_enrolled(&nvram_path));
        }
        let redir_count = find_all_descendants(root, "redirdev")
            .iter()
            .filter(|r| attr(**r, "type") == "spicevmc")
            .count();
        vm_config["usb_redirector_1"] = json!(redir_count >= 1);
        vm_config["usb_redirector_2"] = json!(redir_count >= 2);
    }
    if let Some(graphics) = devices.get("graphics").and_then(|g| g.as_array()) {
        for g in graphics {
            let gtype = g.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let port = g.get("port").cloned().unwrap_or_else(|| json!("-1"));
            let listen = g
                .get("listen_address")
                .or_else(|| g.get("listen"))
                .cloned()
                .unwrap_or_else(|| json!("127.0.0.1"));
            if gtype == "vnc" {
                vm_config["vnc_enabled"] = json!(true);
                vm_config["vnc_port"] = port;
                vm_config["vnc_listen"] = listen;
                let keymap = g.get("keymap").and_then(|v| v.as_str()).unwrap_or("");
                vm_config["vnc_keymap"] =
                    json!(if keymap.is_empty() { "en-us" } else { keymap });
            } else if gtype == "spice" {
                vm_config["spice_enabled"] = json!(true);
                vm_config["spice_port"] = port;
                vm_config["spice_listen"] = listen;
            }
        }
    }

    let vfio = vfio_hostdevs(true).await;
    let networks = active_networks().await;
    let host = host_info().await;
    let machines = machine_types().await;
    let vm_summary = vm_info_value(&name, &info, &xml);

    // 単一GPUパススルー関連 (gpu.rs)
    let sg_state = crate::gpu::single_gpu_load_state();
    let sg_gpus = crate::gpu::get_host_gpus().await;
    let sg_host = crate::gpu::single_gpu_check_host();
    let mut sg_status = crate::gpu::single_gpu_vm_status(&name, &xml, &sg_state);
    if sg_status.is_null() {
        let enabled = truthy(sg_state.get("enabled"))
            && sg_state.get("vm").and_then(|v| v.as_str()) == Some(name.as_str());
        sg_status = json!({ "enabled": enabled });
    }

    render(
        &state.cfg,
        "vm_detail.html",
        json!({
            "vm": vm_summary,
            "machine_types": machines,
            "xml": xml,
            "devices": devices,
            "os_info": os_info,
            "vm_config": vm_config,
            "networks": networks,
            "is_active": is_active,
            "vfio_hostdevs": vfio,
            "host_info": host,
            "single_gpu_status": sg_status,
            "host_gpus": sg_gpus,
            "single_gpu_host": sg_host,
        }),
    )
    .await
}

/// _get_usb_devices 相当 (lsusb の解析)。
async fn get_usb_devices() -> Vec<Value> {
    let mut devices = Vec::new();
    let out = run_timeout("lsusb", &[], 5_000).await;
    if out.code != 0 {
        return devices;
    }
    for line in out.stdout.trim().lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }
        let id_str = parts[5];
        let (vendor_id, product_id) = match id_str.split_once(':') {
            Some((v, p)) => (v, p),
            None => continue,
        };
        let dev_name = parts[6..].join(" ");
        let bus = parts[1];
        let dev = parts[3].trim_end_matches(':');
        devices.push(json!({
            "vendor_id": vendor_id,
            "product_id": product_id,
            "name": dev_name,
            "bus": bus,
            "device": dev,
            "label": format!("{} - {} (Bus {}, Dev {})", id_str, dev_name, bus, dev),
        }));
    }
    devices
}

async fn api_usb_devices() -> Response {
    json_ok(json!(get_usb_devices().await))
}

// ============================================================
// VM 編集・自動起動
// ============================================================

async fn vm_edit(
    State(_state): State<AppState>,
    Path(name): Path<String>,
    method: Method,
    body: Bytes,
) -> Response {
    if method == Method::GET {
        return Redirect::to(&format!("/vm/{}", url_encode_segment(&name))).into_response();
    }
    let mut config = match parse_json_object(&body) {
        Some(c) => c,
        None => {
            return json_err(StatusCode::BAD_REQUEST, "JSONボディが必要です");
        }
    };
    config["name"] = json!(name);

    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    if info.is_active() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "VMを停止してから編集してください",
        );
    }
    config["uuid"] = json!(info.uuid);

    if want_secure_boot(&config) {
        if let Some(err) = secure_boot_machine_error(&v_str(&config, "machine")) {
            return json_err(StatusCode::BAD_REQUEST, err);
        }
    }

    // 既存の NIC の MAC を引き継ぐ (クライアントから送られなかった場合の保険)
    if !truthy(config.get("net_mac")) {
        if let Ok(xml) = dom_xml(&name).await {
            if let Ok(doc) = roxmltree::Document::parse(&xml) {
                let mac = find_all_descendants(doc.root_element(), "interface")
                    .first()
                    .and_then(|iface| child(*iface, "mac"))
                    .map(|m| attr(m, "address"))
                    .unwrap_or_default();
                if !mac.is_empty() {
                    config["net_mac"] = json!(mac);
                }
            }
        }
    }

    let new_xml = match crate::xmlbuild::build_edit_xml_result(&config) {
        Ok(xml) => xml,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e),
    };

    if want_secure_boot(&config) {
        // define 前に Secure Boot 鍵登録を実施し、失敗時は旧定義を残す
        if let Err(e) = crate::xmlbuild::ensure_sb_nvram(&name) {
            return json_err(StatusCode::BAD_REQUEST, e);
        }
    }
    match crate::xmlbuild::define_xml(&new_xml).await {
        Ok(()) => json_ok(json!({ "success": true })),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e),
    }
}

async fn vm_autostart(Path(name): Path<String>, body: Bytes) -> Response {
    if let Err(resp) = require_dom(&name).await {
        return resp;
    }
    let payload = parse_json_or_empty(&body);
    let enabled = truthy(payload.get("enabled"));
    let args: Vec<&str> = if enabled {
        vec!["autostart", &name]
    } else {
        vec!["autostart", &name, "--disable"]
    };
    match virsh(&args).await {
        Ok(_) => json_ok(json!({ "success": true, "autostart": enabled })),
        Err(e) => json_err(
            StatusCode::BAD_REQUEST,
            format!("自動起動設定の変更に失敗しました: {}", e),
        ),
    }
}

// ============================================================
// VM 操作 (vm_action) — 全アクション移植
// ============================================================

/// 停止中 VM の XML へ hostdev 断片を挿入して define する。
async fn define_with_inserted_hostdev(name: &str, xml: &str, snippet: &str) -> Result<(), String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let devices = find_descendant(doc.root_element(), "devices")
        .ok_or_else(|| "devices要素が見つかりません".to_string())?;
    let new_xml = insert_before_close(xml, devices.range(), "devices", snippet);
    crate::xmlbuild::define_xml(&new_xml).await
}

/// 単純な virsh コマンドを success / error の JSON 値に変換する。
async fn simple_virsh(args: &[&str]) -> Value {
    match virsh(args).await {
        Ok(_) => json!({ "success": true }),
        Err(e) => err_value(e),
    }
}

async fn vm_action(State(state): State<AppState>, Path(name): Path<String>, body: Bytes) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    let payload = parse_json_or_empty(&body);
    let action = payload
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_active = info.is_active();
    // 操作対象の現行 XML (必要なアクションで使う)
    let xml = dom_xml(&name).await.unwrap_or_default();

    let result: Value = match action.as_str() {
        "start" => {
            crate::xmlbuild::fix_domain_disk_perms(&xml);
            match virsh(&["start", &name]).await {
                Ok(_) => json!({ "success": true }),
                Err(e) => {
                    let lower = e.to_lowercase();
                    if lower.contains("apparmor") {
                        // AppArmor 未対応ホスト向け自動修復
                        let fixed = strip_unsupported_seclabels(&xml);
                        match crate::xmlbuild::define_xml(&fixed).await {
                            Ok(()) => simple_virsh(&["start", &name]).await,
                            Err(de) => err_value(de),
                        }
                    } else if lower.contains("firmware") || lower.contains("smm") {
                        // 旧形式 Secure Boot 定義の自動修復
                        match repair_secure_boot_xml(&xml) {
                            Some(fixed) => match crate::xmlbuild::define_xml(&fixed).await {
                                Ok(()) => simple_virsh(&["start", &name]).await,
                                Err(de) => err_value(de),
                            },
                            None => err_value(e),
                        }
                    } else if e.contains("VFIO PCI device assignment is not supported") {
                        let sg_state = crate::gpu::single_gpu_load_state();
                        let mut hint = String::new();
                        if truthy(sg_state.get("enabled"))
                            && sg_state.get("vm").and_then(|v| v.as_str()) == Some(name.as_str())
                        {
                            hint = format!(
                                " 単一GPU強制パススルーが有効なVMです。ホストのIOMMU/VFIO未対応 (GPU={}) が原因のため、VM詳細の「単一GPU強制パススルー → 無効化」で hostdev を外すと起動できるようになります。",
                                v_str(&sg_state, "pci_address")
                            );
                        }
                        return json_err(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "ホストがVFIO PCI割当に未対応のため起動できません。BIOS/UEFI で VT-d (Intel) / AMD-Vi (AMD) が有効か、/sys/kernel/iommu_groups が空でないか確認してください。Intel内蔵GPU (00:02.0 等) は vfio-pci にバインド不可の機種があります (dmesg: 'probe ... failed with error -22')。{}",
                                hint
                            ),
                        );
                    } else {
                        err_value(e)
                    }
                }
            }
        }
        "stop" => simple_virsh(&["shutdown", &name]).await,
        "destroy" => simple_virsh(&["destroy", &name]).await,
        "undefine" => {
            if is_active {
                return json_err(StatusCode::BAD_REQUEST, "先にVMを停止してください");
            }
            // スナップショットが残っていると undefine できないため先に削除する
            if let Ok(snaps) = virsh(&["snapshot-list", &name, "--name"]).await {
                for snap in snaps.lines().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                    if virsh(&["snapshot-delete", &name, snap]).await.is_err() {
                        let _ = virsh(&["snapshot-delete", &name, snap, "--metadata"]).await;
                    }
                }
            }
            let delete_disk = truthy(payload.get("delete_disk"));
            let delete_disks: Vec<String> = payload
                .get("delete_disks")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let mut disk_paths: Vec<String> = Vec::new();
            if delete_disk || !delete_disks.is_empty() {
                if let Ok(doc) = roxmltree::Document::parse(&xml) {
                    for disk in find_all_descendants(doc.root_element(), "disk") {
                        let device = attr(disk, "device");
                        if device == "cdrom" {
                            continue;
                        }
                        let source = match child(disk, "source") {
                            Some(s) => s,
                            None => continue,
                        };
                        let mut path = attr(source, "file");
                        if path.is_empty() {
                            path = attr(source, "dev");
                        }
                        if path.is_empty() {
                            let pool_name = attr(source, "pool");
                            let vol_name = attr(source, "volume");
                            if !pool_name.is_empty() && !vol_name.is_empty() {
                                if let Ok(p) =
                                    virsh(&["vol-path", "--pool", &pool_name, &vol_name]).await
                                {
                                    path = p.trim().to_string();
                                }
                            }
                        }
                        if !path.is_empty() {
                            disk_paths.push(path);
                        }
                    }
                }
                if !delete_disks.is_empty() {
                    disk_paths.retain(|dp| delete_disks.contains(dp));
                }
            }
            let out = run_timeout(
                "sudo",
                &["virsh", "undefine", &name, "--nvram", "--snapshots-metadata"],
                10_000,
            )
            .await;
            if out.code != 0 {
                if let Err(e) = virsh(&["undefine", &name, "--snapshots-metadata"]).await {
                    return json_err(StatusCode::BAD_REQUEST, e);
                }
            }
            for dp in &disk_paths {
                let _ = run_timeout("sudo", &["rm", "-f", dp], 10_000).await;
            }
            let nvram_path = format!("/var/lib/libvirt/qemu/nvram/{}_VARS.fd", name);
            let _ = run_timeout("sudo", &["rm", "-f", &nvram_path], 5_000).await;
            json!({ "success": true })
        }
        "suspend" => simple_virsh(&["suspend", &name]).await,
        "resume" => simple_virsh(&["resume", &name]).await,
        "pm_suspend" => {
            // ゲストOSをスタンバイ (ACPI S3) に入れる
            simple_virsh(&["dompmsuspend", &name, "--target", "mem", "--duration", "0"]).await
        }
        "pm_wakeup" => match virsh(&["dompmwakeup", &name]).await {
            Ok(_) => json!({ "success": true }),
            Err(_) => {
                // 左Shift (Linux keycode 42) で起こしにいく
                match virsh(&["send-key", &name, "--codeset", "linux", "42"]).await {
                    Ok(_) => json!({
                        "success": true,
                        "message": "ウェイクアップイベントは送れなかったため、キー送信で復帰を試みました",
                    }),
                    Err(e) => err_value(e),
                }
            }
        },
        "reboot" => simple_virsh(&["reboot", &name]).await,
        "autostart_on" => simple_virsh(&["autostart", &name]).await,
        "autostart_off" => simple_virsh(&["autostart", &name, "--disable"]).await,
        "usb_attach" => {
            let vendor_id = v_str(&payload, "vendor_id");
            let product_id = v_str(&payload, "product_id");
            if vendor_id.is_empty() || product_id.is_empty() {
                err_value("vendor_id と product_id が必要です")
            } else {
                let usb_xml = format!(
                    "<hostdev mode='subsystem' type='usb' managed='yes'>\n      <source>\n        <vendor id='0x{}'/>\n        <product id='0x{}'/>\n      </source>\n    </hostdev>",
                    xml_escape(&vendor_id),
                    xml_escape(&product_id)
                );
                if is_active {
                    match sudo_virsh_device("attach-device", &name, &usb_xml, &[]).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    }
                } else {
                    match define_with_inserted_hostdev(&name, &xml, &usb_xml).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    }
                }
            }
        }
        "usb_detach" => {
            let vendor_id = v_str(&payload, "vendor_id");
            let product_id = v_str(&payload, "product_id");
            if vendor_id.is_empty() || product_id.is_empty() {
                err_value("vendor_id と product_id が必要です")
            } else if is_active {
                let usb_xml = format!(
                    "<hostdev mode='subsystem' type='usb' managed='yes'>\n      <source>\n        <vendor id='0x{}'/>\n        <product id='0x{}'/>\n      </source>\n    </hostdev>",
                    xml_escape(&vendor_id),
                    xml_escape(&product_id)
                );
                match sudo_virsh_device("detach-device", &name, &usb_xml, &[]).await {
                    Ok(()) => json!({ "success": true }),
                    Err(e) => err_value(e),
                }
            } else {
                // 停止中は XML から該当 hostdev を除いて再定義する
                let removed = (|| -> Option<String> {
                    let doc = roxmltree::Document::parse(&xml).ok()?;
                    for hd in find_all_descendants(doc.root_element(), "hostdev") {
                        if attr(hd, "type") != "usb" {
                            continue;
                        }
                        let source = match child(hd, "source") {
                            Some(s) => s,
                            None => continue,
                        };
                        let vid = child(source, "vendor")
                            .map(|v| attr(v, "id").replace("0x", ""))
                            .unwrap_or_default();
                        let pid = child(source, "product")
                            .map(|p| attr(p, "id").replace("0x", ""))
                            .unwrap_or_default();
                        if vid == vendor_id && pid == product_id {
                            return Some(remove_ranges(&xml, vec![hd.range()]));
                        }
                    }
                    None
                })();
                match removed {
                    None => err_value(format!(
                        "USBデバイス 0x{}:0x{} が見つかりません",
                        vendor_id, product_id
                    )),
                    Some(new_xml) => match crate::xmlbuild::define_xml(&new_xml).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    },
                }
            }
        }
        "disk_attach" => {
            let disk_xml = v_str(&payload, "xml");
            if disk_xml.is_empty() {
                err_value("ディスクXMLが必要です")
            } else {
                crate::xmlbuild::fix_domain_disk_perms(&disk_xml);
                if disk_xml.contains("bus='scsi'") || disk_xml.contains("bus=\"scsi\"") {
                    let ctrl_xml =
                        "<controller type='scsi' index='0' model='virtio-scsi'/>";
                    let _ =
                        sudo_virsh_device("attach-device", &name, ctrl_xml, &["--persistent"])
                            .await;
                }
                let flags: &[&str] = if is_active {
                    &["--live", "--persistent"]
                } else {
                    &["--persistent"]
                };
                match sudo_virsh_device("attach-device", &name, &disk_xml, flags).await {
                    Ok(()) => json!({ "success": true }),
                    Err(e) => err_value(e),
                }
            }
        }
        "disk_create_and_attach" => {
            let mut disk_path = v_str(&payload, "disk_path");
            let disk_size = v_str(&payload, "disk_size");
            let disk_format = v_str_or(&payload, "disk_format", "qcow2");
            let target_dev = v_str_or(&payload, "target_dev", "vdb");
            let target_bus = v_str_or(&payload, "target_bus", "virtio");
            if disk_path.is_empty() || disk_size.is_empty() {
                err_value("パスと容量を指定してください")
            } else {
                if !disk_path.starts_with('/') {
                    let mut pool_path = state.cfg.vm_dir.clone();
                    if let Ok(p) = virsh(&["vol-path", "--pool", "default", &disk_path]).await {
                        if let Some(parent) = FsPath::new(p.trim()).parent() {
                            pool_path = parent.to_path_buf();
                        }
                    }
                    disk_path = pool_path.join(&disk_path).to_string_lossy().to_string();
                }
                let size_str = if disk_size.ends_with(['G', 'M', 'K']) {
                    disk_size.clone()
                } else {
                    format!("{}G", disk_size)
                };
                let out = run_timeout(
                    "qemu-img",
                    &["create", "-f", &disk_format, &disk_path, &size_str],
                    30_000,
                )
                .await;
                if out.code != 0 {
                    err_value(format!("ディスク作成失敗: {}", out.stderr.trim()))
                } else {
                    fix_vol_perms(&disk_path).await;
                    let disk_xml = format!(
                        "<disk type='file' device='disk'><driver name='qemu' type='{}'/><source file='{}'/><target dev='{}' bus='{}'/></disk>",
                        xml_escape(&disk_format),
                        xml_escape(&disk_path),
                        xml_escape(&target_dev),
                        xml_escape(&target_bus)
                    );
                    let flags: &[&str] = if is_active {
                        &["--live", "--persistent"]
                    } else {
                        &["--persistent"]
                    };
                    match sudo_virsh_device("attach-device", &name, &disk_xml, flags).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    }
                }
            }
        }
        "disk_detach" => {
            let target_dev = v_str(&payload, "target_dev");
            if target_dev.is_empty() {
                err_value("ターゲットデバイス名が必要です")
            } else {
                // 対象 disk 要素の範囲と断片を取り出す
                let found = (|| -> Option<(Range<usize>, String)> {
                    let doc = roxmltree::Document::parse(&xml).ok()?;
                    for disk in find_all_descendants(doc.root_element(), "disk") {
                        if let Some(target) = child(disk, "target") {
                            if attr(target, "dev") == target_dev {
                                let range = disk.range();
                                return Some((range.clone(), xml[range].to_string()));
                            }
                        }
                    }
                    None
                })();
                match found {
                    None => err_value(format!("デバイス '{}' が見つかりません", target_dev)),
                    Some((range, disk_xml)) => {
                        if is_active {
                            match sudo_virsh_device(
                                "detach-device",
                                &name,
                                &disk_xml,
                                &["--live", "--persistent"],
                            )
                            .await
                            {
                                Ok(()) => json!({ "success": true }),
                                Err(e) => err_value(e),
                            }
                        } else {
                            let new_xml = remove_ranges(&xml, vec![range]);
                            match crate::xmlbuild::define_xml(&new_xml).await {
                                Ok(()) => json!({ "success": true }),
                                Err(e) => err_value(e),
                            }
                        }
                    }
                }
            }
        }
        "hostdev_detach" => {
            let bus = v_str(&payload, "bus");
            let slot = v_str(&payload, "slot");
            let func = v_str(&payload, "function");
            if bus.is_empty() || slot.is_empty() || func.is_empty() {
                err_value("バス、スロット、ファンクションが必要です")
            } else {
                let removed = (|| -> Option<String> {
                    let doc = roxmltree::Document::parse(&xml).ok()?;
                    for hd in find_all_descendants(doc.root_element(), "hostdev") {
                        if attr(hd, "type") != "pci" {
                            continue;
                        }
                        let address = match child(hd, "source")
                            .and_then(|s| child(s, "address"))
                        {
                            Some(a) => a,
                            None => continue,
                        };
                        if attr(address, "bus") == bus
                            && attr(address, "slot") == slot
                            && attr(address, "function") == func
                        {
                            return Some(remove_ranges(&xml, vec![hd.range()]));
                        }
                    }
                    None
                })();
                match removed {
                    None => err_value("PCIデバイスが見つかりません"),
                    Some(new_xml) => match crate::xmlbuild::define_xml(&new_xml).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    },
                }
            }
        }
        "hostdev_attach" => {
            let bus = v_str(&payload, "bus");
            let slot = v_str(&payload, "slot");
            let func = v_str(&payload, "function");
            if bus.is_empty() || slot.is_empty() || func.is_empty() {
                err_value("バス、スロット、ファンクションが必要です")
            } else {
                let hostdev_xml = format!(
                    "<hostdev mode='subsystem' type='pci' managed='yes'>\n  <source>\n    <address domain='0x0000' bus='{}' slot='{}' function='{}'/>\n  </source>\n</hostdev>",
                    xml_escape(&bus),
                    xml_escape(&slot),
                    xml_escape(&func)
                );
                if is_active {
                    // Flask 版は conn.attachDevice (存在しない API) だったため
                    // 意図どおり virsh attach-device でライブ追加する
                    match sudo_virsh_device("attach-device", &name, &hostdev_xml, &[]).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    }
                } else {
                    match define_with_inserted_hostdev(&name, &xml, &hostdev_xml).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    }
                }
            }
        }
        "disk_update_source" => {
            let target_dev = v_str(&payload, "target_dev");
            let new_source = v_str(&payload, "new_source");
            if target_dev.is_empty() {
                err_value("ターゲットデバイス名が必要です")
            } else if is_active {
                let out = if !new_source.is_empty() {
                    run_timeout(
                        "sudo",
                        &[
                            "virsh", "change-media", &name, &target_dev, "--source",
                            &new_source, "--live", "--config",
                        ],
                        10_000,
                    )
                    .await
                } else {
                    run_timeout(
                        "sudo",
                        &[
                            "virsh", "change-media", &name, &target_dev, "--eject",
                            "--live", "--config",
                        ],
                        10_000,
                    )
                    .await
                };
                if out.code != 0 {
                    let msg = out.stderr.trim();
                    err_value(if msg.is_empty() {
                        out.stdout.trim().to_string()
                    } else {
                        msg.to_string()
                    })
                } else {
                    json!({ "success": true })
                }
            } else {
                match update_disk_source_xml(&xml, &target_dev, &new_source) {
                    None => err_value(format!("デバイス '{}' が見つかりません", target_dev)),
                    Some(new_xml) => match crate::xmlbuild::define_xml(&new_xml).await {
                        Ok(()) => json!({ "success": true }),
                        Err(e) => err_value(e),
                    },
                }
            }
        }
        "disk_resize" => {
            let target_dev = v_str(&payload, "target_dev");
            let new_size = v_str(&payload, "new_size");
            if target_dev.is_empty() || new_size.is_empty() {
                err_value("ターゲットデバイス名と新しいサイズが必要です")
            } else if is_active {
                err_value("VMを停止してからディスクを拡大してください")
            } else {
                let disk_path = (|| -> String {
                    if let Ok(doc) = roxmltree::Document::parse(&xml) {
                        for disk in find_all_descendants(doc.root_element(), "disk") {
                            if let Some(target) = child(disk, "target") {
                                if attr(target, "dev") == target_dev {
                                    return child(disk, "source")
                                        .map(|s| attr(s, "file"))
                                        .unwrap_or_default();
                                }
                            }
                        }
                    }
                    String::new()
                })();
                if disk_path.is_empty() {
                    err_value(format!(
                        "デバイス '{}' のパスが見つかりません",
                        target_dev
                    ))
                } else {
                    let info_out = run_timeout(
                        "qemu-img",
                        &["info", "--output=json", &disk_path],
                        10_000,
                    )
                    .await;
                    if info_out.code != 0 {
                        err_value(format!(
                            "ディスク情報の取得に失敗: {}",
                            info_out.stderr.trim()
                        ))
                    } else {
                        let old_size = serde_json::from_str::<Value>(&info_out.stdout)
                            .ok()
                            .and_then(|v| v.get("virtual-size").and_then(|s| s.as_i64()))
                            .unwrap_or(0);
                        let resize_out = run_timeout(
                            "qemu-img",
                            &["resize", &disk_path, &new_size],
                            30_000,
                        )
                        .await;
                        if resize_out.code != 0 {
                            err_value(format!("リサイズ失敗: {}", resize_out.stderr.trim()))
                        } else {
                            let new_info_out = run_timeout(
                                "qemu-img",
                                &["info", "--output=json", &disk_path],
                                10_000,
                            )
                            .await;
                            let new_size_val = if new_info_out.code == 0 {
                                serde_json::from_str::<Value>(&new_info_out.stdout)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("virtual-size").and_then(|s| s.as_i64())
                                    })
                                    .unwrap_or(0)
                            } else {
                                0
                            };
                            json!({
                                "success": true,
                                "old_size": old_size,
                                "new_size": new_size_val,
                            })
                        }
                    }
                }
            }
        }
        _ => {
            // Flask 版は action が無い場合 "不明なアクション: None" になる
            let shown = match payload.get("action") {
                None | Some(Value::Null) => "None".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
                Some(v) => v.to_string(),
            };
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("不明なアクション: {}", shown),
            );
        }
    };
    json_ok(result)
}

/// 停止中 VM の disk source file を差し替えた XML を返す。
/// 対象デバイスが無ければ None。
fn update_disk_source_xml(xml: &str, target_dev: &str, new_source: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    for disk in find_all_descendants(doc.root_element(), "disk") {
        let target = match child(disk, "target") {
            Some(t) => t,
            None => continue,
        };
        if attr(target, "dev") != target_dev {
            continue;
        }
        match child(disk, "source") {
            Some(source) => {
                if new_source.is_empty() {
                    return Some(remove_ranges(xml, vec![source.range()]));
                }
                // 既存属性を保持して file 属性だけ差し替える
                let range = source.range();
                let segment = &xml[range.clone()];
                let gt = segment.find('>')?;
                let self_closing = segment[..gt].trim_end().ends_with('/');
                let mut tag = String::from("<source");
                for a in source.attributes() {
                    if a.name() != "file" {
                        tag.push_str(&format!(" {}='{}'", a.name(), xml_escape(a.value())));
                    }
                }
                tag.push_str(&format!(" file='{}'", xml_escape(new_source)));
                tag.push_str(if self_closing { "/>" } else { ">" });
                let mut out = String::with_capacity(xml.len() + tag.len());
                out.push_str(&xml[..range.start]);
                out.push_str(&tag);
                out.push_str(&xml[range.start + gt + 1..]);
                return Some(out);
            }
            None => {
                if new_source.is_empty() {
                    return Some(xml.to_string());
                }
                let snippet = format!("<source file='{}'/>", xml_escape(new_source));
                return Some(insert_before_close(xml, disk.range(), "disk", &snippet));
            }
        }
    }
    None
}

// ============================================================
// VM 作成
// ============================================================

/// 稼働中ストレージプール名一覧 (libvirt の listStoragePools は稼働中のみ)。
async fn active_pool_names() -> Result<Vec<String>, String> {
    let out = virsh(&["pool-list", "--name"]).await?;
    Ok(out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// プール内のボリューム名一覧 (vol-list の表形式出力を解析)。
async fn pool_volume_names(pool: &str) -> Vec<String> {
    let out = match virsh(&["vol-list", "--pool", pool]).await {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let mut names = Vec::new();
    let mut past_separator = false;
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("---") {
            past_separator = true;
            continue;
        }
        if !past_separator || trimmed.is_empty() {
            continue;
        }
        if let Some(name) = trimmed.split_whitespace().next() {
            names.push(name.to_string());
        }
    }
    names
}

/// プール / ボリュームの capacity・allocation (バイト) を dumpxml から取る。
async fn pool_capacity_allocation(pool: &str) -> (i64, i64) {
    match virsh(&["pool-dumpxml", pool]).await {
        Ok(xml) => parse_capacity_allocation(&xml),
        Err(_) => (0, 0),
    }
}

async fn vol_capacity_allocation(pool: &str, vol: &str) -> (i64, i64) {
    match virsh(&["vol-dumpxml", "--pool", pool, vol]).await {
        Ok(xml) => parse_capacity_allocation(&xml),
        Err(_) => (0, 0),
    }
}

fn parse_capacity_allocation(xml: &str) -> (i64, i64) {
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(_) => return (0, 0),
    };
    let root = doc.root_element();
    let bytes_of = |tag: &str| -> i64 {
        match child(root, tag) {
            Some(el) => {
                let value: f64 = el.text().unwrap_or("0").trim().parse().unwrap_or(0.0);
                let unit = attr(el, "unit");
                let mult = match unit.as_str() {
                    "bytes" | "byte" | "B" | "" => 1.0,
                    "KB" => 1000.0,
                    "MB" => 1e6,
                    "GB" => 1e9,
                    "TB" => 1e12,
                    "KiB" => 1024.0,
                    "MiB" => 1024.0 * 1024.0,
                    "GiB" => 1024.0 * 1024.0 * 1024.0,
                    "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
                    _ => 1.0,
                };
                (value * mult) as i64
            }
            None => 0,
        }
    };
    (bytes_of("capacity"), bytes_of("allocation"))
}

/// プールの状態コード (pool.info()[0] 相当)。
async fn pool_state_code(pool: &str) -> i64 {
    let out = match virsh(&["pool-info", pool]).await {
        Ok(o) => o,
        Err(_) => return 0,
    };
    for line in out.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim() == "State" {
                return match v.trim() {
                    "inactive" => 0,
                    "building" => 1,
                    "running" => 2,
                    "degraded" => 3,
                    "inaccessible" => 4,
                    _ => 0,
                };
            }
        }
    }
    0
}

async fn vm_create(
    State(state): State<AppState>,
    method: Method,
    body: Bytes,
) -> Response {
    // Flask 版は POST でも先に一覧取得を行い、libvirt 接続失敗時は
    // テンプレートを返す。その構造を保つ。
    let pool_names = match active_pool_names().await {
        Ok(names) => names,
        Err(_) => {
            flash(
                "libvirtへの接続に失敗しました。libvirtdの状態を確認してください",
                "error",
            );
            return render(
                &state.cfg,
                "vm_create.html",
                json!({
                    "storage_pools": [],
                    "networks": [],
                    "hostdevs": [],
                    "usb_devices": [],
                    "machine_types": [],
                    "default_machine": DEFAULT_MACHINE_TYPE,
                }),
            )
            .await;
        }
    };
    let mut storage_pools = Vec::new();
    for pname in &pool_names {
        let _ = virsh(&["pool-refresh", pname]).await;
        storage_pools.push(json!({
            "name": pname,
            "active": true,
            "type": pool_state_code(pname).await,
        }));
    }
    let networks = active_networks().await;
    let hostdevs = vfio_hostdevs(false).await;
    let machines = machine_types().await;

    if method == Method::POST {
        let mut config = match parse_json_object(&body) {
            Some(c) => c,
            None => {
                return json_err(StatusCode::BAD_REQUEST, "JSONボディが必要です");
            }
        };

        let disk_size_gb = config.get("disk_size_gb").cloned().unwrap_or(json!(""));
        let disk_pool = v_str_or(&config, "disk_pool", "default");
        let vm_name = v_str(&config, "name").trim().to_string();
        let mut disk_path = String::new();
        let size_excluded = matches!(
            disk_size_gb.as_str(),
            Some("0") | Some("existing") | Some("")
        ) || disk_size_gb.is_null();
        if !size_excluded && !vm_name.is_empty() {
            // int(disk_size_gb) 相当。変換できない場合はボリューム作成を飛ばす。
            let size_gb: Option<u64> = match &disk_size_gb {
                Value::Number(n) => n.as_f64().and_then(|f| {
                    if f > 0.0 {
                        Some(f as u64)
                    } else {
                        None
                    }
                }),
                Value::String(s) => s.trim().parse::<i64>().ok().and_then(|i| {
                    if i > 0 {
                        Some(i as u64)
                    } else {
                        None
                    }
                }),
                _ => None,
            };
            if let Some(size_gb) = size_gb {
                // _create_volume は失敗時も空文字を返すだけなので、
                // Err の場合も disk_path 空で続行する。
                if let Ok(path) =
                    crate::xmlbuild::create_volume(&vm_name, &disk_pool, size_gb).await
                {
                    disk_path = path;
                }
            }
        }
        config["_disk_path"] = json!(disk_path);

        // 追加ディスク (file_create) の実ファイル作成
        if let Some(disks) = config.get_mut("disks").and_then(|d| d.as_array_mut()) {
            for dc in disks.iter_mut() {
                if dc.get("type").and_then(|v| v.as_str()) != Some("file_create") {
                    continue;
                }
                let mut fpath = v_str(dc, "disk_path");
                let fsize = v_str(dc, "disk_size");
                let ffmt = v_str_or(dc, "driver_type", "qcow2");
                if !fpath.is_empty() && !fsize.is_empty() {
                    if !fpath.starts_with('/') {
                        let mut pool_dir = state.cfg.vm_dir.clone();
                        if let Ok(p) =
                            virsh(&["vol-path", "--pool", "default", &fpath]).await
                        {
                            if let Some(parent) = FsPath::new(p.trim()).parent() {
                                pool_dir = parent.to_path_buf();
                            }
                        }
                        fpath = pool_dir.join(&fpath).to_string_lossy().to_string();
                    }
                    let size_str = if fsize.ends_with(['G', 'M', 'K']) {
                        fsize.clone()
                    } else {
                        format!("{}G", fsize)
                    };
                    let _ = run_timeout(
                        "qemu-img",
                        &["create", "-f", &ffmt, &fpath, &size_str],
                        30_000,
                    )
                    .await;
                    fix_vol_perms(&fpath).await;
                }
                dc["type"] = json!("file");
                dc["source_file"] = json!(fpath);
            }
        }

        let xml = match crate::xmlbuild::build_vm_xml_result(&config) {
            Ok(xml) => xml,
            Err(e) => return json_err(StatusCode::BAD_REQUEST, e),
        };

        if want_secure_boot(&config) {
            if let Err(e) = crate::xmlbuild::ensure_sb_nvram(&vm_name) {
                return json_err(StatusCode::BAD_REQUEST, e);
            }
        }
        if let Err(e) = crate::xmlbuild::define_xml(&xml).await {
            return json_err(StatusCode::BAD_REQUEST, e);
        }
        if truthy(config.get("autostart")) {
            if let Err(e) = virsh(&["autostart", &vm_name]).await {
                return json_err(StatusCode::BAD_REQUEST, e);
            }
        }
        return json_ok(json!({ "success": true, "name": vm_name }));
    }

    let usb_devices = get_usb_devices().await;
    render(
        &state.cfg,
        "vm_create.html",
        json!({
            "storage_pools": storage_pools,
            "networks": networks,
            "hostdevs": hostdevs,
            "usb_devices": usb_devices,
            "machine_types": machines,
            "default_machine": DEFAULT_MACHINE_TYPE,
        }),
    )
    .await
}

async fn vm_create_xml(body: Bytes) -> Response {
    let data = match parse_json_object(&body) {
        Some(d) => d,
        None => {
            return json_err(StatusCode::BAD_REQUEST, "JSONボディが必要です");
        }
    };
    let xml = v_str(&data, "xml").trim().to_string();
    if xml.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "XMLが空です");
    }

    // <name> と Secure Boot 要否を XML から判定する
    let (vm_name, want_sb) = match roxmltree::Document::parse(&xml) {
        Ok(doc) => {
            let root = doc.root_element();
            let name_text = child(root, "name")
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_string();
            if name_text.is_empty() {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "XMLに<name>タグが見つかりません",
                );
            }
            let os_el = child(root, "os");
            let loader_el = os_el.and_then(|o| child(o, "loader"));
            let firmware_el = os_el.and_then(|o| child(o, "firmware"));
            let mut want_sb = false;
            if loader_el.is_some() {
                want_sb = true;
                if let Some(fw) = firmware_el {
                    for feat in fw.children().filter(|n| n.has_tag_name("feature")) {
                        if attr(feat, "name").to_lowercase() == "secure-boot" {
                            want_sb = attr(feat, "enabled").to_lowercase() == "yes";
                            break;
                        }
                    }
                }
            }
            (name_text, want_sb)
        }
        Err(e) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("XMLのパースエラー: {}", e),
            );
        }
    };

    if want_sb {
        if let Err(e) = crate::xmlbuild::ensure_sb_nvram(&vm_name) {
            return json_err(StatusCode::BAD_REQUEST, e);
        }
    }
    match crate::xmlbuild::define_xml(&xml).await {
        Ok(()) => json_ok(json!({ "success": true, "name": vm_name })),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e),
    }
}

// ============================================================
// VM XML / ディスク一覧 / ブート順序
// ============================================================

async fn vm_xml(Path(name): Path<String>, method: Method, body: Bytes) -> Response {
    if let Err(resp) = require_dom(&name).await {
        return resp;
    }
    if method == Method::GET {
        let xml = dom_xml(&name).await.unwrap_or_default();
        json_ok(json!({ "xml": xml }))
    } else {
        let payload = parse_json_or_empty(&body);
        let new_xml = v_str(&payload, "xml");
        match crate::xmlbuild::define_xml(&new_xml).await {
            Ok(()) => json_ok(json!({ "success": true })),
            Err(e) => json_err(StatusCode::BAD_REQUEST, e),
        }
    }
}

/// XML 中の (cdrom 以外の) ディスクパス一覧。pool/volume 形式は解決する。
async fn disk_paths_from_xml(xml: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(_) => return paths,
    };
    for disk in find_all_descendants(doc.root_element(), "disk") {
        let device = attr(disk, "device");
        let device = if device.is_empty() { "disk" } else { &device };
        if device == "cdrom" {
            continue;
        }
        let source = match child(disk, "source") {
            Some(s) => s,
            None => continue,
        };
        let mut path = attr(source, "file");
        if path.is_empty() {
            path = attr(source, "dev");
        }
        if path.is_empty() {
            let pool_name = attr(source, "pool");
            let vol_name = attr(source, "volume");
            if !pool_name.is_empty() && !vol_name.is_empty() {
                match virsh(&["vol-path", "--pool", &pool_name, &vol_name]).await {
                    Ok(p) => path = p.trim().to_string(),
                    Err(_) => continue,
                }
            }
        }
        if !path.is_empty() {
            paths.push(path);
        }
    }
    paths
}

async fn vm_disks(Path(name): Path<String>) -> Response {
    if let Err(resp) = require_dom(&name).await {
        return resp;
    }
    let xml = dom_xml(&name).await.unwrap_or_default();
    let disks: Vec<Value> = disk_paths_from_xml(&xml)
        .await
        .into_iter()
        .map(|path| {
            let base = FsPath::new(&path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone());
            json!({ "path": path, "name": base })
        })
        .collect();
    json_ok(json!({ "disks": disks }))
}

async fn vm_bootorder(Path(name): Path<String>, method: Method, body: Bytes) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    if info.is_active() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "VMを停止してからブート順序を変更してください",
        );
    }
    let xml = dom_xml(&name).await.unwrap_or_default();
    if method == Method::GET {
        let mut boot_order = Vec::new();
        if let Ok(doc) = roxmltree::Document::parse(&xml) {
            if let Some(os_el) = child(doc.root_element(), "os") {
                let mut idx = 1;
                for boot in os_el.children().filter(|n| n.has_tag_name("boot")) {
                    let dev = attr(boot, "dev");
                    if !dev.is_empty() {
                        boot_order.push(json!({ "dev": dev, "order": idx }));
                        idx += 1;
                    }
                }
            }
        }
        json_ok(json!({ "boot_order": boot_order }))
    } else {
        let payload = parse_json_or_empty(&body);
        let boot_devs: Vec<String> = payload
            .get("boot_order")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(|bd| v_str(bd, "dev")).collect())
            .unwrap_or_default();
        // 既存の <boot> を除去してから新しい順序で <os> 末尾に追加する
        let stripped = (|| -> Option<String> {
            let doc = roxmltree::Document::parse(&xml).ok()?;
            let os_el = child(doc.root_element(), "os")?;
            let ranges: Vec<Range<usize>> = os_el
                .children()
                .filter(|n| n.has_tag_name("boot"))
                .map(|n| n.range())
                .collect();
            Some(remove_ranges(&xml, ranges))
        })();
        let stripped = match stripped {
            Some(s) => s,
            None => return json_err(StatusCode::BAD_REQUEST, "os要素が見つかりません"),
        };
        let new_xml = (|| -> Option<String> {
            let doc = roxmltree::Document::parse(&stripped).ok()?;
            let os_el = child(doc.root_element(), "os")?;
            let snippet: String = boot_devs
                .iter()
                .filter(|dev| !dev.is_empty())
                .map(|dev| format!("<boot dev='{}'/>", xml_escape(dev)))
                .collect();
            Some(insert_before_close(&stripped, os_el.range(), "os", &snippet))
        })();
        match new_xml {
            Some(new_xml) => match crate::xmlbuild::define_xml(&new_xml).await {
                Ok(()) => json_ok(json!({ "success": true })),
                Err(e) => json_err(StatusCode::BAD_REQUEST, e),
            },
            None => json_err(StatusCode::BAD_REQUEST, "os要素が見つかりません"),
        }
    }
}

// ============================================================
// ストレージ / ブロックデバイス / ISO
// ============================================================

async fn api_storage() -> Response {
    let mut pools = Vec::new();
    let pool_names = active_pool_names().await.unwrap_or_default();
    for pname in &pool_names {
        let _ = virsh(&["pool-refresh", pname]).await;
        let (capacity, allocation) = pool_capacity_allocation(pname).await;
        let mut volumes = Vec::new();
        for vol_name in pool_volume_names(pname).await {
            let (vcap, valloc) = vol_capacity_allocation(pname, &vol_name).await;
            volumes.push(json!({
                "name": vol_name,
                "capacity_mb": vcap / (1024 * 1024),
                "allocation_mb": valloc / (1024 * 1024),
            }));
        }
        pools.push(json!({
            "name": pname,
            "active": true,
            "type": pool_state_code(pname).await,
            "capacity_mb": capacity / (1024 * 1024),
            "allocation_mb": allocation / (1024 * 1024),
            "volumes": volumes,
        }));
    }
    json_ok(json!(pools))
}

async fn api_block_devices() -> Response {
    let mut devices = Vec::new();
    let out = run_timeout(
        "lsblk",
        &["-J", "-o", "NAME,SIZE,TYPE,MOUNTPOINT,MODEL"],
        5_000,
    )
    .await;
    if out.code == 0 {
        if let Ok(data) = serde_json::from_str::<Value>(&out.stdout) {
            let empty: Vec<Value> = Vec::new();
            let blockdevices = data
                .get("blockdevices")
                .and_then(|v| v.as_array())
                .unwrap_or(&empty);
            let mut push_dev = |dev: &Value, allowed: &[&str]| {
                let name = v_str(dev, "name");
                let dev_type = v_str(dev, "type");
                if !allowed.contains(&dev_type.as_str()) {
                    return;
                }
                let size = v_str(dev, "size");
                let model = dev
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mountpoint = dev
                    .get("mountpoint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mut label = format!("/dev/{}", name);
                if !model.is_empty() {
                    label.push_str(&format!(" ({})", model));
                }
                label.push_str(&format!(" - {}", size));
                if !mountpoint.is_empty() {
                    label.push_str(&format!(" [{}]", mountpoint));
                }
                devices.push(json!({
                    "path": format!("/dev/{}", name),
                    "name": name,
                    "size": size,
                    "type": dev_type,
                    "model": model,
                    "mountpoint": mountpoint,
                    "label": label,
                }));
            };
            for dev in blockdevices {
                push_dev(dev, &["disk", "part", "lvm"]);
                if let Some(children) = dev.get("children").and_then(|v| v.as_array()) {
                    for child_dev in children {
                        push_dev(child_dev, &["part", "lvm"]);
                    }
                }
            }
        }
    }
    json_ok(json!(devices))
}

async fn api_storage_pool_volumes() -> Response {
    let mut volumes = Vec::new();
    let pool_names = active_pool_names().await.unwrap_or_default();
    for pname in &pool_names {
        let _ = virsh(&["pool-refresh", pname]).await;
        for vol_name in pool_volume_names(pname).await {
            let vol_path = match virsh(&["vol-path", "--pool", pname, &vol_name]).await {
                Ok(p) => p.trim().to_string(),
                Err(_) => continue,
            };
            let (capacity, _) = vol_capacity_allocation(pname, &vol_name).await;
            let size_mb = capacity / (1024 * 1024);
            volumes.push(json!({
                "path": vol_path,
                "name": vol_name,
                "pool": pname,
                "size_mb": size_mb,
                "label": format!("[{}] {} ({} MB)", pname, vol_name, size_mb),
            }));
        }
    }
    json_ok(json!(volumes))
}

async fn api_iso_files() -> Response {
    let iso_exts = [".iso", ".img", ".raw", ".qcow2", ".vmdk", ".vhdx", ".vdi"];
    let has_iso_ext = |name: &str| {
        let lower = name.to_lowercase();
        iso_exts.iter().any(|ext| lower.ends_with(ext))
    };
    let mut isos = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let pool_names = active_pool_names().await.unwrap_or_default();
    for pname in &pool_names {
        let _ = virsh(&["pool-refresh", pname]).await;
        for vol_name in pool_volume_names(pname).await {
            if !has_iso_ext(&vol_name) {
                continue;
            }
            let vol_path = match virsh(&["vol-path", "--pool", pname, &vol_name]).await {
                Ok(p) => p.trim().to_string(),
                Err(_) => continue,
            };
            let (capacity, _) = vol_capacity_allocation(pname, &vol_name).await;
            let size_mb = capacity / (1024 * 1024);
            seen.insert(vol_path.clone());
            isos.push(json!({
                "name": vol_name,
                "path": vol_path,
                "pool": pname,
                "size_mb": size_mb,
                "label": format!("[{}] {} ({} MB)", pname, vol_name, size_mb),
            }));
        }
    }
    let iso_dirs = std::env::var("ISO_DIRS").unwrap_or_else(|_| "/iso".to_string());
    for dname in iso_dirs.split(':') {
        let dname = dname.trim();
        if dname.is_empty() || !FsPath::new(dname).is_dir() {
            continue;
        }
        let mut entries: Vec<String> = match std::fs::read_dir(dname) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect(),
            Err(_) => continue,
        };
        entries.sort_by_key(|e| e.to_lowercase());
        for entry in entries {
            if !has_iso_ext(&entry) {
                continue;
            }
            let fpath = FsPath::new(dname).join(&entry);
            let fpath_str = fpath.to_string_lossy().to_string();
            if seen.contains(&fpath_str) {
                continue;
            }
            let size_mb = if fpath.is_file() {
                std::fs::metadata(&fpath).map(|m| m.len() as i64).unwrap_or(0)
                    / (1024 * 1024)
            } else {
                0
            };
            isos.push(json!({
                "name": entry,
                "path": fpath_str,
                "pool": dname,
                "size_mb": size_mb,
                "label": format!("[{}] {} ({} MB)", dname, entry, size_mb),
            }));
        }
    }
    json_ok(json!(isos))
}

// ============================================================
// ネットワーク / ホストFW診断・修復
// ============================================================

/// net-info から (active, autostart, bridge) を取る。
async fn net_info(name: &str) -> Result<(bool, bool, String), String> {
    let out = virsh(&["net-info", name]).await?;
    let (mut active, mut autostart, mut bridge) = (false, false, String::new());
    for line in out.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            match k.trim() {
                "Active" => active = v == "yes",
                "Autostart" => autostart = v == "yes",
                "Bridge" => bridge = v.to_string(),
                _ => {}
            }
        }
    }
    Ok((active, autostart, bridge))
}

/// DHCP リース数。取得失敗時は -1 (Flask 版と同じ)。
async fn dhcp_lease_count(name: &str) -> i64 {
    match virsh(&["net-dhcp-leases", name]).await {
        Ok(out) => {
            let mut count = 0i64;
            let mut past_separator = false;
            for line in out.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("---") {
                    past_separator = true;
                    continue;
                }
                if past_separator && !trimmed.is_empty() {
                    count += 1;
                }
            }
            count
        }
        Err(_) => -1,
    }
}

/// ブリッジに対するホストFWの例外有無 (_host_firewall_status)。
async fn host_firewall_status(bridge: &str) -> Value {
    let mut st = json!({
        "bridge": bridge,
        "ufw_active": false,
        "ufw_ok": true,
        "firewalld_active": false,
        "firewalld_ok": true,
        "ok": true,
    });
    let out = run_timeout("sudo", &["ufw", "status"], 10_000).await;
    if out.stdout.contains("Status: active") {
        st["ufw_active"] = json!(true);
        let has_in = out.stdout.contains(&format!("on {}", bridge));
        st["ufw_ok"] = json!(
            has_in
                && (out.stdout.contains("ALLOW FWD")
                    || out.stdout.contains("ALLOW FORWARD")
                    || has_in)
        );
    }
    let out = run_timeout("sudo", &["firewall-cmd", "--state"], 10_000).await;
    if out.stdout.trim() == "running" {
        st["firewalld_active"] = json!(true);
        let out2 = run_timeout(
            "sudo",
            &["firewall-cmd", "--zone=trusted", "--list-interfaces"],
            10_000,
        )
        .await;
        st["firewalld_ok"] = json!(out2.stdout.split_whitespace().any(|i| i == bridge));
    }
    let ok = truthy(st.get("ufw_ok")) && truthy(st.get("firewalld_ok"));
    st["ok"] = json!(ok);
    st
}

/// ブリッジに対するホストFW例外を適用する (_ensure_virbr_firewall)。
async fn ensure_virbr_firewall(bridge: &str) -> Vec<String> {
    let mut applied = Vec::new();
    let out = run_timeout("sudo", &["ufw", "status"], 10_000).await;
    if out.stdout.contains("Status: active") {
        for args in [
            vec!["ufw", "allow", "in", "on", bridge],
            vec!["ufw", "route", "allow", "in", "on", bridge],
        ] {
            let mut full: Vec<&str> = vec!["sudo"];
            full.extend_from_slice(&args);
            // run はコマンド名と引数を分けるため sudo をコマンドにする
            let rr = run_timeout(full[0], &full[1..], 30_000).await;
            if rr.code == 0 {
                applied.push(args.join(" "));
            }
        }
    }
    let out = run_timeout("sudo", &["firewall-cmd", "--state"], 10_000).await;
    if out.stdout.trim() == "running" {
        let add_iface = format!("--add-interface={}", bridge);
        let rr = run_timeout(
            "sudo",
            &["firewall-cmd", "--permanent", "--zone=trusted", &add_iface],
            30_000,
        )
        .await;
        if rr.code == 0 {
            applied.push(format!("firewall-cmd trusted --add-interface={}", bridge));
            let _ = run_timeout("sudo", &["firewall-cmd", "--reload"], 60_000).await;
        }
    }
    applied
}

async fn api_networks() -> Response {
    let mut networks = Vec::new();
    // libvirt の listNetworks は稼働中ネットワークのみ
    let names = match virsh(&["net-list", "--name"]).await {
        Ok(out) => out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    for nname in &names {
        let (active, autostart, bridge) =
            net_info(nname).await.unwrap_or((true, false, String::new()));
        let lease_count = dhcp_lease_count(nname).await;
        let firewall_ok = if bridge.is_empty() {
            true
        } else {
            truthy(host_firewall_status(&bridge).await.get("ok"))
        };
        networks.push(json!({
            "name": nname,
            "active": active,
            "autostart": autostart,
            "bridge": bridge,
            "dhcp_leases": lease_count,
            "firewall_ok": firewall_ok,
        }));
    }
    json_ok(json!(networks))
}

async fn api_network_repair(Path(name): Path<String>) -> Response {
    if net_info(&name).await.is_err() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("ネットワーク '{}' が見つかりません", name),
        );
    }
    let _ = virsh(&["net-autostart", &name]).await;
    let (active, _, _) = net_info(&name).await.unwrap_or((false, false, String::new()));
    if !active {
        if let Err(e) = virsh(&["net-start", &name]).await {
            return json_err(StatusCode::BAD_REQUEST, e);
        }
    }
    let (_, _, bridge) = net_info(&name).await.unwrap_or((true, false, String::new()));
    let fw_applied = if bridge.is_empty() {
        Vec::new()
    } else {
        ensure_virbr_firewall(&bridge).await
    };
    let lease_count = dhcp_lease_count(&name).await;
    let firewall_ok = if bridge.is_empty() {
        true
    } else {
        truthy(host_firewall_status(&bridge).await.get("ok"))
    };
    json_ok(json!({
        "success": true,
        "name": name,
        "active": true,
        "bridge": bridge,
        "dhcp_leases": lease_count,
        "firewall_ok": firewall_ok,
        "firewall_applied": fw_applied,
    }))
}

// ============================================================
// スナップショット
// ============================================================

/// スナップショット名一覧。
async fn snapshot_names(name: &str) -> Vec<String> {
    match virsh(&["snapshot-list", name, "--name"]).await {
        Ok(out) => out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// スナップショット XML から (kind, parent, state) を判定する
/// (_snapshot_kind_from_xml)。
fn snapshot_kind_from_xml(xml: &str) -> (Option<String>, Option<String>, Option<String>) {
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(_) => return (None, None, None),
    };
    let root = doc.root_element();
    let disk_modes: Vec<String> = child(root, "disks")
        .map(|disks| {
            disks
                .children()
                .filter(|n| n.has_tag_name("disk"))
                .map(|d| attr(d, "snapshot"))
                .collect()
        })
        .unwrap_or_default();
    let kind = if disk_modes.iter().any(|m| m == "external") {
        "external"
    } else if disk_modes.iter().any(|m| m == "internal") {
        "internal"
    } else {
        "unknown"
    };
    let parent = child(root, "parent")
        .and_then(|p| child(p, "name"))
        .and_then(|n| n.text())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string());
    let state = child(root, "state")
        .and_then(|s| s.text())
        .unwrap_or("unknown")
        .to_string();
    (Some(kind.to_string()), parent, Some(state))
}

async fn snapshot_xml(name: &str, snap: &str) -> Result<String, String> {
    virsh(&["snapshot-dumpxml", name, snap]).await
}

async fn api_snapshots(Path(name): Path<String>) -> Response {
    if let Err(resp) = require_dom(&name).await {
        return resp;
    }
    let mut snapshots = Vec::new();
    for snap_name in snapshot_names(&name).await {
        let xml = match snapshot_xml(&name, &snap_name).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let doc = match roxmltree::Document::parse(&xml) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let root = doc.root_element();
        let text_of = |tag: &str, default: &str| -> String {
            child(root, tag)
                .and_then(|e| e.text())
                .unwrap_or(default)
                .to_string()
        };
        let creation = text_of("creationTime", "0");
        let (kind, parent, _) = snapshot_kind_from_xml(&xml);
        snapshots.push(json!({
            "name": text_of("name", ""),
            "state": text_of("state", "unknown"),
            "creation": creation.trim().parse::<i64>().unwrap_or(0),
            "description": text_of("description", ""),
            "kind": kind.unwrap_or_else(|| "unknown".to_string()),
            "parent": parent,
        }));
    }
    snapshots.sort_by_key(|s| {
        std::cmp::Reverse(s.get("creation").and_then(|c| c.as_i64()).unwrap_or(0))
    });
    json_ok(json!(snapshots))
}

async fn api_snapshot_create(Path(name): Path<String>, body: Bytes) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    let config = parse_json_or_empty(&body);
    let mut snap_name = v_str(&config, "name").trim().to_string();
    let snap_desc = v_str(&config, "description").trim().to_string();
    let want_quiesce = truthy(config.get("quiesce"));

    if snap_name.is_empty() {
        snap_name = chrono::Local::now()
            .format("snap-%Y%m%d-%H%M%S")
            .to_string();
    }
    if snap_name.contains('/')
        || snap_name.contains('\\')
        || snap_name == "."
        || snap_name == ".."
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "スナップショット名に '/' は使用できません",
        );
    }

    let snap_xml = format!(
        "<domainsnapshot><name>{}</name><description>{}</description></domainsnapshot>",
        xml_escape(&snap_name),
        xml_escape(&snap_desc)
    );

    let is_active = info.is_active();
    let paused = info.state.starts_with("paused");

    // 稼働中は DISK_ONLY の外部スナップショット、停止中は内部スナップショット
    let disk_only = is_active;
    let mut attempts: Vec<Vec<&str>> = Vec::new();
    if disk_only {
        if want_quiesce && !paused {
            attempts.push(vec!["--atomic", "--disk-only", "--quiesce"]);
        }
        attempts.push(vec!["--atomic", "--disk-only"]);
    } else {
        attempts.push(vec!["--atomic"]);
    }

    let mut quiesced = false;
    let mut last_error: Option<String> = None;
    for (idx, flags) in attempts.iter().enumerate() {
        let out = run_with_xml_file(
            "virsh",
            &["-c", "qemu:///system", "snapshot-create", &name],
            &snap_xml,
            flags,
        )
        .await;
        if out.code == 0 {
            quiesced = flags.contains(&"--quiesce");
            last_error = None;
            break;
        }
        let msg = out.stderr.trim().to_string();
        last_error = Some(if msg.is_empty() {
            out.stdout.trim().to_string()
        } else {
            msg
        });
        if idx == attempts.len() - 1 {
            return json_err(
                StatusCode::BAD_REQUEST,
                last_error.clone().unwrap_or_default(),
            );
        }
    }
    if let Some(e) = last_error {
        return json_err(StatusCode::BAD_REQUEST, e);
    }

    let mut snap_state = if disk_only { "disk-snapshot" } else { "shutoff" }.to_string();
    if let Ok(created_xml) = snapshot_xml(&name, &snap_name).await {
        let (_, _, created_state) = snapshot_kind_from_xml(&created_xml);
        if let Some(s) = created_state {
            if !s.is_empty() {
                snap_state = s;
            }
        }
    }
    json_ok(json!({
        "success": true,
        "name": snap_name,
        "live": disk_only,
        "disk_only": disk_only,
        "quiesced": quiesced,
        "state": snap_state,
    }))
}

async fn api_snapshot_delete(Path(name): Path<String>, body: Bytes) -> Response {
    if let Err(resp) = require_dom(&name).await {
        return resp;
    }
    let payload = parse_json_or_empty(&body);
    let snap_name = v_str(&payload, "name");
    if snap_name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "スナップショット名が必要です");
    }
    let snap_xml_str = match snapshot_xml(&name, &snap_name).await {
        Ok(x) => x,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e),
    };

    // 内部/外部混在時の削除制約を失敗時に案内できるよう事前に把握する
    let mut mixed_hint = String::new();
    {
        let (kind, parent, _) = snapshot_kind_from_xml(&snap_xml_str);
        let mut parent_kind: Option<String> = None;
        if let Some(parent_name) = &parent {
            if let Ok(parent_xml) = snapshot_xml(&name, parent_name).await {
                parent_kind = snapshot_kind_from_xml(&parent_xml).0;
            }
        }
        let mut has_external_child = false;
        let mut has_child = false;
        for other in snapshot_names(&name).await {
            if other == snap_name {
                continue;
            }
            if let Ok(other_xml) = snapshot_xml(&name, &other).await {
                let (o_kind, o_parent, _) = snapshot_kind_from_xml(&other_xml);
                if o_parent.as_deref() == Some(snap_name.as_str()) {
                    has_child = true;
                    if o_kind.as_deref() == Some("external") {
                        has_external_child = true;
                    }
                }
            }
        }
        if (kind.as_deref() == Some("external") && parent_kind.as_deref() == Some("internal"))
            || (kind.as_deref() == Some("internal") && has_external_child)
        {
            mixed_hint = "内部スナップショットと外部スナップショットが混在する構成では稼働中のまま削除できません。VMを停止し、内部スナップショットへ戻してから削除してください（外部スナップショット側のファイルがプールに残る場合があります）。".to_string();
        } else if kind.as_deref() == Some("external") && has_child {
            mixed_hint = "この外部スナップショットには新しいスナップショットがぶら下がっているため削除できません。新しいスナップショットから順に削除してください。".to_string();
        }
    }

    match virsh(&["snapshot-delete", &name, &snap_name]).await {
        Ok(_) => json_ok(json!({ "success": true })),
        Err(e) => {
            let msg = if mixed_hint.is_empty() {
                e
            } else {
                format!("{}（{}）", e, mixed_hint)
            };
            json_err(StatusCode::BAD_REQUEST, msg)
        }
    }
}

async fn api_snapshot_revert(Path(name): Path<String>, body: Bytes) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    let payload = parse_json_or_empty(&body);
    let snap_name = v_str(&payload, "name");
    if snap_name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "スナップショット名が必要です");
    }
    if let Err(e) = snapshot_xml(&name, &snap_name).await {
        return json_err(StatusCode::BAD_REQUEST, e);
    }
    let was_running = info.is_active();
    if was_running {
        if let Err(e) = virsh(&["destroy", &name]).await {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("VMの強制停止に失敗しました: {}", e),
            );
        }
    }
    match virsh(&["snapshot-revert", &name, &snap_name, "--running"]).await {
        Ok(_) => json_ok(json!({ "success": true, "was_running": was_running })),
        Err(e) => json_err(StatusCode::BAD_REQUEST, e),
    }
}

// ============================================================
// VNC 情報 / 状態 / IP / serv-ui
// ============================================================

async fn api_vnc_info(Path(name): Path<String>) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    let xml = dom_xml(&name).await.unwrap_or_default();
    let mut vnc_port = String::new();
    let mut vnc_listen = "127.0.0.1".to_string();
    if let Ok(doc) = roxmltree::Document::parse(&xml) {
        for g in find_all_descendants(doc.root_element(), "graphics") {
            if attr(g, "type") == "vnc" {
                vnc_port = attr(g, "port");
                // 属性が無い場合のみ既定値 (Flask の dict.get 既定値と同じ)
                vnc_listen = g.attribute("listen").unwrap_or("127.0.0.1").to_string();
                if let Some(listen_el) = child(g, "listen") {
                    if let Some(address) = listen_el.attribute("address") {
                        vnc_listen = address.to_string();
                    }
                }
                break;
            }
        }
    }
    if vnc_port.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "VNCが有効ではありません");
    }
    json_ok(json!({
        "port": vnc_port,
        "listen": vnc_listen,
        "active": info.is_active(),
    }))
}

async fn api_vm_status(Path(name): Path<String>) -> Response {
    match require_dom(&name).await {
        Ok(info) => json_ok(json!({ "active": info.is_active() })),
        Err(resp) => resp,
    }
}

/// `virsh domifaddr --full` の出力を [{name, mac, type, ip, prefix?}] に変換。
fn parse_domifaddr(output: &str) -> Vec<Value> {
    let mut interfaces = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let addr = parts[3];
        let (ip, prefix) = match addr.split_once('/') {
            Some((i, p)) => (i, Some(p)),
            None => (addr, None),
        };
        if ip.parse::<std::net::IpAddr>().is_err() {
            continue; // ヘッダー行・区切り行など
        }
        let mut iface = json!({
            "name": parts[0],
            "mac": parts[1].to_lowercase(),
            "type": parts[2],
            "ip": ip,
        });
        if let Some(prefix) = prefix {
            if !prefix.is_empty() {
                iface["prefix"] = json!(prefix);
            }
        }
        interfaces.push(iface);
    }
    interfaces
}

async fn run_domifaddr(name: &str, source: Option<&str>) -> Vec<Value> {
    let mut args: Vec<&str> = vec![
        "virsh", "-c", "qemu:///system", "domifaddr", name, "--full",
    ];
    if let Some(source) = source {
        args.push("--source");
        args.push(source);
    }
    let out = run_timeout("sudo", &args, 10_000).await;
    if out.code != 0 {
        return Vec::new();
    }
    parse_domifaddr(&out.stdout)
}

fn ips_by_mac(interfaces: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut by_mac: HashMap<String, HashSet<String>> = HashMap::new();
    for iface in interfaces {
        let mac = iface
            .get("mac")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let ip = iface.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        if !mac.is_empty() && mac != "-" && !ip.is_empty() {
            by_mac.entry(mac).or_default().insert(ip.to_string());
        }
    }
    by_mac
}

/// VM が接続するネットワークの DHCP リース {ip: expirytime} (_vm_lease_expiries)。
async fn vm_lease_expiries(name: &str) -> HashMap<String, i64> {
    let mut expiries: HashMap<String, i64> = HashMap::new();
    let xml = match dom_xml(name).await {
        Ok(x) => x,
        Err(_) => return expiries,
    };
    let networks: HashSet<String> = match roxmltree::Document::parse(&xml) {
        Ok(doc) => find_all_descendants(doc.root_element(), "interface")
            .iter()
            .filter_map(|iface| child(*iface, "source"))
            .map(|src| attr(src, "network"))
            .filter(|n| !n.is_empty())
            .collect(),
        Err(_) => return expiries,
    };
    for net_name in networks {
        let out = match virsh(&["net-dhcp-leases", &net_name]).await {
            Ok(o) => o,
            Err(_) => continue,
        };
        // 行形式: 日付 時刻 MAC Protocol IP/prefix Hostname ClientID
        for line in out.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }
            let expiry_str = format!("{} {}", parts[0], parts[1]);
            let expiry = match chrono::NaiveDateTime::parse_from_str(
                &expiry_str,
                "%Y-%m-%d %H:%M:%S",
            ) {
                Ok(dt) => dt.and_utc().timestamp(),
                Err(_) => continue,
            };
            let ip = parts[4].split('/').next().unwrap_or("");
            if ip.parse::<std::net::IpAddr>().is_err() {
                continue;
            }
            let entry = expiries.entry(ip.to_string()).or_insert(expiry);
            if expiry > *entry {
                *entry = expiry;
            }
        }
    }
    expiries
}

/// 同一 MAC に複数の IP がある場合は実 IP だけに絞る
/// (_dedupe_vm_interfaces)。
fn dedupe_vm_interfaces(
    interfaces: Vec<Value>,
    agent_by_mac: &HashMap<String, HashSet<String>>,
    arp_by_mac: &HashMap<String, HashSet<String>>,
    lease_expiries: &HashMap<String, i64>,
) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for iface in interfaces {
        let key = (
            iface.get("mac").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            iface.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        );
        if seen.contains(&key) {
            continue;
        }
        seen.insert(key);
        rows.push(iface);
    }

    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, iface) in rows.iter().enumerate() {
        let mac = iface
            .get("mac")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let key = if mac.is_empty() || mac == "-" {
            format!("-{}", idx)
        } else {
            mac
        };
        groups.entry(key).or_default().push(idx);
    }

    let mut keep: HashSet<usize> = (0..rows.len()).collect();
    for (mac, idxs) in &groups {
        let distinct_ips: HashSet<&str> = idxs
            .iter()
            .map(|i| rows[*i].get("ip").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        if distinct_ips.len() <= 1 {
            continue;
        }
        let mut resolved: Option<Vec<usize>> = None;
        for confirmed in [agent_by_mac.get(mac), arp_by_mac.get(mac)] {
            if let Some(confirmed) = confirmed {
                if confirmed.is_empty() {
                    continue;
                }
                let hits: Vec<usize> = idxs
                    .iter()
                    .cloned()
                    .filter(|i| {
                        confirmed.contains(
                            rows[*i].get("ip").and_then(|v| v.as_str()).unwrap_or(""),
                        )
                    })
                    .collect();
                if !hits.is_empty() {
                    resolved = Some(hits);
                    break;
                }
            }
        }
        if resolved.is_none() && !lease_expiries.is_empty() {
            let known: Vec<(i64, usize)> = idxs
                .iter()
                .filter_map(|i| {
                    let ip = rows[*i].get("ip").and_then(|v| v.as_str()).unwrap_or("");
                    lease_expiries.get(ip).map(|e| (*e, *i))
                })
                .collect();
            if !known.is_empty() {
                let best = known.iter().map(|(e, _)| *e).max().unwrap();
                let winners: Vec<usize> = known
                    .iter()
                    .filter(|(e, _)| *e == best)
                    .map(|(_, i)| *i)
                    .collect();
                let winner_ips: HashSet<&str> = winners
                    .iter()
                    .map(|i| rows[*i].get("ip").and_then(|v| v.as_str()).unwrap_or(""))
                    .collect();
                if winner_ips.len() == 1 {
                    resolved = Some(winners);
                }
            }
        }
        if let Some(resolved) = resolved {
            for i in idxs {
                if !resolved.contains(i) {
                    keep.remove(i);
                }
            }
        }
    }
    let mut keep_sorted: Vec<usize> = keep.into_iter().collect();
    keep_sorted.sort_unstable();
    keep_sorted.into_iter().map(|i| rows[i].clone()).collect()
}

/// ゲストの IP 一覧 (_vm_interfaces)。
async fn vm_interfaces(name: &str) -> Vec<Value> {
    let mut interfaces = run_domifaddr(name, Some("lease")).await;
    if interfaces.is_empty() {
        interfaces = run_domifaddr(name, Some("arp")).await;
        if interfaces.is_empty() {
            interfaces = run_domifaddr(name, None).await;
        }
    }
    if interfaces.is_empty() {
        return Vec::new();
    }
    let by_mac = ips_by_mac(&interfaces);
    let has_duplicate = by_mac.values().any(|ips| ips.len() > 1);
    if !has_duplicate {
        return dedupe_vm_interfaces(interfaces, &HashMap::new(), &HashMap::new(), &HashMap::new());
    }
    let agent_by_mac = ips_by_mac(&run_domifaddr(name, Some("agent")).await);
    let arp_by_mac = ips_by_mac(&run_domifaddr(name, Some("arp")).await);
    let lease_expiries = vm_lease_expiries(name).await;
    dedupe_vm_interfaces(interfaces, &agent_by_mac, &arp_by_mac, &lease_expiries)
}

async fn api_vm_ip(Path(name): Path<String>) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    if !info.is_active() {
        return json_ok(json!({ "interfaces": [] }));
    }
    let interfaces = vm_interfaces(&name).await;
    json_ok(json!({ "interfaces": interfaces }))
}

/// tailscale IP (100.*) を優先して選ぶ。無ければ先頭の IP (_pick_tailnet_ip)。
fn pick_tailnet_ip(interfaces: &[Value]) -> Option<String> {
    let ips: Vec<&str> = interfaces
        .iter()
        .filter_map(|i| i.get("ip").and_then(|v| v.as_str()))
        .filter(|ip| !ip.is_empty())
        .collect();
    if let Some(tail) = ips.iter().find(|ip| ip.starts_with("100.")) {
        return Some(tail.to_string());
    }
    ips.first().map(|ip| ip.to_string())
}

/// テールネットの DNS 接尾辞を tailscale status --json から取得する。
async fn tailnet_suffix() -> Option<String> {
    let out = run_timeout("tailscale", &["status", "--json"], 5_000).await;
    if out.code != 0 {
        return None;
    }
    let data: Value = serde_json::from_str(&out.stdout).ok()?;
    let dns = data
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('.');
    let (_, suffix) = dns.split_once('.')?;
    if suffix.is_empty() {
        None
    } else {
        Some(suffix.to_string())
    }
}

/// host:port へ TCP 接続できるか (_reach)。
async fn reach(host: &str, port: u16) -> bool {
    let addrs = match tokio::net::lookup_host((host, port)).await {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(_) => return false,
    };
    for addr in addrs {
        let connect = tokio::net::TcpStream::connect(addr);
        if tokio::time::timeout(std::time::Duration::from_secs(3), connect)
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

async fn api_vm_serv_ui(Path(name): Path<String>) -> Response {
    let info = match require_dom(&name).await {
        Ok(i) => i,
        Err(resp) => return resp,
    };
    if !info.is_active() {
        return json_ok(json!({ "ok": false, "url": Value::Null }));
    }
    let interfaces = vm_interfaces(&name).await;
    if let Some(suffix) = tailnet_suffix().await {
        let hostname = format!("{}.{}", name, suffix);
        if reach(&hostname, 3355).await {
            return json_ok(json!({
                "ok": true,
                "url": format!("https://{}:3355", hostname),
            }));
        }
    }
    if let Some(ip) = pick_tailnet_ip(&interfaces) {
        if reach(&ip, 3355).await {
            return json_ok(json!({
                "ok": true,
                "url": format!("https://{}:3355", ip),
            }));
        }
    }
    json_ok(json!({ "ok": false, "url": Value::Null }))
}
