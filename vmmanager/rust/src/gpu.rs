// GPU 系ルート (app.py 5060〜6830 行の移植)。
// 単一GPU強制パススルーと Intel iGPU SR-IOV。
// libvirt 操作は Python の libvirt バインディングの代わりに virsh 経由で行い、
// VM XML の編集は文字列操作で行う (名前空間等を保持するため)。
use crate::common::{env_or, json_err, json_ok, primary_home, run_timeout, virsh, AppState, CmdOut};
use axum::body::Bytes;
use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/host-gpus", get(api_host_gpus))
        .route(
            "/api/vm/{name}/single-gpu",
            get(api_single_gpu_status).post(api_single_gpu_set),
        )
        .route("/api/sriov/status", get(api_sriov_status))
        .route("/api/sriov/vfs", post(api_sriov_set_vfs))
        .route("/api/sriov/systemd", post(api_sriov_systemd))
        .route("/api/sriov/driver-install", post(api_sriov_driver_install))
        .route("/api/vm/{name}/sriov-vf", post(api_sriov_vm_vf))
}

// ---------- パス (app.py のモジュールグローバル相当) ----------
// 公開関数は引数に Config を取らないため、main.rs と同じ環境変数解決で導く。

fn workspace_dir() -> PathBuf {
    env_or("CACHY_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|| primary_home().join("workspace"))
}

fn app_dir() -> PathBuf {
    env_or("VMMANAGER_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_dir().join("vmmanager").join("vmmanager-main"))
}

fn single_gpu_state_file() -> PathBuf {
    app_dir().join("single_gpu.json")
}

fn single_gpu_log_file() -> PathBuf {
    workspace_dir().join("vmmanager").join("vm-gpu.md")
}

// ---------- 共通補助 ----------

fn get_str<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("")
}

fn get_bool(v: &Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

fn read_trim(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// shutil.which 相当 (PATH 探索)。
fn which(cmd: &str) -> bool {
    if cmd.contains('/') {
        return Path::new(cmd).is_file();
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(':') {
            if !dir.is_empty() && Path::new(dir).join(cmd).is_file() {
                return true;
            }
        }
    }
    false
}

/// /sys/bus/pci/devices/* をソート済みで返す。
fn pci_devices() -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir("/sys/bus/pci/devices")
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        chars[chars.len() - n..].iter().collect()
    }
}

/// Python の int(value) 相当 (文字列・float・bool を受ける)。
fn py_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                n.as_f64().map(|f| f as i64)
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn json_body(body: &Bytes) -> Value {
    if body.is_empty() {
        return json!({});
    }
    serde_json::from_slice(body).unwrap_or_else(|_| json!({}))
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 作業記録を vm-gpu.md へ追記する。sriov=true のとき見出しに [SR-IOV] を付ける。
fn gpu_log(message: &str, sriov: bool) {
    use std::io::Write;
    let path = single_gpu_log_file();
    let existed = path.is_file()
        && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        if !existed {
            let _ = f.write_all("# VM GPU パススルー作業記録\n".as_bytes());
            if sriov {
                let _ = f.write_all("ホストGPUのパスの作業の記録。\n".as_bytes());
            } else {
                let _ = f.write_all(
                    "ホストの単一GPUをVMへ強制パススルーする作業の記録。\n".as_bytes(),
                );
            }
        }
        if sriov {
            let _ = write!(f, "\n## {} [SR-IOV]\n{}\n", now_stamp(), message);
        } else {
            let _ = write!(f, "\n## {}\n{}\n", now_stamp(), message);
        }
    }
}

fn single_gpu_log(message: &str) {
    gpu_log(message, false);
}

fn sriov_log(message: &str) {
    gpu_log(message, true);
}

// ---------- virsh / XML 補助 ----------

/// VM が稼働中か (libvirt isActive 相当)。取得失敗時は Err。
async fn vm_is_active(name: &str) -> Result<bool, String> {
    let state = virsh(&["domstate", name]).await?;
    let s = state.trim();
    Ok(s != "shut off" && s != "crashed")
}

fn has_apparmor() -> bool {
    if let Ok(lsm) = std::fs::read_to_string("/sys/kernel/security/lsm") {
        if !lsm.to_lowercase().contains("apparmor") {
            return false;
        }
    }
    Path::new("/sys/kernel/security/apparmor").is_dir()
}

/// app.py の _strip_unsupported_seclabels 相当。
/// AppArmor 未対応ホストでは model='apparmor' の seclabel 要素を除去する。
fn strip_unsupported_seclabels(xml: &str) -> String {
    if has_apparmor() {
        return xml.to_string();
    }
    let mut result = xml.to_string();
    loop {
        let mut removed = false;
        let mut search_from = 0usize;
        while let Some(rel) = result[search_from..].find("<seclabel") {
            let start = search_from + rel;
            let after = start + "<seclabel".len();
            let boundary = result[after..].chars().next();
            if !matches!(boundary, Some(' ') | Some('\t') | Some('\n') | Some('>') | Some('/')) {
                search_from = after;
                continue;
            }
            let tag_end = match find_tag_end(&result, start) {
                Some(e) => e,
                None => break,
            };
            let open_tag = &result[start..tag_end];
            let model = parse_attr(open_tag, "model").unwrap_or_default();
            if model.to_lowercase() != "apparmor" {
                search_from = tag_end;
                continue;
            }
            let end = if open_tag.trim_end().ends_with("/>") {
                tag_end
            } else {
                match result[tag_end..].find("</seclabel>") {
                    Some(rel_end) => tag_end + rel_end + "</seclabel>".len(),
                    None => tag_end,
                }
            };
            result.replace_range(start..end, "");
            removed = true;
            break;
        }
        if !removed {
            break;
        }
    }
    result
}

/// '<' から始まるタグの終端 (引用符内の '>' を除く) の次位置。
fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        match quote {
            Some(q) => {
                if bytes[i] == q {
                    quote = None;
                }
            }
            None => match bytes[i] {
                b'\'' | b'"' => quote = Some(bytes[i]),
                b'>' => return Some(i + 1),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// タグ文字列から属性値を取り出す。
fn parse_attr(tag: &str, name: &str) -> Option<String> {
    let mut search = 0usize;
    while let Some(rel) = tag[search..].find(name) {
        let pos = search + rel;
        let before_ok = pos == 0
            || matches!(tag.as_bytes()[pos - 1], b' ' | b'\t' | b'\n' | b'\r');
        let rest = &tag[pos + name.len()..];
        let rest_trim = rest.trim_start();
        if before_ok && rest_trim.starts_with('=') {
            let after_eq = rest_trim[1..].trim_start();
            let mut chars = after_eq.chars();
            if let Some(q) = chars.next() {
                if q == '\'' || q == '"' {
                    if let Some(end) = after_eq[1..].find(q) {
                        return Some(after_eq[1..1 + end].to_string());
                    }
                }
            }
            return None;
        }
        search = pos + name.len();
    }
    None
}

/// defineXML 相当。一時ファイルへ書いて virsh define する。
async fn define_xml(xml: &str) -> Result<(), String> {
    static COUNTER: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let seq = {
        let mut c = COUNTER.lock().unwrap();
        *c += 1;
        *c
    };
    let tmp = std::env::temp_dir().join(format!("vmm-define-{}-{}.xml", std::process::id(), seq));
    let stripped = strip_unsupported_seclabels(xml);
    std::fs::write(&tmp, &stripped).map_err(|e| e.to_string())?;
    let tmp_str = tmp.to_string_lossy().to_string();
    let result = virsh(&["define", &tmp_str]).await;
    let _ = std::fs::remove_file(&tmp);
    result.map(|_| ())
}

/// hostdev 要素の範囲と source/address 属性。
struct HostdevBlock {
    start: usize,
    end: usize,
    is_pci: bool,
    domain: String,
    bus: String,
    slot: String,
    function: String,
}

fn hostdev_blocks(xml: &str) -> Vec<HostdevBlock> {
    let mut blocks = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = xml[search_from..].find("<hostdev") {
        let start = search_from + rel;
        let after = start + "<hostdev".len();
        let boundary = xml[after..].chars().next();
        if !matches!(boundary, Some(' ') | Some('\t') | Some('\n') | Some('>') | Some('/')) {
            search_from = after;
            continue;
        }
        let tag_end = match find_tag_end(xml, start) {
            Some(e) => e,
            None => break,
        };
        let open_tag = &xml[start..tag_end];
        let self_closing = open_tag.trim_end().ends_with("/>");
        let end = if self_closing {
            tag_end
        } else {
            match xml[tag_end..].find("</hostdev>") {
                Some(rel_end) => tag_end + rel_end + "</hostdev>".len(),
                None => tag_end,
            }
        };
        let block_text = &xml[start..end];
        let (mut domain, mut bus, mut slot, mut function) =
            (String::new(), String::new(), String::new(), String::new());
        if let Some(addr_rel) = block_text.find("<address") {
            let addr_start = addr_rel;
            if let Some(addr_end) = find_tag_end(block_text, addr_start) {
                let addr_tag = &block_text[addr_start..addr_end];
                domain = parse_attr(addr_tag, "domain").unwrap_or_default();
                bus = parse_attr(addr_tag, "bus").unwrap_or_default();
                slot = parse_attr(addr_tag, "slot").unwrap_or_default();
                function = parse_attr(addr_tag, "function").unwrap_or_default();
            }
        }
        blocks.push(HostdevBlock {
            start,
            end,
            is_pci: parse_attr(open_tag, "type").as_deref() == Some("pci"),
            domain,
            bus,
            slot,
            function,
        });
        search_from = end;
    }
    blocks
}

/// 条件に合う PCI hostdev を除去し (新XML, 除去数) を返す。
fn remove_hostdevs<F: FnMut(&HostdevBlock) -> bool>(xml: &str, mut pred: F) -> (String, usize) {
    let blocks = hostdev_blocks(xml);
    let mut result = String::with_capacity(xml.len());
    let mut last = 0usize;
    let mut removed = 0usize;
    for b in &blocks {
        if b.is_pci && pred(b) {
            result.push_str(&xml[last..b.start]);
            last = b.end;
            removed += 1;
        }
    }
    result.push_str(&xml[last..]);
    (result, removed)
}

/// </devices> の直前へ断片を挿入する。devices が無ければ None。
fn insert_into_devices(xml: &str, snippet: &str) -> Option<String> {
    let pos = xml.find("</devices>")?;
    let mut out = String::with_capacity(xml.len() + snippet.len());
    out.push_str(&xml[..pos]);
    out.push_str(snippet);
    out.push_str(&xml[pos..]);
    Some(out)
}

/// 開きタグを探す。(開始, 終端の次, 自己終了か)
fn find_open_tag(xml: &str, name: &str) -> Option<(usize, usize, bool)> {
    let needle = format!("<{}", name);
    let mut search_from = 0usize;
    while let Some(rel) = xml[search_from..].find(&needle) {
        let start = search_from + rel;
        let after = start + needle.len();
        let boundary = xml[after..].chars().next();
        if matches!(boundary, Some(' ') | Some('\t') | Some('\n') | Some('>') | Some('/')) {
            let end = find_tag_end(xml, start)?;
            let self_closing = xml[start..end].trim_end().ends_with("/>");
            return Some((start, end, self_closing));
        }
        search_from = after;
    }
    None
}

/// NVIDIA 対策の kvm hidden + ioapic を features へ保証する。
fn ensure_kvm_hidden_ioapic(xml: &str) -> String {
    let mut out = xml.to_string();
    // hidden state='on'
    if let Some((start, end, _)) = find_open_tag(&out, "hidden") {
        let tag = out[start..end].to_string();
        if parse_attr(&tag, "state").as_deref() != Some("on") {
            let new_tag = set_tag_attr(&tag, "state", "on");
            out.replace_range(start..end, &new_tag);
        }
    } else if let Some((start, end, self_closing)) = find_open_tag(&out, "kvm") {
        if self_closing {
            out.replace_range(start..end, "<kvm><hidden state='on'/></kvm>");
        } else {
            out.insert_str(end, "<hidden state='on'/>");
        }
    } else if let Some((start, end, self_closing)) = find_open_tag(&out, "features") {
        if self_closing {
            out.replace_range(
                start..end,
                "<features><kvm><hidden state='on'/></kvm></features>",
            );
        } else {
            out.insert_str(end, "<kvm><hidden state='on'/></kvm>");
        }
    } else if let Some(pos) = out.find("</domain>") {
        out.insert_str(
            pos,
            "<features><kvm><hidden state='on'/></kvm></features>",
        );
    }
    // ioapic driver='kvm'
    if find_open_tag(&out, "ioapic").is_none() {
        if let Some((start, end, self_closing)) = find_open_tag(&out, "features") {
            if self_closing {
                out.replace_range(start..end, "<features><ioapic driver='kvm'/></features>");
            } else {
                out.insert_str(end, "<ioapic driver='kvm'/>");
            }
        }
    }
    out
}

/// タグ文字列の属性を設定する (既存は値置換、無ければ追加)。
fn set_tag_attr(tag: &str, name: &str, value: &str) -> String {
    if let Some(old) = parse_attr(tag, name) {
        // name='old' / name="old" のどちらでも置換できるよう両形式を試す
        for q in ['\'', '"'] {
            let pat = format!("{}={}{}{}", name, q, old, q);
            if tag.contains(&pat) {
                return tag.replacen(&pat, &format!("{}='{}'", name, value), 1);
            }
        }
        // 空白入り表記へのフォールバック: 末尾へ追加 (重複属性は避けられないが稀)
        let trimmed = tag.trim_end();
        if let Some(stripped) = trimmed.strip_suffix("/>") {
            return format!("{} {}='{}'/>", stripped.trim_end(), name, value);
        }
        if let Some(stripped) = trimmed.strip_suffix('>') {
            return format!("{} {}='{}'>", stripped.trim_end(), name, value);
        }
        tag.to_string()
    } else {
        let trimmed = tag.trim_end();
        if let Some(stripped) = trimmed.strip_suffix("/>") {
            format!("{} {}='{}'/>", stripped.trim_end(), name, value)
        } else if let Some(stripped) = trimmed.strip_suffix('>') {
            format!("{} {}='{}'>", stripped.trim_end(), name, value)
        } else {
            tag.to_string()
        }
    }
}

/// '0000:00:02.1' 形式を (domain, bus, slot, function) へ変換する。
fn parse_pci(pci_address: &str) -> Option<(u32, u32, u32, u32)> {
    let s = pci_address.trim();
    let (domain, rest) = s.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (slot, func) = rest.split_once('.')?;
    if domain.len() != 4 || bus.len() != 2 || slot.len() != 2 || func.len() != 1 {
        return None;
    }
    Some((
        u32::from_str_radix(domain, 16).ok()?,
        u32::from_str_radix(bus, 16).ok()?,
        u32::from_str_radix(slot, 16).ok()?,
        u32::from_str_radix(func, 16).ok()?,
    ))
}

// ---------- 単一GPU: 状態・ホスト情報 (公開関数) ----------

/// app.py の _single_gpu_load_state 相当。
pub fn single_gpu_load_state() -> Value {
    let path = single_gpu_state_file();
    if path.is_file() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(data) = serde_json::from_str::<Value>(&text) {
                if data.is_object() {
                    return data;
                }
            }
        }
    }
    json!({})
}

fn single_gpu_save_state(data: &Value) -> bool {
    match serde_json::to_string_pretty(data) {
        Ok(text) => std::fs::write(single_gpu_state_file(), text).is_ok(),
        Err(_) => false,
    }
}

/// app.py の _get_host_gpus 相当。VGA/3D/Display (class 0x03xxxx) 一覧。
pub async fn get_host_gpus() -> Value {
    let mut gpus: Vec<Value> = Vec::new();
    // lspci から説明文を取得
    let mut desc_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let out = run_timeout("lspci", &["-nn"], 10_000).await;
    for line in out.stdout.lines() {
        let line = line.trim();
        if let Some((addr, desc)) = line.split_once(char::is_whitespace) {
            let addr = addr.trim();
            let valid = !addr.is_empty()
                && addr
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
            if valid {
                desc_map.insert(addr.to_lowercase(), desc.trim().to_string());
            }
        }
    }
    for dev_path in pci_devices() {
        let class_code = read_trim(&dev_path.join("class")).to_lowercase();
        if !class_code.starts_with("0x03") {
            continue;
        }
        let pci_addr = dev_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        // vendor/device が読めないデバイスは Python と同様に飛ばす
        let vendor_raw = match std::fs::read_to_string(dev_path.join("vendor")) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let device_raw = match std::fs::read_to_string(dev_path.join("device")) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let vendor = vendor_raw.trim().to_lowercase().replace("0x", "");
        let product = device_raw.trim().to_lowercase().replace("0x", "");
        let driver = std::fs::read_link(dev_path.join("driver"))
            .ok()
            .and_then(|p| {
                p.file_name()
                    .map(|s| s.to_string_lossy().to_string())
            })
            .unwrap_or_default();
        let boot_vga = read_trim(&dev_path.join("boot_vga"));
        let iommu_group = std::fs::read_link(dev_path.join("iommu_group"))
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        let short = if let Some(rest) = pci_addr.strip_prefix("0000:") {
            rest.to_string()
        } else {
            pci_addr.clone()
        };
        let nodedev = format!(
            "pci_{}",
            pci_addr.replace(':', "_").replace('.', "_")
        );
        let description = desc_map
            .get(&short.to_lowercase())
            .or_else(|| desc_map.get(&pci_addr.to_lowercase()))
            .cloned()
            .unwrap_or_default();
        gpus.push(json!({
            "pci_address": pci_addr,
            "short": short,
            "vendor_id": vendor,
            "product_id": product,
            "vfio_id": format!("{}:{}", vendor, product),
            "driver": driver,
            "boot_vga": boot_vga == "1",
            "iommu_group": iommu_group,
            "nodedev": nodedev,
            "description": description,
            "is_single": false,
        }));
    }
    if gpus.len() == 1 {
        gpus[0]["is_single"] = json!(true);
    }
    // 複数時は boot_vga でも is_single=False のまま (Python と同じ)
    Value::Array(gpus)
}

/// app.py の _single_gpu_check_host 相当。IOMMU / vfio / cmdline の状態。
pub fn single_gpu_check_host() -> Value {
    let mut info = Map::new();
    let cmdline = std::fs::read_to_string("/proc/cmdline")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let has_iommu_param = cmdline.contains("iommu=")
        || cmdline.contains("intel_iommu=on")
        || cmdline.contains("amd_iommu=on");
    let has_vfio_ids = cmdline.contains("vfio-pci.ids=");
    let (iommu_groups, iommu_enabled) = match std::fs::read_dir("/sys/kernel/iommu_groups") {
        Ok(rd) => {
            let n = rd.count();
            (n, n > 0)
        }
        Err(_) => (0, false),
    };
    let vfio_loaded = std::process::Command::new("lsmod")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("vfio_pci"))
        .unwrap_or(false);
    let bootloader = if Path::new("/boot/limine.conf").is_file() {
        "limine"
    } else if Path::new("/etc/default/grub").is_file() {
        "grub"
    } else {
        "limine"
    };
    info.insert("iommu_enabled".into(), json!(iommu_enabled));
    info.insert("iommu_groups".into(), json!(iommu_groups));
    info.insert("vfio_loaded".into(), json!(vfio_loaded));
    info.insert("cmdline".into(), json!(cmdline));
    info.insert("has_iommu_param".into(), json!(has_iommu_param));
    info.insert("has_vfio_ids".into(), json!(has_vfio_ids));
    info.insert("bootloader".into(), json!(bootloader));
    Value::Object(info)
}

/// 指定 PCI デバイスの IOMMU グループ名。無ければ ""。
fn single_gpu_gpu_iommu_group(pci_address: &str) -> String {
    std::fs::read_link(format!("/sys/bus/pci/devices/{}/iommu_group", pci_address))
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_default()
}

/// 有効化前の VFIO 実現可能性検査。(status, message) を返す。
fn single_gpu_preflight(gpu: &Value, host: &Value) -> (String, String) {
    let pci = get_str(gpu, "pci_address").to_string();
    let mut group = get_str(gpu, "iommu_group").to_string();
    if group.is_empty() && !pci.is_empty() {
        group = single_gpu_gpu_iommu_group(&pci);
    }
    let groups = host
        .get("iommu_groups")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let has_param = get_bool(host, "has_iommu_param");
    let vendor = get_str(gpu, "vendor_id")
        .to_lowercase()
        .replace("0x", "");
    let is_intel_igpu = vendor == "8086" && get_bool(gpu, "boot_vga");
    if groups == 0 && !has_param {
        return (
            "reboot-required".to_string(),
            "ホストでIOMMUがまだ有効化されていません \
             (IOMMUグループなし・kernel cmdline に iommu パラメータなし)。 \
             先にホスト設定を適用して再起動し、再起動後に再度有効化を実行してください \
             (現時点ではVM定義への割当は行いません)。"
                .to_string(),
        );
    }
    if groups == 0 || group.is_empty() {
        let mut reason = format!(
            "対象GPU {} はIOMMUグループに属していないためVFIOパススルーできません \
             (ホストのIOMMUグループ数={})。 \
             BIOS/UEFI で VT-d (Intel) / AMD-Vi (AMD) が有効か確認してください。",
            pci, groups
        );
        if is_intel_igpu {
            reason.push_str(
                " また Intel内蔵GPU (00:02.0 等の boot VGA) は vfio-pci へのバインド自体が \
                 カーネルに拒否されます \
                 (dmesg: 'vfio-pci 0000:00:02.0: probe with driver vfio-pci failed with error -22')。 \
                 通常の hostdev パススルーは不可のため外部GPU (dGPU) が必要です \
                 (内蔵GPUの画面共有には GVT-g/SR-IOV 等の別方式が必要です)。",
            );
        }
        return ("unsupported".to_string(), reason);
    }
    if is_intel_igpu {
        return (
            "ok-igpu-warning".to_string(),
            format!(
                "注意: {} はホストの起動VGA (Intel内蔵GPU) です。 \
                 有効化するとホストの画面出力が失われ、vfio-pci バインドに失敗する機種もあります \
                 (dmesg の 'probe ... failed with error -22' が出たら非対応)。",
                pci
            ),
        );
    }
    ("ok".to_string(), String::new())
}

/// app.py の _single_gpu_vm_status 相当。
/// xml が空文字列の場合は XML 検査をしない (Python の xml_str=None 時の
/// libvirt 取得は呼び出し側で済ませる前提)。
pub fn single_gpu_vm_status(name: &str, xml: &str, state: &Value) -> Value {
    let enabled_in_state = get_bool(state, "enabled") && get_str(state, "vm") == name;
    let pci_address = get_str(state, "pci_address").to_string();
    let mut attached_in_xml = false;
    if !xml.is_empty() {
        let blocks: Vec<HostdevBlock> = hostdev_blocks(xml)
            .into_iter()
            .filter(|b| b.is_pci)
            .collect();
        for b in &blocks {
            let d = if b.domain.is_empty() {
                "0x0000".to_string()
            } else {
                b.domain.clone()
            };
            let full = format!(
                "{:0>4}:{}:{}.{}",
                d.replace("0x", ""),
                b.bus.replace("0x", ""),
                b.slot.replace("0x", ""),
                b.function.replace("0x", "")
            );
            if !pci_address.is_empty() && full.to_lowercase() == pci_address.to_lowercase() {
                attached_in_xml = true;
                break;
            }
        }
        if pci_address.is_empty() {
            attached_in_xml = !blocks.is_empty();
        }
    }
    json!({
        "enabled": enabled_in_state,
        "attached_in_xml": attached_in_xml,
        "vm": name.clone(),
        "pci_address": pci_address,
        "state": state.clone(),
    })
}

// ---------- 単一GPU: ホスト設定 ----------

/// limine-entry-tool 用 drop-in を書く。(changed, details)
fn single_gpu_write_limine_dropin(extra_params: &[String]) -> (bool, Vec<String>) {
    let dropin_dir = Path::new("/etc/limine-entry-tool.d");
    let dropin_path = dropin_dir.join("vfio-single-gpu.conf");
    if !(which("limine-entry-tool") || Path::new("/usr/sbin/limine-entry-tool").is_file()) {
        return (false, vec!["limine-entry-tool が無いため drop-in は不要".to_string()]);
    }
    if let Err(e) = std::fs::create_dir_all(dropin_dir) {
        return (false, vec![format!("drop-in ディレクトリ作成失敗: {}", e)]);
    }
    let content = format!(
        "# single-gpu passthrough (vm-manage が自動生成)\n\
         # limine.conf は mkinitcpio/limine-mkinitcpio 実行時に再生成されるため、\n\
         # 直接編集ではなくこの drop-in で kernel cmdline を維持する。\n\
         KERNEL_CMDLINE[default]+={}\n",
        extra_params.join(" ")
    );
    let old = std::fs::read_to_string(&dropin_path).unwrap_or_default();
    if old == content {
        return (
            false,
            vec![format!("設定済み: {}", dropin_path.display())],
        );
    }
    match std::fs::write(&dropin_path, &content) {
        Ok(()) => (
            true,
            vec![format!(
                "作成/更新: {} ({})",
                dropin_path.display(),
                extra_params.join(" ")
            )],
        ),
        Err(e) => (false, vec![format!("drop-in 書き込み失敗: {}", e)]),
    }
}

/// initramfs 再構築 + limine エントリ再生成。(ok, details)
async fn single_gpu_rebuild_boot() -> (bool, Vec<String>) {
    let mut details = Vec::new();
    let mut builders: Vec<Vec<&str>> = Vec::new();
    if which("limine-mkinitcpio") || Path::new("/usr/sbin/limine-mkinitcpio").is_file() {
        builders.push(vec!["limine-mkinitcpio"]);
    }
    builders.push(vec!["mkinitcpio", "-P"]);
    let mut last_err = String::new();
    for cmd in builders {
        if !which(cmd[0]) {
            last_err = format!("{} が見つかりません", cmd.join(" "));
            continue;
        }
        let out = run_timeout(cmd[0], &cmd[1..], 1_200_000).await;
        let tail = tail_chars(&format!("{}{}", out.stdout, out.stderr), 800);
        if out.code == 0 {
            details.push(format!("ブート再構築: 成功 ({})", cmd.join(" ")));
            return (true, details);
        }
        last_err = format!(
            "{} rc={}: {}",
            cmd.join(" "),
            out.code,
            tail_chars(&tail, 300)
        );
    }
    details.push(format!(
        "ブート再構築: 失敗 ({})。手動で initramfs 再構築・再起動してください。",
        last_err
    ));
    (false, details)
}

/// Limine の全 kernel エントリの cmdline に不足パラメータを追記する。
/// (changed, details)
fn single_gpu_update_limine_cmdline(extra_params: &[String]) -> (bool, Vec<String>) {
    let mut details = Vec::new();
    let path = Path::new("/boot/limine.conf");
    if !path.is_file() {
        return (
            false,
            vec![format!("limine.conf が見つかりません: {}", path.display())],
        );
    }
    let original = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return (false, vec![format!("limine.conf 読み込み失敗: {}", e)]),
    };
    // splitlines(True) 相当: 改行を保持して分割
    let mut lines: Vec<String> = Vec::new();
    let mut rest = original.as_str();
    while !rest.is_empty() {
        match rest.find('\n') {
            Some(i) => {
                lines.push(rest[..=i].to_string());
                rest = &rest[i + 1..];
            }
            None => {
                lines.push(rest.to_string());
                break;
            }
        }
    }
    let mut changed = false;
    for line in lines.iter_mut() {
        let stripped = line.trim().to_string();
        if stripped.starts_with("cmdline:") {
            let idx = line.find("cmdline:").unwrap();
            let prefix = line[..idx + "cmdline:".len()].to_string();
            let cur = stripped["cmdline:".len()..].trim().to_string();
            let mut tokens: Vec<String> = cur.split_whitespace().map(|s| s.to_string()).collect();
            let mut added: Vec<String> = Vec::new();
            for p in extra_params {
                let key = p.split('=').next().unwrap_or("");
                if key == "vfio-pci.ids" {
                    let found = tokens
                        .iter()
                        .position(|t| t.starts_with("vfio-pci.ids="));
                    if let Some(pos) = found {
                        let cur_ids = tokens[pos]
                            .split_once('=')
                            .map(|(_, v)| v.to_string())
                            .unwrap_or_default();
                        let cur_list: Vec<&str> = cur_ids.split(',').collect();
                        let new_ids: Vec<&str> = p
                            .split_once('=')
                            .map(|(_, v)| v)
                            .unwrap_or("")
                            .split(',')
                            .filter(|x| !x.is_empty() && !cur_list.contains(x))
                            .collect();
                        if !new_ids.is_empty() {
                            tokens[pos] = format!("{},{}", tokens[pos], new_ids.join(","));
                            added.push(format!("vfio-pci.ids へ {} を追加", new_ids.join(",")));
                        }
                    } else {
                        tokens.push(p.clone());
                        added.push(p.clone());
                    }
                } else if !tokens
                    .iter()
                    .any(|t| t == p || t.starts_with(&format!("{}=", key)))
                {
                    tokens.push(p.clone());
                    added.push(p.clone());
                }
            }
            if !added.is_empty() {
                *line = format!("{} {}\n", prefix, tokens.join(" "));
                changed = true;
                details.push(format!("limine cmdline に追加: {}", added.join(", ")));
            }
        }
    }
    if !changed {
        return (
            false,
            vec!["kernel cmdline は既に設定済みのため変更なし".to_string()],
        );
    }
    let bak = format!(
        "{}.bak.{}",
        path.display(),
        chrono::Local::now().format("%Y%m%d%H%M%S")
    );
    match std::fs::copy(path, &bak).and_then(|_| std::fs::write(path, lines.concat())) {
        Ok(()) => {
            details.push(format!("バックアップ: {}", bak));
            (true, details)
        }
        Err(e) => (false, vec![format!("limine.conf 書き込み失敗: {}", e)]),
    }
}

/// vfio 関連のホスト設定を行う。(needs_reboot, details)
async fn single_gpu_ensure_host_config(gpu: &Value) -> (bool, Vec<String>) {
    let mut details: Vec<String> = Vec::new();
    let mut needs_reboot = false;
    let vfio_id = get_str(gpu, "vfio_id").to_string();

    // 設定ファイル1件分: (ディレクトリ, パス, 内容, 作成時メッセージ, 失敗時接頭辞)
    let files: Vec<(PathBuf, PathBuf, String, String, &str)> = vec![
        (
            PathBuf::from("/etc/modprobe.d"),
            PathBuf::from("/etc/modprobe.d/vfio-single-gpu.conf"),
            format!(
                "# single-gpu passthrough (vm-manage が自動生成)\n\
                 options vfio-pci ids={} disable_vga=1\n\
                 softdep virtio-pci pre: vfio-pci\n",
                vfio_id
            ),
            format!(
                "作成/更新: /etc/modprobe.d/vfio-single-gpu.conf (ids={})",
                vfio_id
            ),
            "modprobe 設定失敗",
        ),
        (
            PathBuf::from("/etc/modules-load.d"),
            PathBuf::from("/etc/modules-load.d/vfio.conf"),
            "vfio\nvfio_iommu_type1\nvfio_pci\n".to_string(),
            "作成/更新: /etc/modules-load.d/vfio.conf".to_string(),
            "modules-load 設定失敗",
        ),
        (
            PathBuf::from("/etc/mkinitcpio.conf.d"),
            PathBuf::from("/etc/mkinitcpio.conf.d/20-vfio-single-gpu.conf"),
            "MODULES+=(vfio vfio_pci vfio_iommu_type1)\n".to_string(),
            "作成/更新: /etc/mkinitcpio.conf.d/20-vfio-single-gpu.conf".to_string(),
            "mkinitcpio 設定失敗",
        ),
    ];
    for (dir, path, content, created_msg, fail_prefix) in files {
        let result = (|| -> Result<bool, std::io::Error> {
            std::fs::create_dir_all(&dir)?;
            let old = std::fs::read_to_string(&path).unwrap_or_default();
            if old != content {
                std::fs::write(&path, &content)?;
                Ok(true)
            } else {
                Ok(false)
            }
        })();
        match result {
            Ok(true) => {
                details.push(created_msg);
                needs_reboot = true;
            }
            Ok(false) => details.push(format!("設定済み: {}", path.display())),
            Err(e) => details.push(format!("{}: {}", fail_prefix, e)),
        }
    }

    // kernel cmdline (CPU ベンダで iommu パラメータを切替)
    let mut cpu_vendor = String::new();
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if line.starts_with("vendor_id") {
                if let Some((_, v)) = line.split_once(':') {
                    cpu_vendor = v.trim().to_lowercase();
                }
                break;
            }
        }
    }
    let iommu_params: Vec<String> = if cpu_vendor.contains("amd") {
        vec!["amd_iommu=on".into(), "iommu=pt".into()]
    } else if cpu_vendor.contains("intel") {
        vec!["intel_iommu=on".into(), "iommu=pt".into()]
    } else {
        vec!["amd_iommu=on".into(), "intel_iommu=on".into(), "iommu=pt".into()]
    };
    let mut extra = iommu_params;
    extra.push(format!("vfio-pci.ids={}", vfio_id));
    let (dropin_changed, d_drop) = single_gpu_write_limine_dropin(&extra);
    details.extend(d_drop);
    if dropin_changed {
        needs_reboot = true;
    }
    let (changed, d) = single_gpu_update_limine_cmdline(&extra);
    details.extend(d);
    if changed {
        needs_reboot = true;
    }
    // initramfs 再構築 + limine エントリ再生成 (設定変更時のみ)
    if needs_reboot {
        let (ok, d) = single_gpu_rebuild_boot().await;
        details.extend(d);
        if ok {
            match std::fs::read_to_string("/boot/limine.conf") {
                Ok(lim) => {
                    if lim.contains("vfio-pci.ids=") {
                        details.push(
                            "確認: 再生成後の limine.conf に vfio-pci.ids が含まれています"
                                .to_string(),
                        );
                    } else {
                        details.push(
                            "注意: 再生成後の limine.conf に vfio-pci.ids が見当たりません (要確認)"
                                .to_string(),
                        );
                    }
                }
                Err(e) => details.push(format!("limine.conf 確認失敗: {}", e)),
            }
        }
    } else {
        details.push("initramfs 再構築: 不要 (設定変更なし)".to_string());
    }
    (needs_reboot, details)
}

/// VM 起動/停止時に GPU を剥がし・戻す libvirt qemu フックを作成する。
fn single_gpu_write_hook(vm_name: &str, gpu: &Value) -> (bool, String) {
    use std::os::unix::fs::PermissionsExt;
    let pci = get_str(gpu, "pci_address");
    let nodedev = get_str(gpu, "nodedev");
    let vfio_id = get_str(gpu, "vfio_id");
    let hook_dir = Path::new("/etc/libvirt/hooks");
    let hook_path = hook_dir.join("qemu");
    if let Err(e) = std::fs::create_dir_all(hook_dir) {
        return (false, format!("フックディレクトリ作成失敗: {}", e));
    }
    let script = format!(
        r#"#!/bin/bash
# single-gpu passthrough hook (vm-manage が自動生成)
# 対象VM: {vm_name} / GPU: {pci} ({vfio_id})
OBJECT="$1"
OPERATION="$2"
SUBOP="$3"
EXTRA="$4"
TARGET_VM="{vm_name}"
GPU_PCI="{pci}"
GPU_NODEDEV="{nodedev}"
if [ "$OBJECT" != "$TARGET_VM" ]; then
  exit 0
fi
log() {{ logger -t single-gpu-hook "$1"; echo "$1" >> /var/log/single-gpu-hook.log; }}
detach_gpu() {{
  log "detaching $GPU_PCI for $TARGET_VM"
  # フレームバッファ/VTconsole を剥がす (存在するものだけ)
  echo 0 > /sys/class/vtconsole/vtcon0/bind 2>/dev/null || true
  echo 0 > /sys/class/vtconsole/vtcon1/bind 2>/dev/null || true
  echo efi-framebuffer.0 > /sys/bus/platform/drivers/efi-framebuffer/unbind 2>/dev/null || true
  # ディスプレイマネージャ停止 (存在すれば)
  for dm in sddm gdm lightdm lxdm xdm; do
    if systemctl is-active --quiet "$dm" 2>/dev/null; then
      systemctl stop "$dm" 2>/dev/null || true
    fi
  done
  sleep 1
  # ドライバから切り離して vfio-pci へ
  virsh nodedev-detach "$GPU_NODEDEV" 2>/dev/null || true
  modprobe vfio-pci 2>/dev/null || true
}}
attach_gpu() {{
  log "re-attaching $GPU_PCI after $TARGET_VM"
  virsh nodedev-reattach "$GPU_NODEDEV" 2>/dev/null || true
  echo 1 > /sys/class/vtconsole/vtcon0/bind 2>/dev/null || true
  echo 1 > /sys/class/vtconsole/vtcon1/bind 2>/dev/null || true
  echo efi-framebuffer.0 > /sys/bus/platform/drivers/efi-framebuffer/bind 2>/dev/null || true
  for dm in sddm gdm lightdm lxdm xdm; do
    if systemctl is-enabled --quiet "$dm" 2>/dev/null; then
      systemctl start "$dm" 2>/dev/null || true
      break
    fi
  done
}}
case "$OPERATION" in
  prepare|migrate|restore)
    if [ "$SUBOP" = "begin" ] || [ -z "$SUBOP" ]; then
      detach_gpu
    fi
    ;;
  release|stopped)
    if [ "$SUBOP" = "end" ] || [ -z "$SUBOP" ] || [ "$OPERATION" = "stopped" ]; then
      attach_gpu
    fi
    ;;
esac
exit 0
"#
    );
    let old = std::fs::read_to_string(&hook_path).unwrap_or_default();
    match std::fs::write(&hook_path, &script) {
        Ok(()) => {
            let _ = std::fs::set_permissions(
                &hook_path,
                std::fs::Permissions::from_mode(0o755),
            );
            // NOTE: qemu フックは都度読み込まれるため libvirtd 再起動は不要
            // (再起動すると自サービスごと停止してリクエストが切断される)。
            let action = if old.is_empty() { "作成" } else { "更新" };
            (
                true,
                format!(
                    "{}: {} (対象VM={}, GPU={})",
                    action,
                    hook_path.display(),
                    vm_name,
                    pci
                ),
            )
        }
        Err(e) => (false, format!("フック書き込み失敗: {}", e)),
    }
}

/// VM 定義に GPU hostdev を追加する (VM 停止中のみ)。既存の同アドレスは置換。
async fn single_gpu_attach_xml(vm_name: &str, gpu: &Value) -> (bool, String) {
    let pci = get_str(gpu, "pci_address").to_string();
    let parsed = match parse_pci(&pci) {
        Some(p) => p,
        None => return (false, format!("PCIアドレス形式が不正: {}", pci)),
    };
    let mut group = get_str(gpu, "iommu_group").to_string();
    if group.is_empty() {
        group = single_gpu_gpu_iommu_group(&pci);
    }
    if group.is_empty() {
        return (
            false,
            format!(
                "対象GPU {} はIOMMUグループに属していないためVFIOパススルーできません。 \
                 BIOS/UEFI で VT-d (Intel) / AMD-Vi (AMD) が有効か確認してください。 \
                 この状態でVM定義に割り当てても、起動時に \
                 'VFIO PCI device assignment is not supported by the host' で失敗します。",
                pci
            ),
        );
    }
    let (domain, bus, slot, func) = parsed;
    let domain_x = format!("0x{:04x}", domain);
    let bus_x = format!("0x{:02x}", bus);
    let slot_x = format!("0x{:02x}", slot);
    let func_x = format!("0x{:x}", func);

    let xml_str = match virsh(&["dumpxml", vm_name]).await {
        Ok(x) => x,
        Err(_) => return (false, format!("VM '{}' が見つかりません", vm_name)),
    };
    match vm_is_active(vm_name).await {
        Ok(true) => return (false, "VMを停止してから有効化してください".to_string()),
        Ok(false) => {}
        Err(e) => return (false, format!("VM定義更新失敗: {}", e)),
    }
    if !xml_str.contains("</devices>") && find_open_tag(&xml_str, "devices").is_none() {
        return (false, "VM XMLに <devices> がありません".to_string());
    }
    // 同じGPUの既存 hostdev を除去 (重複防止)
    let (mut new_xml, removed) = remove_hostdevs(&xml_str, |b| {
        b.bus.to_lowercase() == bus_x
            && b.slot.to_lowercase() == slot_x
            && b.function.to_lowercase() == func_x
    });
    // 同スロットの他機能 (.1 等) も一緒に渡す
    let base_slot = format!("0000:{:02x}:{:02x}", bus, slot);
    let mut extra_funcs: Vec<String> = Vec::new();
    for dev_path in pci_devices() {
        let name = dev_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with(&format!("{}.", base_slot)) && name != pci {
            // class が読めるものだけ対象 (Python と同じ)
            if std::fs::read_to_string(dev_path.join("class")).is_ok() {
                let fn_part = name.rsplit('.').next().unwrap_or("").to_string();
                extra_funcs.push(fn_part.clone());
                let fn_x = format!("0x{}", fn_part);
                let (xml2, _) = remove_hostdevs(&new_xml, |b| {
                    b.bus.to_lowercase() == bus_x
                        && b.slot.to_lowercase() == slot_x
                        && b.function.to_lowercase() == fn_x
                });
                new_xml = xml2;
            }
        }
    }
    extra_funcs.sort();
    extra_funcs.dedup();
    let mut funcs = vec![func_x.clone()];
    for f in &extra_funcs {
        funcs.push(format!("0x{}", f));
    }
    let mut snippet = String::new();
    for fx in &funcs {
        snippet.push_str(&format!(
            "<hostdev mode='subsystem' type='pci' managed='yes'>\
             <driver name='vfio'/>\
             <source><address domain='{}' bus='{}' slot='{}' function='{}'/></source>\
             </hostdev>",
            domain_x, bus_x, slot_x, fx
        ));
    }
    new_xml = match insert_into_devices(&new_xml, &snippet) {
        Some(x) => x,
        None => return (false, "VM XMLに <devices> がありません".to_string()),
    };
    new_xml = ensure_kvm_hidden_ioapic(&new_xml);
    match define_xml(&new_xml).await {
        Ok(()) => (
            true,
            format!(
                "VM定義にGPU hostdev を追加: {} (+同スロット機能 {}件、重複除去 {}件)",
                pci,
                funcs.len() - 1,
                removed
            ),
        ),
        Err(msg) => {
            if msg.contains("VFIO PCI device assignment is not supported") {
                (
                    false,
                    format!(
                        "VM定義更新失敗: ホストがVFIO PCI割当に未対応です \
                         (IOMMUグループなし等)。BIOS/UEFI で VT-d / AMD-Vi を有効化し、 \
                         kernel cmdline の iommu パラメータ適用後にホストを再起動してから \
                         再度有効化してください。詳細: {}",
                        msg
                    ),
                )
            } else {
                (false, format!("VM定義更新失敗: {}", msg))
            }
        }
    }
}

/// VM 定義から単一GPU hostdev を除去する (VM 停止中のみ)。
async fn single_gpu_detach_xml(vm_name: &str, pci_address: &str) -> (bool, String) {
    let xml_str = match virsh(&["dumpxml", vm_name]).await {
        Ok(x) => x,
        Err(_) => return (false, format!("VM '{}' が見つかりません", vm_name)),
    };
    match vm_is_active(vm_name).await {
        Ok(true) => return (false, "VMを停止してから無効化してください".to_string()),
        Ok(false) => {}
        Err(e) => return (false, format!("VM定義更新失敗: {}", e)),
    }
    if find_open_tag(&xml_str, "devices").is_none() {
        return (false, "VM XMLに <devices> がありません".to_string());
    }
    let (new_xml, removed) = if !pci_address.is_empty() {
        match parse_pci(pci_address) {
            Some((_, bus, slot, _)) => {
                let bus_x = format!("0x{:02x}", bus);
                let slot_x = format!("0x{:02x}", slot);
                remove_hostdevs(&xml_str, |b| {
                    b.bus.to_lowercase() == bus_x && b.slot.to_lowercase() == slot_x
                })
            }
            None => (xml_str.clone(), 0),
        }
    } else {
        remove_hostdevs(&xml_str, |_| true)
    };
    if removed == 0 {
        return (true, "除去対象のGPU hostdev はありませんでした".to_string());
    }
    match define_xml(&new_xml).await {
        Ok(()) => (
            true,
            format!("VM定義からGPU hostdev を除去: {}件", removed),
        ),
        Err(e) => (false, format!("VM定義更新失敗: {}", e)),
    }
}

// ---------- 単一GPU: ルート ----------

async fn api_host_gpus() -> Response {
    json_ok(json!({
        "gpus": get_host_gpus().await,
        "host": single_gpu_check_host(),
    }))
}

async fn api_single_gpu_status(AxumPath(name): AxumPath<String>) -> Response {
    let xml_str = match virsh(&["dumpxml", &name]).await {
        Ok(x) => x,
        Err(_) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("VM '{}' が見つかりません", name),
            );
        }
    };
    let state = single_gpu_load_state();
    json_ok(json!({
        "status": single_gpu_vm_status(&name, &xml_str, &state),
        "gpus": get_host_gpus().await,
        "host": single_gpu_check_host(),
    }))
}

async fn api_single_gpu_set(AxumPath(name): AxumPath<String>, body: Bytes) -> Response {
    let data = json_body(&body);
    let action = get_str(&data, "action").trim().to_lowercase();
    let req_addr = get_str(&data, "pci_address").trim().to_string();
    if action != "enable" && action != "disable" {
        return json_err(
            StatusCode::BAD_REQUEST,
            "action は enable/disable を指定してください",
        );
    }
    let gpus_val = get_host_gpus().await;
    let gpus: Vec<Value> = gpus_val.as_array().cloned().unwrap_or_default();
    if gpus.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ホストにGPUが見つかりません (VGAクラス devices なし)",
        );
    }
    let gpu: Value = if !req_addr.is_empty() {
        match gpus.iter().find(|g| {
            get_str(g, "pci_address").to_lowercase() == req_addr.to_lowercase()
                || get_str(g, "short").to_lowercase() == req_addr.to_lowercase()
        }) {
            Some(g) => g.clone(),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("指定GPUが見つかりません: {}", req_addr),
                );
            }
        }
    } else {
        // 既定: boot_vga のもの、なければ最初の1つ (単一GPU想定)
        gpus.iter()
            .find(|g| get_bool(g, "boot_vga"))
            .cloned()
            .unwrap_or_else(|| gpus[0].clone())
    };
    let gpu_pci = get_str(&gpu, "pci_address").to_string();
    let mut details: Vec<String> = Vec::new();

    if action == "enable" {
        if gpus.len() == 1 {
            details.push(format!(
                "注意: ホストGPUは1つだけです ({} {})。有効化するとホストの画面出力が失われます。SSH等での操作を推奨します。",
                gpu_pci,
                get_str(&gpu, "description")
            ));
        }
        // VM存在確認
        if virsh(&["dumpxml", &name]).await.is_err() {
            // libvirtd 停止と VM 不在を区別する
            if virsh(&["list", "--all", "--name"]).await.is_err() {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "libvirtへの接続に失敗しました",
                );
            }
            return json_err(
                StatusCode::NOT_FOUND,
                format!("VM '{}' が見つかりません", name),
            );
        }
        match vm_is_active(&name).await {
            Ok(true) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "VMを停止してから有効化してください (強制パススルーは停止中のみ設定可能)",
                );
            }
            Ok(false) => {}
            Err(e) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("libvirtへの接続に失敗しました: {}", e),
                );
            }
        }
        // プリフライト検査 (IOMMU / iGPU)。不可ならVM定義を壊さない。
        let host_info = single_gpu_check_host();
        let (pf_status, pf_msg) = single_gpu_preflight(&gpu, &host_info);
        if pf_status == "reboot-required" {
            let (needs_reboot_host, d1) = single_gpu_ensure_host_config(&gpu).await;
            details.extend(d1);
            details.push(pf_msg);
            single_gpu_save_state(&json!({
                "enabled": false,
                "pending": true,
                "vm": name.clone(),
                "pci_address": gpu_pci.clone(),
                "vfio_id": get_str(&gpu, "vfio_id"),
                "nodedev": get_str(&gpu, "nodedev"),
            }));
            single_gpu_log(&format!(
                "単一GPU強制パススルー有効化 (VM={}, GPU={}): \
                 IOMMU未有効のためホスト設定のみ適用 (VM割当は再起動後に再実行)\n{}",
                name,
                gpu_pci,
                details
                    .iter()
                    .map(|x| format!("- {}", x))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            return json_ok(json!({
                "success": true,
                "enabled": false,
                "pending": true,
                "needs_reboot": needs_reboot_host,
                "gpu": gpu,
                "details": details,
            }));
        }
        if pf_status == "unsupported" {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": pf_msg, "details": details })),
            )
                .into_response();
        }
        if pf_status == "ok-igpu-warning" {
            details.push(pf_msg);
        }
        // 1. ホスト設定
        let (needs_reboot_host, d1) = single_gpu_ensure_host_config(&gpu).await;
        details.extend(d1);
        // 2. フック
        let (ok_hook, d2) = single_gpu_write_hook(&name, &gpu);
        details.push(d2.clone());
        if !ok_hook {
            single_gpu_log(&format!(
                "単一GPU強制パススルー有効化 (VM={}, GPU={}): フック失敗\n{}",
                name,
                gpu_pci,
                details
                    .iter()
                    .map(|x| format!("- {}", x))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({ "error": d2, "details": details })),
            )
                .into_response();
        }
        // 3. VM定義
        let (ok_xml, d3) = single_gpu_attach_xml(&name, &gpu).await;
        details.push(d3.clone());
        if !ok_xml {
            single_gpu_log(&format!(
                "単一GPU強制パススルー有効化 (VM={}, GPU={}): VM定義失敗\n{}",
                name,
                gpu_pci,
                details
                    .iter()
                    .map(|x| format!("- {}", x))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": d3, "details": details })),
            )
                .into_response();
        }
        single_gpu_save_state(&json!({
            "enabled": true,
            "vm": name.clone(),
            "pci_address": gpu_pci.clone(),
            "vfio_id": get_str(&gpu, "vfio_id"),
            "nodedev": get_str(&gpu, "nodedev"),
        }));
        single_gpu_log(&format!(
            "単一GPU強制パススルー有効化 (VM={}, GPU={} {} / ids={})\n{}\n- needs_reboot={}{}",
            name,
            gpu_pci,
            get_str(&gpu, "description"),
            get_str(&gpu, "vfio_id"),
            details
                .iter()
                .map(|x| format!("- {}", x))
                .collect::<Vec<_>>()
                .join("\n"),
            needs_reboot_host,
            if needs_reboot_host {
                "\n- ホスト再起動が必要です (kernel cmdline / initramfs 変更のため)"
            } else {
                "\n- 再起動不要"
            }
        ));
        json_ok(json!({
            "success": true,
            "enabled": true,
            "needs_reboot": needs_reboot_host,
            "gpu": gpu,
            "details": details,
        }))
    } else {
        let state = single_gpu_load_state();
        let pci = if get_str(&state, "vm") == name {
            get_str(&state, "pci_address").to_string()
        } else {
            req_addr.clone()
        };
        let (ok_xml, d1) = single_gpu_detach_xml(&name, &pci).await;
        details.push(d1.clone());
        if !ok_xml {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": d1, "details": details })),
            )
                .into_response();
        }
        single_gpu_save_state(&json!({
            "enabled": false,
            "vm": name.clone(),
            "pci_address": pci.clone(),
        }));
        single_gpu_log(&format!(
            "単一GPU強制パススルー無効化 (VM={}, GPU={})\n{}",
            name,
            pci,
            details
                .iter()
                .map(|x| format!("- {}", x))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        json_ok(json!({
            "success": true,
            "enabled": false,
            "details": details,
        }))
    }
}

// ---------- SR-IOV (Intel iGPU) ----------

const SRIOV_UNIT_NAME: &str = "intel-i915-sriov.service";
const SRIOV_UNIT_PATH: &str = "/etc/systemd/system/intel-i915-sriov.service";
const SRIOV_REPO: &str = "strongtz/i915-sriov-dkms";

/// root 権限が必要なコマンドを実行する (非 root 時は sudo -n を前置)。
/// input_text がある場合は stdin へ流す。タイムアウト時は kill する。
async fn sriov_run(cmd: &[&str], timeout_secs: u64, input_text: Option<&str>) -> CmdOut {
    use tokio::io::AsyncWriteExt;
    let mut full: Vec<String> = Vec::new();
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        full.push("sudo".to_string());
        full.push("-n".to_string());
    }
    full.extend(cmd.iter().map(|s| s.to_string()));
    let mut command = tokio::process::Command::new(&full[0]);
    command
        .args(&full[1..])
        .env("LC_ALL", "C")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if input_text.is_some() {
        command.stdin(std::process::Stdio::piped());
    }
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdOut {
                code: -1,
                stdout: String::new(),
                stderr: format!("{}: {}", full[0], e),
            };
        }
    };
    if let Some(text) = input_text {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    }
    match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs.max(1)),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => CmdOut {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        },
        Ok(Err(e)) => CmdOut {
            code: -1,
            stdout: String::new(),
            stderr: e.to_string(),
        },
        Err(_) => CmdOut {
            code: -1,
            stdout: String::new(),
            stderr: format!("Command timed out: {}", full.join(" ")),
        },
    }
}

/// ファイルへ書き込む。権限不足時は sudo tee 経由で試みる。(ok, msg)
async fn sriov_write_file(path: &str, content: &str) -> (bool, String) {
    let parent = Path::new(path).parent();
    let direct = (|| -> Result<(), std::io::Error> {
        if let Some(p) = parent {
            if !p.as_os_str().is_empty() {
                std::fs::create_dir_all(p)?;
            }
        }
        std::fs::write(path, content)
    })();
    match direct {
        Ok(()) => (true, format!("書き込み: {}", path)),
        Err(e) => {
            let r = sriov_run(&["tee", path], 30, Some(content)).await;
            if r.code == 0 {
                (true, format!("書き込み (sudo): {}", path))
            } else {
                (
                    false,
                    format!(
                        "書き込み失敗: {} ({} / {})",
                        path,
                        e,
                        tail_chars(r.stderr.trim(), 200)
                    ),
                )
            }
        }
    }
}

/// SR-IOV キャパビティを持つ Intel VGA の物理関数 (PF)。無ければ None。
fn sriov_find_pf() -> Option<Value> {
    for dev_path in pci_devices() {
        let total = read_trim(&dev_path.join("sriov_totalvfs"));
        let total_n: i64 = match total.parse() {
            Ok(n) if n > 0 => n,
            _ => continue,
        };
        let vendor = read_trim(&dev_path.join("vendor")).to_lowercase();
        if vendor != "0x8086" && vendor != "8086" {
            continue;
        }
        let class_code = read_trim(&dev_path.join("class")).to_lowercase();
        if !class_code.is_empty() && !class_code.starts_with("0x03") {
            continue;
        }
        let addr = dev_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let driver = std::fs::read_link(dev_path.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        let numvfs_raw = read_trim(&dev_path.join("sriov_numvfs"));
        return Some(json!({
            "pci_address": addr,
            "short": if let Some(rest) = addr.strip_prefix("0000:") { rest.to_string() } else { addr.clone() },
            "vendor_id": read_trim(&dev_path.join("vendor")).to_lowercase().replace("0x", ""),
            "product_id": read_trim(&dev_path.join("device")).to_lowercase().replace("0x", ""),
            "driver": driver,
            "total_vfs": total_n,
            "num_vfs": numvfs_raw.parse::<i64>().unwrap_or(0),
            "sysfs_numvfs": dev_path.join("sriov_numvfs").to_string_lossy(),
            "iommu_group": single_gpu_gpu_iommu_group(&addr),
        }));
    }
    None
}

fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// SR-IOV 対応 DKMS ドライバの導入状態。
async fn sriov_driver_state() -> Value {
    let kver = kernel_release();
    let mut dkms_installed = false;
    let mut dkms_registered = false;
    let mut running_kernel_installed = false;
    let out = run_timeout("dkms", &["status"], 30_000).await;
    let dkms_status = out.stdout.trim().to_string();
    for line in dkms_status.lines() {
        if !line.contains("i915-sriov") {
            continue;
        }
        dkms_registered = true;
        if line.contains(": installed") {
            dkms_installed = true;
            if !kver.is_empty() && line.contains(&kver) {
                running_kernel_installed = true;
            }
        }
    }
    let out = run_timeout("modinfo", &["-n", "i915"], 15_000).await;
    let module_file = out.stdout.trim().to_string();
    let module_is_dkms = module_file.contains("dkms");
    json!({
        "dkms_installed": dkms_installed,
        "dkms_registered": dkms_registered,
        "running_kernel_installed": running_kernel_installed,
        "dkms_status": dkms_status,
        "module_file": module_file,
        "module_is_dkms": module_is_dkms,
        "kernel_release": kver,
        "ready": running_kernel_installed && module_is_dkms,
    })
}

/// intel-i915-sriov.service の登録状態。
async fn sriov_unit_state() -> Value {
    let installed = Path::new(SRIOV_UNIT_PATH).is_file();
    if !installed {
        return json!({
            "installed": false,
            "enabled": false,
            "active": false,
            "configured_numvfs": Value::Null,
        });
    }
    let content = read_trim(Path::new(SRIOV_UNIT_PATH));
    let mut configured: Value = Value::Null;
    // echo\s+(\d+)\s*>\s*/sys/bus/pci/devices/[^/\s]+/sriov_numvfs
    for (i, _) in content.match_indices("echo") {
        let rest = content[i + 4..].trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            continue;
        }
        let after = rest[digits.len()..].trim_start();
        if let Some(after_gt) = after.strip_prefix('>') {
            let target = after_gt.trim_start();
            if target.starts_with("/sys/bus/pci/devices/")
                && target.contains("/sriov_numvfs")
            {
                if let Ok(n) = digits.parse::<i64>() {
                    configured = json!(n);
                    break;
                }
            }
        }
    }
    let out = run_timeout("systemctl", &["is-enabled", SRIOV_UNIT_NAME], 15_000).await;
    let enabled = out.code == 0;
    let out = run_timeout("systemctl", &["is-active", SRIOV_UNIT_NAME], 15_000).await;
    let active = out.stdout.trim() == "active";
    json!({
        "installed": true,
        "enabled": enabled,
        "active": active,
        "configured_numvfs": configured,
    })
}

/// PF 配下の VF (physfn が PF のデバイス) 一覧。
fn sriov_list_vfs(pf_addr: &str) -> Vec<Value> {
    let mut vfs = Vec::new();
    for dev_path in pci_devices() {
        let physfn_link = dev_path.join("physfn");
        if std::fs::symlink_metadata(&physfn_link)
            .map(|m| !m.file_type().is_symlink())
            .unwrap_or(true)
        {
            continue;
        }
        match std::fs::read_link(&physfn_link) {
            Ok(target) => {
                let base = target
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                if base != pf_addr {
                    continue;
                }
            }
            Err(_) => continue,
        }
        let addr = dev_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let driver = std::fs::read_link(dev_path.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_default();
        vfs.push(json!({
            "pci_address": addr,
            "short": if let Some(rest) = addr.strip_prefix("0000:") { rest.to_string() } else { addr.clone() },
            "driver": driver,
            "vendor_id": read_trim(&dev_path.join("vendor")).to_lowercase().replace("0x", ""),
            "product_id": read_trim(&dev_path.join("device")).to_lowercase().replace("0x", ""),
            "assigned_vm": Value::Null,
        }));
    }
    vfs
}

/// VF の PCI アドレス -> (VM名, 稼働中か) を全ドメインから集める。
async fn sriov_assigned_map() -> BTreeMap<String, (String, bool)> {
    let mut assigned = BTreeMap::new();
    let names = match virsh(&["list", "--all", "--name"]).await {
        Ok(out) => out,
        Err(_) => return assigned,
    };
    for name in names.lines().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let is_active = vm_is_active(name).await.unwrap_or(false);
        let xml = match virsh(&["dumpxml", name]).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        for b in hostdev_blocks(&xml) {
            if !b.is_pci {
                continue;
            }
            let parse_hex = |s: &str, default: &str| -> Option<u32> {
                let v = if s.is_empty() { default } else { s };
                u32::from_str_radix(v.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
            };
            if let (Some(d), Some(bus), Some(slot), Some(func)) = (
                parse_hex(&b.domain, "0x0000"),
                parse_hex(&b.bus, "0x0"),
                parse_hex(&b.slot, "0x0"),
                parse_hex(&b.function, "0x0"),
            ) {
                let addr = format!("{:04x}:{:02x}:{:02x}.{:x}", d, bus, slot, func);
                assigned.insert(addr, (name.to_string(), is_active));
            }
        }
    }
    assigned
}

async fn sriov_status() -> Value {
    let pf = match sriov_find_pf() {
        Some(p) => p,
        None => {
            return json!({
                "supported": false,
                "message": "SR-IOV 対応の Intel iGPU (PF) が見つかりません。Iris Xe 世代以降の Intel 内蔵GPUで利用できます。",
                "pf": Value::Null,
                "driver": sriov_driver_state().await,
                "systemd": {
                    "installed": false,
                    "enabled": false,
                    "active": false,
                    "configured_numvfs": Value::Null,
                },
                "vfs": [],
            });
        }
    };
    let assigned = sriov_assigned_map().await;
    let mut vfs = sriov_list_vfs(get_str(&pf, "pci_address"));
    for vf in vfs.iter_mut() {
        let addr = get_str(vf, "pci_address").to_string();
        if let Some((vm, active)) = assigned.get(&addr) {
            vf["assigned_vm"] = json!(vm);
            vf["assigned_active"] = json!(active);
        }
    }
    // 現在の num_vfs を再取得
    let mut pf = pf;
    let numvfs_raw = read_trim(Path::new(get_str(&pf, "sysfs_numvfs")));
    if let Ok(n) = numvfs_raw.parse::<i64>() {
        pf["num_vfs"] = json!(n);
    }
    json!({
        "supported": true,
        "message": "",
        "pf": pf,
        "driver": sriov_driver_state().await,
        "systemd": sriov_unit_state().await,
        "vfs": vfs,
        "host": single_gpu_check_host(),
    })
}

/// sriov_numvfs へ書き込み VF 数を変更する。(ok, message)
async fn sriov_set_numvfs(count_val: Option<&Value>) -> (bool, String) {
    let pf = match sriov_find_pf() {
        Some(p) => p,
        None => {
            return (
                false,
                "SR-IOV 対応の Intel iGPU (PF) が見つかりません".to_string(),
            );
        }
    };
    let count = match py_int(count_val) {
        Some(c) => c,
        None => return (false, "VF 数が不正です".to_string()),
    };
    let total_vfs = pf.get("total_vfs").and_then(|v| v.as_i64()).unwrap_or(0);
    if count < 0 || count > total_vfs {
        return (
            false,
            format!("VF 数は 0〜{} の範囲で指定してください", total_vfs),
        );
    }
    let num_vfs = pf.get("num_vfs").and_then(|v| v.as_i64()).unwrap_or(0);
    if count < num_vfs {
        // 消える VF が VM に割り当てられていたら中断する
        let assigned = sriov_assigned_map().await;
        let mut doomed: Vec<String> = Vec::new();
        for vf in sriov_list_vfs(get_str(&pf, "pci_address")) {
            let addr = get_str(&vf, "pci_address").to_string();
            if let Some(parsed) = parse_pci(&addr) {
                if (parsed.3 as i64) > count {
                    if let Some((vm, _)) = assigned.get(&addr) {
                        doomed.push(format!("{} (VM: {})", addr, vm));
                    }
                }
            }
        }
        if !doomed.is_empty() {
            return (
                false,
                format!(
                    "VF を減らすと割り当て中の VF が消えてしまいます。先に割り当てを解除してください: {}",
                    doomed.join(", ")
                ),
            );
        }
    }
    let script = format!("echo {} > {}", count, get_str(&pf, "sysfs_numvfs"));
    let r = sriov_run(&["sh", "-c", &script], 60, None).await;
    if r.code != 0 {
        return (
            false,
            format!(
                "sriov_numvfs への書き込みに失敗しました (rc={}: {})。\
                 SR-IOV 対応ドライバ (i915-sriov-dkms) の導入とホスト再起動が必要です。",
                r.code,
                tail_chars(r.stderr.trim(), 300)
            ),
        );
    }
    let actual = read_trim(Path::new(get_str(&pf, "sysfs_numvfs")));
    if actual.parse::<i64>().ok() != Some(count) {
        return (
            false,
            format!(
                "VF 数の反映を確認できません (書き込み値={}, 現在値={})。ドライバの導入と再起動が必要です。",
                count,
                if actual.is_empty() { "不明".to_string() } else { actual }
            ),
        );
    }
    (true, format!("VF 数を {} に設定しました", count))
}

fn sriov_unit_content(pf_addr: &str, count: i64) -> String {
    let path = format!("/sys/bus/pci/devices/{}/sriov_numvfs", pf_addr);
    format!(
        "[Unit]\n\
         Description=Intel iGPU SR-IOV VF setup (VM Manager)\n\
         After=systemd-modules-load.service\n\
         ConditionPathExists={path}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart=/bin/sh -c 'for i in $(seq 1 25); do [ -e {path} ] && break; sleep 0.2; done; echo {count} > {path}'\n\
         ExecStop=/bin/sh -c 'echo 0 > {path}'\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// systemd サービスを登録 (有効化 + 起動) する。(ok, details)
async fn sriov_systemd_install(count_val: Option<&Value>) -> (bool, Vec<String>) {
    let mut details: Vec<String> = Vec::new();
    let pf = match sriov_find_pf() {
        Some(p) => p,
        None => {
            return (
                false,
                vec!["SR-IOV 対応の Intel iGPU (PF) が見つかりません".to_string()],
            );
        }
    };
    let count = match py_int(count_val) {
        Some(c) => c,
        None => return (false, vec!["VF 数が不正です".to_string()]),
    };
    let total_vfs = pf.get("total_vfs").and_then(|v| v.as_i64()).unwrap_or(0);
    if count < 0 || count > total_vfs {
        return (
            false,
            vec![format!("VF 数は 0〜{} の範囲で指定してください", total_vfs)],
        );
    }
    let unit = sriov_unit_state().await;
    if get_bool(&unit, "active") {
        // 稼働中 VM が VF 使用中なら ExecStop (VF全消去) を伴う restart を止める
        let assigned = sriov_assigned_map().await;
        let running: Vec<String> = assigned
            .iter()
            .filter(|(_, (_, act))| *act)
            .map(|(a, (n, _))| format!("{} (VM: {})", a, n))
            .collect();
        if !running.is_empty() {
            return (
                false,
                vec![format!(
                    "稼働中のVMが SR-IOV VF を使用しているため、登録内容を変更できません。\
                     VMを停止してから行ってください: {}",
                    running.join(", ")
                )],
            );
        }
    }
    let (ok, msg) = sriov_write_file(
        SRIOV_UNIT_PATH,
        &sriov_unit_content(get_str(&pf, "pci_address"), count),
    )
    .await;
    details.push(msg);
    if !ok {
        return (false, details);
    }
    for cmd in [
        vec!["systemctl", "daemon-reload"],
        vec!["systemctl", "enable", SRIOV_UNIT_NAME],
    ] {
        let r = sriov_run(&cmd, 60, None).await;
        if r.code != 0 {
            details.push(format!(
                "{} 失敗 (rc={}): {}",
                cmd.join(" "),
                r.code,
                tail_chars(r.stderr.trim(), 200)
            ));
            return (false, details);
        }
    }
    details.push(format!(
        "systemd 登録・有効化: {} (VF={})",
        SRIOV_UNIT_NAME, count
    ));
    let r = sriov_run(&["systemctl", "restart", SRIOV_UNIT_NAME], 90, None).await;
    if r.code == 0 {
        details.push(
            "サービスを開始しました (VFを作成済みで、再起動後も自動作成されます)".to_string(),
        );
    } else {
        details.push(format!(
            "サービスの開始に失敗しました (rc={}: {})。\
             SR-IOV 対応ドライバの導入とホスト再起動が先に必要です (登録自体は済んでいます)",
            r.code,
            tail_chars(r.stderr.trim(), 300)
        ));
    }
    (true, details)
}

/// systemd サービスの登録を解除し VF を無効化する。(ok, details)
async fn sriov_systemd_remove() -> (bool, Vec<String>) {
    let mut details: Vec<String> = Vec::new();
    let assigned = sriov_assigned_map().await;
    if !assigned.is_empty() {
        let lst = assigned
            .iter()
            .map(|(a, (n, _))| format!("{} (VM: {})", a, n))
            .collect::<Vec<_>>()
            .join(", ");
        return (
            false,
            vec![format!(
                "VF が VM に割り当てられているため解除できません。先に割り当てを解除してください: {}",
                lst
            )],
        );
    }
    let r = sriov_run(
        &["systemctl", "disable", "--now", SRIOV_UNIT_NAME],
        90,
        None,
    )
    .await;
    if r.code == 0 {
        details.push("サービスを停止・無効化しました (VFは0に戻りました)".to_string());
    } else {
        details.push(format!(
            "サービスの停止に失敗しました (rc={}): {}",
            r.code,
            tail_chars(r.stderr.trim(), 200)
        ));
    }
    if Path::new(SRIOV_UNIT_PATH).is_file() {
        let r = sriov_run(&["rm", "-f", SRIOV_UNIT_PATH], 30, None).await;
        if r.code == 0 {
            details.push(format!("ユニットファイルを削除しました: {}", SRIOV_UNIT_PATH));
        } else {
            details.push(format!("ユニットファイル削除失敗 (rc={})", r.code));
        }
    }
    sriov_run(&["systemctl", "daemon-reload"], 60, None).await;
    details.push("daemon-reload 完了".to_string());
    (true, details)
}

/// VF を vfio-pci にバインドする。(ok, message)
async fn sriov_bind_vfio(addr: &str) -> (bool, String) {
    let script = format!(
        "modprobe vfio-pci 2>/dev/null || true; \
         echo vfio-pci > /sys/bus/pci/devices/{addr}/driver_override; \
         [ -e /sys/bus/pci/devices/{addr}/driver ] && echo {addr} > /sys/bus/pci/devices/{addr}/driver/unbind; \
         echo {addr} > /sys/bus/pci/drivers/vfio-pci/bind"
    );
    let r = sriov_run(&["sh", "-c", &script], 60, None).await;
    let drv = std::fs::read_link(format!("/sys/bus/pci/devices/{}/driver", addr))
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_default();
    if drv != "vfio-pci" {
        return (
            false,
            format!(
                "vfio-pci へのバインドを確認できません (現在のドライバ: {} / {})",
                if drv.is_empty() { "なし".to_string() } else { drv },
                tail_chars(r.stderr.trim(), 300)
            ),
        );
    }
    (true, "vfio-pci にバインドしました".to_string())
}

/// VF の vfio-pci バインドを解除し i915 に戻す (best effort)。
async fn sriov_unbind_vfio(addr: &str) {
    let script = format!(
        "[ -e /sys/bus/pci/drivers/vfio-pci/unbind ] && echo {addr} > /sys/bus/pci/drivers/vfio-pci/unbind; \
         printf '' > /sys/bus/pci/devices/{addr}/driver_override; \
         [ -e /sys/bus/pci/drivers/i915/bind ] && echo {addr} > /sys/bus/pci/drivers/i915/bind; true"
    );
    sriov_run(&["sh", "-c", &script], 60, None).await;
}

fn sriov_hostdev_xml(parsed: (u32, u32, u32, u32)) -> String {
    let (domain, bus, slot, func) = parsed;
    format!(
        "<hostdev mode='subsystem' type='pci' managed='yes'>\
         <source><address domain='0x{:04x}' bus='0x{:02x}' slot='0x{:02x}' function='0x{:x}'/></source>\
         </hostdev>",
        domain, bus, slot, func
    )
}

/// 一時ファイル経由で virsh attach-device / detach-device を行う。
async fn virsh_device_op(op: &str, vm_name: &str, hostdev_xml: &str) -> Result<(), String> {
    static COUNTER: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let seq = {
        let mut c = COUNTER.lock().unwrap();
        *c += 1;
        *c
    };
    let tmp = std::env::temp_dir().join(format!(
        "vmm-hostdev-{}-{}.xml",
        std::process::id(),
        seq
    ));
    std::fs::write(&tmp, hostdev_xml).map_err(|e| e.to_string())?;
    let tmp_str = tmp.to_string_lossy().to_string();
    let result = virsh(&[op, vm_name, &tmp_str]).await;
    let _ = std::fs::remove_file(&tmp);
    result.map(|_| ())
}

/// VF を VM の定義へ hostdev として追加する。(ok, message)
async fn sriov_attach_vm(vm_name: &str, addr: &str) -> (bool, String) {
    let parsed = match parse_pci(addr) {
        Some(p) => p,
        None => return (false, "PCI アドレスの形式が不正です".to_string()),
    };
    let hostdev_xml = sriov_hostdev_xml(parsed);
    let xml_str = match virsh(&["dumpxml", vm_name]).await {
        Ok(x) => x,
        Err(_) => return (false, format!("VM '{}' が見つかりません", vm_name)),
    };
    let result = if vm_is_active(vm_name).await.unwrap_or(false) {
        virsh_device_op("attach-device", vm_name, &hostdev_xml).await
    } else {
        match insert_into_devices(&xml_str, &hostdev_xml) {
            Some(new_xml) => define_xml(&new_xml).await,
            None => {
                return (
                    false,
                    "VM 定義に devices が見つかりません".to_string(),
                );
            }
        }
    };
    match result {
        Ok(()) => (
            true,
            format!("VF {} を VM '{}' に割り当てました", addr, vm_name),
        ),
        Err(e) => (false, format!("VM定義への追加に失敗しました: {}", e)),
    }
}

/// VF の hostdev を VM の定義から外す。(ok, message)
async fn sriov_detach_vm(vm_name: &str, addr: &str) -> (bool, String) {
    let parsed = match parse_pci(addr) {
        Some(p) => p,
        None => return (false, "PCI アドレスの形式が不正です".to_string()),
    };
    let hostdev_xml = sriov_hostdev_xml(parsed);
    let xml_str = match virsh(&["dumpxml", vm_name]).await {
        Ok(x) => x,
        Err(_) => return (false, format!("VM '{}' が見つかりません", vm_name)),
    };
    let result = if vm_is_active(vm_name).await.unwrap_or(false) {
        virsh_device_op("detach-device", vm_name, &hostdev_xml).await
    } else {
        let (new_xml, removed) = {
            let mut done = false;
            remove_hostdevs(&xml_str, |b| {
                if done {
                    return false;
                }
                let parse_hex = |s: &str| -> Option<u32> {
                    u32::from_str_radix(
                        s.trim_start_matches("0x").trim_start_matches("0X"),
                        16,
                    )
                    .ok()
                };
                let cur = (
                    parse_hex(&b.domain).unwrap_or(0),
                    parse_hex(&b.bus).unwrap_or(0),
                    parse_hex(&b.slot).unwrap_or(0),
                    parse_hex(&b.function).unwrap_or(0),
                );
                // 属性が欠けている場合は Python と同様に 0 として扱わない
                let has_all = !b.domain.is_empty()
                    && !b.bus.is_empty()
                    && !b.slot.is_empty()
                    && !b.function.is_empty();
                if has_all && cur == parsed {
                    done = true;
                    true
                } else {
                    false
                }
            })
        };
        if removed == 0 {
            return (
                false,
                format!("VM '{}' の定義に VF {} が見つかりません", vm_name, addr),
            );
        }
        define_xml(&new_xml).await
    };
    match result {
        Ok(()) => (
            true,
            format!("VF {} の割り当てを VM '{}' から解除しました", addr, vm_name),
        ),
        Err(e) => (false, format!("VM定義からの除去に失敗しました: {}", e)),
    }
}

/// GRUB_CMDLINE_LINUX_DEFAULT へ不足パラメータを追記する (Debian/Ubuntu)。
/// 同じキーが異なる値で存在する場合は置換する。(changed, details)
/// Debian 版 app.py の _sriov_update_grub_cmdline 相当。
async fn sriov_update_grub_cmdline(params: &[String]) -> (bool, Vec<String>) {
    let path = "/etc/default/grub";
    let mut details: Vec<String> = Vec::new();
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            return (
                false,
                vec![format!(
                    "GRUB デフォルト設定を読み込めません: {} ({})",
                    path, e
                )],
            );
        }
    };
    let mut lines: Vec<String> = content
        .split_inclusive('\n')
        .map(|s| s.to_string())
        .collect();
    let mut target_idx: Option<usize> = None;
    let mut tokens: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_end_matches('\n');
        let rest = trimmed.trim_start();
        if let Some(after_key) = rest.strip_prefix("GRUB_CMDLINE_LINUX_DEFAULT") {
            let after_eq = after_key.trim_start();
            if let Some(raw0) = after_eq.strip_prefix('=') {
                // prefix は元の行の "=" まで (先頭空白含む)
                if let Some(eq_pos) = trimmed.find('=') {
                    prefix = trimmed[..=eq_pos].to_string();
                    // "=" の後ろの空白も prefix に含める (Python 版の正規表現相当)
                    let tail = &trimmed[eq_pos + 1..];
                    let ws_len = tail.len() - tail.trim_start().len();
                    prefix.push_str(&tail[..ws_len]);
                }
                let raw = raw0.trim();
                let raw = if raw.len() >= 2
                    && (raw.starts_with('\'') || raw.starts_with('"'))
                    && raw.ends_with(raw.chars().next().unwrap())
                {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                tokens = raw.split_whitespace().map(|s| s.to_string()).collect();
                target_idx = Some(i);
                break;
            }
        }
    }
    let mut added: Vec<String> = Vec::new();
    for param in params {
        let key = param.split('=').next().unwrap_or("");
        let found = tokens
            .iter()
            .position(|tok| tok == param || tok.starts_with(&format!("{}=", key)));
        match found {
            Some(j) => {
                if tokens[j] != *param {
                    added.push(format!("{} (置換: {})", param, tokens[j]));
                    tokens[j] = param.clone();
                }
            }
            None => {
                tokens.push(param.clone());
                added.push(param.clone());
            }
        }
    }
    if added.is_empty() {
        return (
            false,
            vec!["GRUB の kernel cmdline は既に設定済みのため変更なし".to_string()],
        );
    }
    let new_line = format!("{}\"{}\"\n", prefix, tokens.join(" "));
    match target_idx {
        Some(i) => lines[i] = new_line,
        None => lines.push(new_line),
    }
    let bak = format!(
        "{}.bak.{}",
        path,
        chrono::Local::now().format("%Y%m%d%H%M%S")
    );
    let r_bak = sriov_run(&["cp", "-a", path, &bak], 30, None).await;
    if r_bak.code == 0 {
        details.push(format!("バックアップ: {}", bak));
    }
    let (ok_w, msg_w) = sriov_write_file(path, &lines.concat()).await;
    if !ok_w {
        return (
            false,
            vec![format!("GRUB デフォルト設定への書き込み失敗: {}", msg_w)],
        );
    }
    details.push(format!(
        "GRUB_CMDLINE_LINUX_DEFAULT へ追加: {}",
        added.join(", ")
    ));
    (true, details)
}

/// apt-get install (DEBIAN_FRONTEND=noninteractive)。(ok, tail)
async fn sriov_apt_install(args: &[&str], timeout_secs: u64) -> (bool, String) {
    let mut full: Vec<&str> = vec![
        "env",
        "DEBIAN_FRONTEND=noninteractive",
        "apt-get",
        "install",
        "-y",
    ];
    full.extend_from_slice(args);
    let r = sriov_run(&full, timeout_secs, None).await;
    let tail = tail_chars(&format!("{}{}", r.stdout, r.stderr), 500);
    (r.code == 0, tail)
}

/// SR-IOV 対応 i915-sriov-dkms ドライバを導入する。
/// Arch/CachyOS では pacman パッケージ、Debian/Ubuntu では公式 .deb を使って
/// 対応リリースを導入し、実行中カーネル向けに DKMS ビルドする。
/// -> kernel cmdline 追記 (limine / GRUB) -> initramfs/ブート再構築。
/// 反映にはホスト再起動が必要。(ok, details, needs_reboot)
async fn sriov_install_driver() -> (bool, Vec<String>, bool) {
    let mut details: Vec<String> = Vec::new();
    let mut needs_reboot = false;
    if sriov_find_pf().is_none() {
        return (
            false,
            vec!["SR-IOV 対応の Intel iGPU (PF) が見つかりません".to_string()],
            false,
        );
    }
    let is_pacman = which("pacman");
    let is_apt = !is_pacman && (which("apt-get") || which("dpkg"));
    if !is_pacman && !is_apt {
        return (
            false,
            vec![
                "ドライバ導入ボタンは pacman (Arch/CachyOS) / apt (Debian/Ubuntu) 環境専用です。strongtz/i915-sriov-dkms の手動手順を使用してください。"
                    .to_string(),
            ],
            false,
        );
    }
    // カーネル版から対応リリースを選ぶ (repo README の対応表)
    let kver = kernel_release();
    let mut parts = kver.splitn(3, '.');
    let kv = match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => {
            let b_digits: String = b.chars().take_while(|c| c.is_ascii_digit()).collect();
            match (a.parse::<i64>(), b_digits.parse::<i64>()) {
                (Ok(maj), Ok(min)) => (maj, min),
                _ => {
                    return (
                        false,
                        vec![format!("カーネル版を判定できません: {}", kver)],
                        false,
                    );
                }
            }
        }
        _ => {
            return (
                false,
                vec![format!("カーネル版を判定できません: {}", kver)],
                false,
            );
        }
    };
    let tag: Option<&str> = if kv >= (6, 18) {
        None // latest
    } else if (6, 13) <= kv && kv <= (6, 17) {
        Some("2025.12.10.2")
    } else if (6, 8) <= kv && kv <= (6, 12) {
        Some("2025.07.22")
    } else {
        return (
            false,
            vec![format!(
                "カーネル {} は i915-sriov-dkms の対応範囲外です (6.8〜7.3)",
                kver
            )],
            false,
        );
    };

    // 1. 前提パッケージ (dkms / ビルドツール / カーネルヘッダ)
    let build_dir = format!("/lib/modules/{}/build", kver);
    if is_apt {
        // Debian/Ubuntu: apt-get update の後に dkms・build-essential・
        // 実行中カーネル向けヘッダ (linux-headers-<kver>) を入れる。
        let r_up = sriov_run(
            &[
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "update",
            ],
            300,
            None,
        )
        .await;
        if r_up.code != 0 {
            details.push(
                "警告: apt-get update が失敗しました (既存のインデックスで続行します)"
                    .to_string(),
            );
        }
        let mut pkgs: Vec<String> = vec!["dkms".into(), "build-essential".into()];
        if !Path::new(&build_dir).is_dir() {
            pkgs.push(format!("linux-headers-{}", kver));
            details.push(format!("カーネルヘッダを導入します: linux-headers-{}", kver));
        } else {
            details.push(format!("カーネルヘッダは導入済みです ({})", build_dir));
        }
        let pkg_refs: Vec<&str> = pkgs.iter().map(|s| s.as_str()).collect();
        let (ok, tail) = sriov_apt_install(&pkg_refs, 900).await;
        details.push(format!(
            "前提パッケージ導入 ({}): {}",
            pkgs.join(" "),
            if ok { "OK" } else { "失敗" }
        ));
        if !ok {
            details.push(tail_chars(&tail, 300));
            return (false, details, false);
        }
    } else {
    let mut pkgs: Vec<String> = vec!["dkms".into(), "git".into(), "base-devel".into()];
    if !Path::new(&build_dir).is_dir() {
        let flavour = if kver.contains('-') {
            kver.rsplit('-').next().unwrap_or("").to_string()
        } else {
            String::new()
        };
        let mut candidates: Vec<String> = Vec::new();
        if !flavour.is_empty() {
            candidates.push(format!("linux-{}-headers", flavour));
        }
        candidates.extend(
            [
                "linux-cachyos-headers",
                "linux-headers",
                "linux-lts-headers",
                "linux-zen-headers",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        let mut seen: Vec<String> = Vec::new();
        let mut picked: Option<String> = None;
        for cand in candidates {
            if seen.contains(&cand) {
                continue;
            }
            seen.push(cand.clone());
            let r = sriov_run(&["pacman", "-Si", &cand], 60, None).await;
            if r.code == 0 {
                picked = Some(cand);
                break;
            }
        }
        if let Some(p) = picked {
            details.push(format!("カーネルヘッダを導入します: {}", p));
            pkgs.push(p);
        } else {
            details.push(format!(
                "警告: 対応ヘッダパッケージが見つかりませんでした ({} なし)。DKMS ビルドで失敗する可能性があります。",
                build_dir
            ));
        }
    }
    let mut pac_args: Vec<&str> = vec!["pacman", "-S", "--needed", "--noconfirm"];
    pac_args.extend(pkgs.iter().map(|s| s.as_str()));
    let r = sriov_run(&pac_args, 900, None).await;
    let ok = r.code == 0;
    let tail = tail_chars(&format!("{}{}", r.stdout, r.stderr), 500);
    details.push(format!(
        "前提パッケージ導入 ({}): {}",
        pkgs.join(" "),
        if ok { "OK" } else { "失敗" }
    ));
    if !ok {
        details.push(tail_chars(&tail, 300));
        return (false, details, false);
    }
    }

    // 2. ドライバ本体 (パッケージ導入と DKMS ビルドは分けて扱う)
    //    pacman の dkms フックは全カーネル向けにビルドするため時間がかかり
    //    タイムアウトで途中で切れることがある。フックを一時無効化して
    //    パッケージだけ入れ、実行中カーネル向けのみ dkms install する。
    //    Debian/Ubuntu では公式 .deb を apt で入れ (DKMS の自動ビルドが走る
    //    場合がある)、未完了なら実行中カーネル向けに dkms install する (2b)。
    let r_q = if is_apt {
        sriov_run(&["dpkg", "-s", "i915-sriov-dkms"], 60, None).await
    } else {
        sriov_run(&["pacman", "-Q", "i915-sriov-dkms"], 60, None).await
    };
    let pkg_installed = r_q.code == 0;
    if pkg_installed {
        details.push(
            "i915-sriov-dkms パッケージは導入済みのためダウンロードはスキップしました"
                .to_string(),
        );
    } else {
        match sriov_download_and_install_pkg(tag, is_apt, &mut details).await {
            Ok(()) => {}
            Err(()) => return (false, details, false),
        }
    }

    // 2b. 実行中カーネル向け DKMS ビルド
    let drv_state = sriov_driver_state().await;
    if get_bool(&drv_state, "running_kernel_installed") {
        details.push(format!(
            "実行中カーネル ({}) 向けの DKMS ビルドは完了済みです",
            kver
        ));
    } else {
        let mut mod_ver = String::new();
        for line in get_str(&drv_state, "dkms_status").lines() {
            if let Some(idx) = line.find("i915-sriov-dkms/") {
                let rest = &line[idx + "i915-sriov-dkms/".len()..];
                let ver: String = rest
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != ',')
                    .collect();
                if ver.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                    mod_ver = ver;
                    break;
                }
            }
        }
        if mod_ver.is_empty() {
            let mut entries: Vec<String> = std::fs::read_dir("/var/lib/dkms/i915-sriov-dkms")
                .map(|rd| {
                    rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
                        .collect()
                })
                .unwrap_or_default();
            entries.sort();
            mod_ver = entries.last().cloned().unwrap_or_default();
        }
        if mod_ver.is_empty() {
            details.push(
                "DKMS モジュール版を特定できませんでした (dkms add が未実施の可能性があります)"
                    .to_string(),
            );
            return (false, details, false);
        }
        details.push(format!(
            "DKMS ビルド開始: i915-sriov-dkms/{} for {} (数分かかる場合があります)",
            mod_ver, kver
        ));
        let r = sriov_run(
            &[
                "dkms", "install", "-m", "i915-sriov-dkms", "-v", &mod_ver, "-k", &kver,
            ],
            3600,
            None,
        )
        .await;
        if r.code != 0 {
            let tail = tail_chars(&format!("{}{}", r.stdout, r.stderr), 800);
            details.push(format!(
                "DKMS ビルド失敗 (rc={}): {}",
                r.code,
                tail_chars(&tail, 400)
            ));
            let make_log = format!(
                "/var/lib/dkms/i915-sriov-dkms/{}/build/make.log",
                mod_ver
            );
            if Path::new(&make_log).is_file() {
                let log_tail = tail_chars(&read_trim(Path::new(&make_log)), 1200);
                if !log_tail.is_empty() {
                    details.push(format!("make.log 末尾:\n{}", log_tail));
                }
            }
            return (false, details, false);
        }
        details.push("DKMS ビルド・導入が完了しました".to_string());
    }

    // 3. kernel cmdline (limine / GRUB の場合に自動追記。それ以外は手順を表示)
    let params: Vec<String> = [
        "intel_iommu=on",
        "i915.enable_guc=3",
        "i915.max_vfs=7",
        "module_blacklist=xe",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if Path::new("/boot/limine.conf").is_file() {
        let (_changed, d1) = single_gpu_update_limine_cmdline(&params);
        details.extend(d1);
        if which("limine-entry-tool") || Path::new("/usr/sbin/limine-entry-tool").is_file() {
            let dropin_path = "/etc/limine-entry-tool.d/i915-sriov.conf";
            let content = format!(
                "# intel iGPU SR-IOV (vm-manage が自動生成)\nKERNEL_CMDLINE[default]+={}\n",
                params.join(" ")
            );
            let (ok_w, msg_w) = sriov_write_file(dropin_path, &content).await;
            details.push(if ok_w {
                msg_w
            } else {
                format!("drop-in 書き込み失敗: {}", msg_w)
            });
        }
        needs_reboot = true;
        // 4. initramfs / ブート再構築 (limine)
        let (_ok_boot, d2) = single_gpu_rebuild_boot().await;
        details.extend(d2);
    } else if Path::new("/etc/default/grub").is_file() {
        // Debian/Ubuntu: GRUB_CMDLINE_LINUX_DEFAULT へ追記して update-grub する
        let (_changed, d1) = sriov_update_grub_cmdline(&params).await;
        details.extend(d1);
        let r_g = sriov_run(&["update-grub"], 300, None).await;
        if r_g.code == 0 {
            details.push("update-grub が完了しました".to_string());
        } else {
            let tail = format!("{}{}", r_g.stderr, r_g.stdout);
            details.push(format!(
                "update-grub 失敗 (rc={}): {}",
                r_g.code,
                tail_chars(tail.trim(), 300)
            ));
        }
        needs_reboot = true;
        // 4. initramfs 再構築 (Debian/Ubuntu)
        if which("update-initramfs") {
            let r_i = sriov_run(
                &["update-initramfs", "-u", "-k", &kver],
                1200,
                None,
            )
            .await;
            if r_i.code == 0 {
                details.push(format!(
                    "initramfs 再構築が完了しました (update-initramfs -u -k {})",
                    kver
                ));
            } else {
                let tail = format!("{}{}", r_i.stderr, r_i.stdout);
                details.push(format!(
                    "initramfs 再構築失敗 (rc={}): {}",
                    r_i.code,
                    tail_chars(tail.trim(), 300)
                ));
            }
        } else if which("mkinitcpio") || which("limine-mkinitcpio") {
            let (_ok_boot, d2) = single_gpu_rebuild_boot().await;
            details.extend(d2);
        } else {
            details.push(
                "initramfs 再構築ツールが見つかりません。手動で再構築してください。"
                    .to_string(),
            );
        }
    } else {
        details.push(format!(
            "limine.conf / /etc/default/grub が無いため kernel cmdline は自動変更していません。\
             ブートローダの設定に以下を追加してください: {}",
            params.join(" ")
        ));
        needs_reboot = true;
        // 4. initramfs / ブート再構築
        let (_ok_boot, d2) = single_gpu_rebuild_boot().await;
        details.extend(d2);
    }

    // 5. Secure Boot 警告 (署名なし DKMS モジュールは読み込めない)
    let sb_path = std::fs::read_dir("/sys/firmware/efi/efivars")
        .ok()
        .and_then(|rd| {
            let mut names: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().starts_with("SecureBoot-"))
                        .unwrap_or(false)
                })
                .collect();
            names.sort();
            names.into_iter().next()
        });
    if let Some(sb) = sb_path {
        if let Ok(data) = std::fs::read(&sb) {
            if data.last() == Some(&1) {
                details.push(
                    "警告: Secure Boot が有効です。署名なしの DKMS モジュールは読み込めないため、無効化するかモジュール署名が必要です。"
                        .to_string(),
                );
            }
        }
    }

    details.push("ホスト再起動後に SR-IOV ドライバが有効化されます".to_string());
    sriov_log(&format!(
        "SR-IOVドライバ導入\n{}",
        details
            .iter()
            .map(|x| format!("- {}", x))
            .collect::<Vec<_>>()
            .join("\n")
    ));
    (true, details, needs_reboot)
}

/// GitHub リリースからパッケージを取得して導入する。
/// Arch/CachyOS: .pkg.tar.zst を pacman -U (dkms フックは一時無効化)。
/// Debian/Ubuntu: 公式 .deb を apt install (依存解決と DKMS 登録を行う)。
async fn sriov_download_and_install_pkg(
    tag: Option<&str>,
    is_apt: bool,
    details: &mut Vec<String>,
) -> Result<(), ()> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let api_url = match tag {
        None => format!(
            "https://api.github.com/repos/{}/releases/latest",
            SRIOV_REPO
        ),
        Some(t) => format!(
            "https://api.github.com/repos/{}/releases/tags/{}",
            SRIOV_REPO, t
        ),
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| {
            details.push(format!("ドライバの取得・導入に失敗しました: {}", e));
        })?;
    let release: Value = async {
        let resp = client
            .get(&api_url)
            .header("User-Agent", "vm-manage-sriov")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
    }
    .await
    .map_err(|e| {
        details.push(format!("ドライバの取得・導入に失敗しました: {}", e));
    })?;

    let suffix: &str = if is_apt {
        if matches!(std::env::consts::ARCH, "aarch64" | "arm") {
            "arm64.deb"
        } else {
            "amd64.deb"
        }
    } else {
        ".pkg.tar.zst"
    };
    let mut asset_url = String::new();
    let mut asset_name = String::new();
    if let Some(assets) = release.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let name = get_str(asset, "name");
            if name.ends_with(suffix) {
                asset_url = get_str(asset, "browser_download_url").to_string();
                asset_name = name.to_string();
                break;
            }
        }
    }
    if asset_url.is_empty() {
        details.push(format!(
            "リリースパッケージ ({}) が見つかりませんでした",
            suffix
        ));
        return Err(());
    }
    details.push(format!(
        "ダウンロード: {} (tag={})",
        asset_name,
        release
            .get("tag_name")
            .and_then(|v| v.as_str())
            .unwrap_or("None")
    ));

    static COUNTER: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let seq = {
        let mut c = COUNTER.lock().unwrap();
        *c += 1;
        *c
    };
    let tmpdir = std::env::temp_dir().join(format!("vmm-sriov-{}-{}", std::process::id(), seq));
    if let Err(e) = std::fs::create_dir_all(&tmpdir) {
        details.push(format!("ドライバの取得・導入に失敗しました: {}", e));
        return Err(());
    }
    let pkg_path = tmpdir.join(&asset_name);
    let download_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| {
            details.push(format!("ドライバの取得・導入に失敗しました: {}", e));
        })?;
    let download_result: Result<(), String> = async {
        let resp = download_client
            .get(&asset_url)
            .header("User-Agent", "vm-manage-sriov")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let mut file = tokio::fs::File::create(&pkg_path)
            .await
            .map_err(|e| e.to_string())?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        file.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(e) = download_result {
        details.push(format!("ドライバの取得・導入に失敗しました: {}", e));
        return Err(());
    }

    let pkg_str = pkg_path.to_string_lossy().to_string();
    if is_apt {
        // Debian/Ubuntu: .deb を apt install し、依存解決と DKMS 登録を行う
        let (ok_deb, tail_deb) = sriov_apt_install(&[&pkg_str], 1800).await;
        if !ok_deb {
            details.push(format!(
                "apt install (.deb) 失敗: {}",
                tail_chars(&tail_deb, 400)
            ));
            return Err(());
        }
        details.push("i915-sriov-dkms パッケージ (.deb) を導入しました".to_string());
        return Ok(());
    }
    let hook_files = [
        "/usr/share/libalpm/hooks/70-dkms-install.hook",
        "/usr/share/libalpm/hooks/70-dkms-upgrade.hook",
    ];
    let mut disabled_hooks: Vec<String> = Vec::new();
    for hook in hook_files {
        if Path::new(hook).is_file() {
            let disabled = format!("{}.vmm-disabled", hook);
            sriov_run(&["mv", hook, &disabled], 30, None).await;
            disabled_hooks.push(hook.to_string());
        }
    }
    let r = sriov_run(&["pacman", "-U", "--noconfirm", &pkg_str], 600, None).await;
    for hook in &disabled_hooks {
        let disabled = format!("{}.vmm-disabled", hook);
        sriov_run(&["mv", &disabled, hook], 30, None).await;
    }
    let tail = tail_chars(&format!("{}{}", r.stdout, r.stderr), 800);
    if r.code != 0 {
        details.push(format!(
            "pacman -U 失敗 (rc={}): {}",
            r.code,
            tail_chars(&tail, 400)
        ));
        return Err(());
    }
    details.push("i915-sriov-dkms パッケージを導入しました".to_string());
    Ok(())
}

// ---------- SR-IOV: ルート ----------

async fn api_sriov_status() -> Response {
    json_ok(sriov_status().await)
}

async fn api_sriov_set_vfs(body: Bytes) -> Response {
    let data = json_body(&body);
    let (ok, msg) = sriov_set_numvfs(data.get("count")).await;
    if !ok {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    sriov_log(&format!("VF数変更: {}", msg));
    json_ok(json!({
        "success": true,
        "message": msg,
        "status": sriov_status().await,
    }))
}

async fn api_sriov_systemd(body: Bytes) -> Response {
    let data = json_body(&body);
    let action = get_str(&data, "action").trim().to_lowercase();
    if action == "install" {
        // data.get("count", 1): キーが無ければ 1、null なら不正
        let count_val = data.get("count").cloned().unwrap_or_else(|| json!(1));
        let (ok, details) = sriov_systemd_install(Some(&count_val)).await;
        sriov_log(&format!(
            "systemd登録\n{}",
            details
                .iter()
                .map(|x| format!("- {}", x))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        if !ok {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({
                    "error": details.last().cloned().unwrap_or_else(|| "登録に失敗しました".to_string()),
                    "details": details,
                })),
            )
                .into_response();
        }
        return json_ok(json!({
            "success": true,
            "details": details,
            "status": sriov_status().await,
        }));
    } else if action == "remove" {
        let (ok, details) = sriov_systemd_remove().await;
        sriov_log(&format!(
            "systemd登録解除\n{}",
            details
                .iter()
                .map(|x| format!("- {}", x))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        if !ok {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({
                    "error": details.last().cloned().unwrap_or_else(|| "解除に失敗しました".to_string()),
                    "details": details,
                })),
            )
                .into_response();
        }
        return json_ok(json!({
            "success": true,
            "details": details,
            "status": sriov_status().await,
        }));
    }
    json_err(
        StatusCode::BAD_REQUEST,
        "action は install/remove を指定してください",
    )
}

async fn api_sriov_driver_install() -> Response {
    let (ok, details, needs_reboot) = sriov_install_driver().await;
    let status = sriov_status().await;
    if !ok {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": details.last().cloned().unwrap_or_else(|| "ドライバ導入に失敗しました".to_string()),
                "details": details,
                "status": status,
            })),
        )
            .into_response();
    }
    json_ok(json!({
        "success": true,
        "details": details,
        "needs_reboot": needs_reboot,
        "status": status,
    }))
}

async fn api_sriov_vm_vf(AxumPath(name): AxumPath<String>, body: Bytes) -> Response {
    let data = json_body(&body);
    let action = get_str(&data, "action").trim().to_lowercase();
    let addr = get_str(&data, "address").trim().to_lowercase();
    if action != "attach" && action != "detach" {
        return json_err(
            StatusCode::BAD_REQUEST,
            "action は attach/detach を指定してください",
        );
    }
    if parse_pci(&addr).is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "address の形式が不正です (例: 0000:00:02.1)",
        );
    }
    let pf = match sriov_find_pf() {
        Some(p) => p,
        None => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "SR-IOV 対応の Intel iGPU (PF) が見つかりません",
            );
        }
    };
    let vf_addrs: Vec<String> = sriov_list_vfs(get_str(&pf, "pci_address"))
        .iter()
        .map(|vf| get_str(vf, "pci_address").to_string())
        .collect();
    if !vf_addrs.contains(&addr) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!(
                "{} は SR-IOV VF として存在しません (先にVFを作成してください)",
                addr
            ),
        );
    }
    let assigned = sriov_assigned_map().await;
    if action == "attach" {
        if let Some((cur_vm, _)) = assigned.get(&addr) {
            if cur_vm != &name {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("VF {} は既に VM '{}' に割り当てられています", addr, cur_vm),
                );
            }
            return json_ok(json!({
                "success": true,
                "message": "割り当て済みです",
                "status": sriov_status().await,
            }));
        }
        if parse_pci(get_str(&pf, "pci_address")) == parse_pci(&addr) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "PF 自体はパススルーできません (VF を指定してください)",
            );
        }
        let (ok_bind, msg_bind) = sriov_bind_vfio(&addr).await;
        if !ok_bind {
            return json_err(StatusCode::BAD_REQUEST, msg_bind);
        }
        let (ok, msg) = sriov_attach_vm(&name, &addr).await;
        if !ok {
            sriov_unbind_vfio(&addr).await;
            return json_err(StatusCode::BAD_REQUEST, msg);
        }
        sriov_log(&format!("VF割当て: VM={} VF={}", name, addr));
        json_ok(json!({
            "success": true,
            "message": msg,
            "status": sriov_status().await,
        }))
    } else {
        let (ok, msg) = sriov_detach_vm(&name, &addr).await;
        if !ok {
            return json_err(StatusCode::BAD_REQUEST, msg);
        }
        sriov_unbind_vfio(&addr).await;
        sriov_log(&format!("VF割当て解除: VM={} VF={}", name, addr));
        json_ok(json!({
            "success": true,
            "message": msg,
            "status": sriov_status().await,
        }))
    }
}
