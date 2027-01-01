//! VM 定義 XML の生成と libvirt への define 周りの移植。
//!
//! 移植元は Python 版 `app.py` のヘルパー群 (行 1〜760) と
//! `_build_edit_xml` / `_create_volume` / `_build_vm_xml` (行 1171〜2821 の該当部)。
//! libvirt Python API は `common::virsh` (virsh コマンド) 経由に置き換える。
//! config は Flask の JSON dict 相当を `serde_json::Value` (Object) で受け、
//! 文字列・数値・真偽値のいずれで来ても読めるよう内部ヘルパーで吸収する。

use crate::common::{attr, child, find_descendant, virsh};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 新規 VM 作成時の既定マシンタイプ。Debian 版 Python (app.py) と同じく
/// QEMU の版に依存しない "q35" エイリアスを使う (作成フォームでは
/// ホストで使える最新 Q35 が選択され、明示指定される)。
pub const DEFAULT_MACHINE_TYPE: &str = "q35";
/// Secure Boot に Q35 が必要な旨の案内文 (Debian 版 app.py と同一)。
pub const SECURE_BOOT_Q35_HINT: &str = "Secure BootにはQ35マシンタイプが必要です（例: pc-q35-11.1）";
/// UI 専用の video_model 値 (VirtIO Native Context)。
pub const VIDEO_MODEL_VIRTIO_NATIVE_CONTEXT: &str = "virtio-native-context";
const QEMU_NS: &str = "http://libvirt.org/schemas/domain/qemu/1.0";

// ============================================================
// config (serde_json::Value) を柔軟に読む内部ヘルパー
// Python 版の config.get(key, default) / config[key] に対応する。
// ============================================================

fn cfg_get<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    config.as_object().and_then(|m| m.get(key))
}

/// 値を Python の f-string 相当の文字列にする。null / 配列 / オブジェクトは None。
fn val_to_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Python の真偽判定に寄せた falsy 判定 (None / False / 0 / "" / 空配列・空辞書)。
fn val_is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// config.get(key, default) 相当。キーが無い / null のときだけ default。
/// 空文字列はそのまま返す (Python 版と同じ)。
fn cfg_str(config: &Value, key: &str, default: &str) -> String {
    match cfg_get(config, key) {
        Some(v) => val_to_string(v).unwrap_or_else(|| default.to_string()),
        None => default.to_string(),
    }
}

/// config.get(key) or fallback 相当。falsy なら fallback。
fn cfg_str_or(config: &Value, key: &str, fallback: &str) -> String {
    match cfg_get(config, key) {
        Some(v) if !val_is_falsy(v) => val_to_string(v).unwrap_or_else(|| fallback.to_string()),
        _ => fallback.to_string(),
    }
}

/// 真偽値を読む。文字列 "true"/"yes"/"on"/"1" 等や数値も受け付ける
/// (フォーム由来の文字列が混ざっても壊れないようにする)。
fn cfg_bool(config: &Value, key: &str, default: bool) -> bool {
    match cfg_get(config, key) {
        None | Some(Value::Null) => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => {
            let t = s.trim().to_ascii_lowercase();
            if matches!(t.as_str(), "true" | "yes" | "on" | "1") {
                true
            } else if matches!(t.as_str(), "false" | "no" | "off" | "0" | "") {
                false
            } else {
                // Python の bool("任意の文字列") は True
                true
            }
        }
        Some(v) => !val_is_falsy(v),
    }
}

/// 値を Python の int() 相当に変換する。変換できなければ None。
/// 数値は切り捨て、文字列は整数表記のみ (int("2.0") が失敗する Python 版に合わせる)。
fn val_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                n.as_f64().map(|f| f as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// int(config.get(key, default)) 相当。キー欠落時のみ default、null・不正値は None。
fn cfg_i64(config: &Value, key: &str, default: i64) -> Option<i64> {
    match cfg_get(config, key) {
        None => Some(default),
        Some(v) => val_to_i64(v),
    }
}

/// 配列を読む。配列でなければ空 (Python 版で反復対象が無いのと同等に扱う)。
fn cfg_array(config: &Value, key: &str) -> Vec<Value> {
    match cfg_get(config, key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// ポート番号 (vnc_port / spice_port) を読む。
/// Python 版: config.get(key, "") or "-1" の後 int() で検証し、不正なら "-1"。
fn cfg_port(config: &Value, key: &str) -> String {
    match cfg_get(config, key) {
        Some(v) if !val_is_falsy(v) => match v {
            Value::Number(_) | Value::Bool(_) => val_to_i64(v)
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-1".to_string()),
            Value::String(s) => {
                if s.trim().parse::<i64>().is_ok() {
                    s.clone()
                } else {
                    "-1".to_string()
                }
            }
            _ => "-1".to_string(),
        },
        _ => "-1".to_string(),
    }
}

// ============================================================
// AppArmor / seclabel (ディストリ差異の吸収)
// ============================================================

/// AppArmor が実際に有効なホストかを返す。
/// カーネル LSM に apparmor が無ければ無効 (CachyOS 既定など)。
pub fn has_apparmor() -> bool {
    if let Ok(lsm) = std::fs::read_to_string("/sys/kernel/security/lsm") {
        if !lsm.to_lowercase().contains("apparmor") {
            return false;
        }
    }
    Path::new("/sys/kernel/security/apparmor").is_dir()
}

/// AppArmor ホストでのみ seclabel 行を返す。Arch/CachyOS では libvirt の自動付与に任せる。
pub fn seclabel_lines() -> Vec<String> {
    if has_apparmor() {
        vec!["  <seclabel type='dynamic' model='apparmor' relabel='yes'/>".to_string()]
    } else {
        Vec::new()
    }
}

/// 開始タグ文字列から属性値を取り出す (属性名は大文字小文字を区別しない)。
fn tag_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(pos) = lower[search_from..].find(name) {
        let start = search_from + pos;
        // 属性名の直前が空白であることを確認し、部分一致を避ける
        let before_ok = start == 0
            || lower.as_bytes()[start - 1].is_ascii_whitespace();
        let rest = &tag[start + name.len()..];
        let rest_trim = rest.trim_start();
        if before_ok && rest_trim.starts_with('=') {
            let after_eq = rest_trim[1..].trim_start();
            let mut chars = after_eq.chars();
            if let Some(q @ ('\'' | '"')) = chars.next() {
                if let Some(end) = after_eq[1..].find(q) {
                    return Some(after_eq[1..1 + end].to_string());
                }
            }
            return None;
        }
        search_from = start + name.len();
    }
    None
}

/// 指定タグの要素 (自己終了形・対タグ形の両方) のうち、属性条件に合うものを
/// 文字列のまま除去する。ET で再シリアライズすると名前空間接頭辞等が変わるため、
/// 元 XML の他の部分は一切触らない。戻り値は (除去後 XML, 除去したか)。
fn strip_elements(xml: &str, tag_name: &str, matches: &dyn Fn(&str) -> bool) -> (String, bool) {
    let open_pat = format!("<{}", tag_name);
    let close_pat = format!("</{}>", tag_name);
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut changed = false;
    loop {
        let Some(pos) = rest.find(&open_pat) else {
            out.push_str(rest);
            break;
        };
        // タグ名の直後が空白・'/'・'>' でなければ別タグ (例: <seclabels>)
        let after = &rest[pos + open_pat.len()..];
        let next_ok = after
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c == '/' || c == '>')
            .unwrap_or(false);
        if !next_ok {
            out.push_str(&rest[..pos + open_pat.len()]);
            rest = &rest[pos + open_pat.len()..];
            continue;
        }
        let Some(gt) = after.find('>') else {
            out.push_str(rest);
            break;
        };
        let tag_text = &after[..gt];
        if !matches(tag_text) {
            out.push_str(&rest[..pos + open_pat.len() + gt + 1]);
            rest = &after[gt + 1..];
            continue;
        }
        // 条件に合う要素を除去する
        out.push_str(&rest[..pos]);
        changed = true;
        if tag_text.trim_end().ends_with('/') {
            // 自己終了形
            rest = &after[gt + 1..];
        } else if let Some(close_pos) = after[gt + 1..].find(&close_pat) {
            rest = &after[gt + 1 + close_pos + close_pat.len()..];
        } else {
            rest = &after[gt + 1..];
        }
    }
    (out, changed)
}

/// model='apparmor' の seclabel を無条件に除去する (define 失敗時の再試行用)。
fn strip_apparmor_seclabels_force(xml: &str) -> (String, bool) {
    strip_elements(xml, "seclabel", &|tag| {
        tag_attr(tag, "model")
            .map(|m| m.to_ascii_lowercase() == "apparmor")
            .unwrap_or(false)
    })
}

/// ホストが対応しない seclabel (apparmor 未対応ホストの model='apparmor') を除去する。
/// 対応ホストでは何もしない。既存 VM の起動エラー自動修復用。
pub fn strip_unsupported_seclabels(xml: &str) -> String {
    if has_apparmor() {
        return xml.to_string();
    }
    // Python 版は XML として解釈できない場合はそのまま返す
    if roxmltree::Document::parse(xml).is_err() {
        return xml.to_string();
    }
    strip_apparmor_seclabels_force(xml).0
}

// ============================================================
// Secure Boot 補助
// ============================================================

/// UEFI 有効かつ Secure Boot 要求の場合のみ true。
pub fn want_secure_boot(config: &Value) -> bool {
    cfg_bool(config, "uefi", false) && cfg_bool(config, "secure_boot", false)
}

/// Secure Boot に非対応のマシンタイプならエラーメッセージ、対応なら None。
pub fn secure_boot_machine_error(machine: &str) -> Option<String> {
    if !machine.is_empty() && machine.contains("q35") {
        None
    } else {
        Some(format!(
            "{}。マシンタイプをQ35系に変更してください",
            SECURE_BOOT_Q35_HINT
        ))
    }
}

/// 起動失敗した既存定義の Secure Boot 記述をホスト対応形に修復する。
/// - enrolled-keys=yes の feature を除去 (Arch 系記述子に無く define 失敗するため)
/// - features に smm state='on' を付与 (secboot ファームウェアは requires-smm)
/// 修正が発生した場合のみ修復後 XML を返し、不要・修復不能 (非 Q35 等) なら None。
pub fn repair_secure_boot_xml(xml: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let os_el = child(root, "os")?;
    let machine = child(os_el, "type").map(|t| attr(t, "machine")).unwrap_or_default();
    if !machine.is_empty() && !machine.contains("q35") {
        return None;
    }
    drop(doc);

    let mut changed = false;
    // enrolled-keys=yes の feature を除去する
    let (mut out, removed) = strip_elements(xml, "feature", &|tag| {
        let name_ok = tag_attr(tag, "name")
            .map(|n| n.to_ascii_lowercase() == "enrolled-keys")
            .unwrap_or(false);
        let enabled_ok = tag_attr(tag, "enabled")
            .map(|e| e.to_ascii_lowercase() == "yes")
            .unwrap_or(false);
        name_ok && enabled_ok
    });
    if removed {
        changed = true;
    }

    // smm state='on' を保証する
    if let Some(smm_pos) = find_open_tag(&out, "smm") {
        let after = &out[smm_pos + 4..];
        if let Some(gt) = after.find('>') {
            let tag_text = after[..gt].to_string();
            let state_on = tag_attr(&tag_text, "state")
                .map(|s| s.to_ascii_lowercase() == "on")
                .unwrap_or(false);
            if !state_on {
                let new_tag = set_tag_attr(&tag_text, "state", "on");
                out = format!(
                    "{}<smm{}>{}",
                    &out[..smm_pos],
                    new_tag,
                    &out[smm_pos + 4 + gt + 1..]
                );
                changed = true;
            }
        }
    } else if let Some(close_pos) = out.find("</features>") {
        out = format!(
            "{}    <smm state='on'/>\n  {}",
            &out[..close_pos],
            &out[close_pos..]
        );
        changed = true;
    } else if let Some(close_pos) = out.rfind("</domain>") {
        // features 自体が無い場合。Python 版は root 末尾に features を追加する。
        out = format!(
            "{}  <features><smm state='on'/></features>\n{}",
            &out[..close_pos],
            &out[close_pos..]
        );
        changed = true;
    }

    if changed {
        Some(out)
    } else {
        None
    }
}

/// `<tag` で始まる開始タグの位置を探す (タグ名の直後が空白・'/'・'>')。
fn find_open_tag(xml: &str, tag_name: &str) -> Option<usize> {
    let pat = format!("<{}", tag_name);
    let mut from = 0usize;
    while let Some(pos) = xml[from..].find(&pat) {
        let start = from + pos;
        let after = &xml[start + pat.len()..];
        let next_ok = after
            .chars()
            .next()
            .map(|c| c.is_whitespace() || c == '/' || c == '>')
            .unwrap_or(false);
        if next_ok {
            return Some(start);
        }
        from = start + pat.len();
    }
    None
}

/// 開始タグの属性部分 (タグ名より後・'>' より前) に属性を設定した文字列を返す。
fn set_tag_attr(tag_text: &str, name: &str, value: &str) -> String {
    let self_closing = tag_text.trim_end().ends_with('/');
    let body = if self_closing {
        tag_text.trim_end().trim_end_matches('/')
    } else {
        tag_text
    };
    // 既存属性があれば値だけ差し替える
    let lower = body.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(pos) = lower[search_from..].find(name) {
        let start = search_from + pos;
        let before_ok = start == 0 || lower.as_bytes()[start - 1].is_ascii_whitespace();
        let rest = &body[start + name.len()..];
        let rest_trim = rest.trim_start();
        if before_ok && rest_trim.starts_with('=') {
            let after_eq = rest_trim[1..].trim_start();
            if let Some(q @ ('\'' | '"')) = after_eq.chars().next() {
                if let Some(end) = after_eq[1..].find(q) {
                    let value_start = body.len() - after_eq.len() + 1;
                    let value_end = value_start + end;
                    let mut result = format!(
                        "{}{}{}",
                        &body[..value_start],
                        value,
                        &body[value_end..]
                    );
                    if self_closing {
                        result.push('/');
                    }
                    return result;
                }
            }
        }
        search_from = start + name.len();
    }
    let mut result = format!("{} {}='{}'", body.trim_end(), name, value);
    if self_closing {
        result.push('/');
    }
    result
}

// ============================================================
// define (virsh define)
// ============================================================

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 一時ファイルへ書いて virsh define する。書き込み・実行後は必ず削除する。
async fn virsh_define_once(xml: &str) -> Result<(), String> {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path: PathBuf = std::env::temp_dir().join(format!(
        "vmmanager-define-{}-{}.xml",
        std::process::id(),
        n
    ));
    std::fs::write(&path, xml).map_err(|e| format!("一時ファイルの作成に失敗しました: {}", e))?;
    let path_str = path.to_string_lossy().to_string();
    let result = virsh(&["define", &path_str]).await;
    let _ = std::fs::remove_file(&path);
    result.map(|_| ())
}

/// _define_xml 相当。define 前にホスト未対応の seclabel を除去する。
/// 失敗時はエラー内容に応じて seclabel 強制除去 / Secure Boot 修復を試して
/// 一度だけ再試行する (Python 版の起動時自動修復と同じ考え方)。
pub async fn define_xml(xml: &str) -> Result<(), String> {
    let stripped = strip_unsupported_seclabels(xml);
    match virsh_define_once(&stripped).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let lower = e.to_lowercase();
            let mut candidate: Option<String> = None;
            if lower.contains("apparmor") {
                let (fixed, changed) = strip_apparmor_seclabels_force(&stripped);
                if changed {
                    candidate = Some(fixed);
                }
            }
            if candidate.is_none()
                && (lower.contains("firmware") || lower.contains("smm") || lower.contains("secure"))
            {
                candidate = repair_secure_boot_xml(&stripped);
            }
            match candidate {
                Some(fixed) if fixed != stripped => virsh_define_once(&fixed).await,
                _ => Err(e),
            }
        }
    }
}

// ============================================================
// ディスク / ビデオ / モニタ解像度
// ============================================================

/// vhost-net が使えるホストかを返す (virtio-net 高速化の適用可否判定用)。
pub fn vhost_available() -> bool {
    Path::new("/dev/vhost-net").exists()
}

/// ディスク driver 行を返す。Windows (Hyper-V 拡張 ON) + virtio 時は
/// discard='unmap' を付与し TRIM を有効化する。
pub fn disk_driver_line(driver_type: &str, target_bus: &str, hyperv_enabled: bool) -> String {
    if hyperv_enabled && target_bus == "virtio" {
        format!(
            "      <driver name='qemu' type='{}' discard='unmap'/>",
            driver_type
        )
    } else {
        format!("      <driver name='qemu' type='{}'/>", driver_type)
    }
}

/// video_model が VirtIO Native Context (UI 専用値) かどうか。
pub fn is_virtio_native_context(video_model: &str) -> bool {
    video_model.trim() == VIDEO_MODEL_VIRTIO_NATIVE_CONTEXT
}

/// Native Context 用 hostmem (バイト)。VM メモリの 1/4 を目安に
/// 256MiB〜2GiB とし、PCI BAR のため 2 の累乗 (MiB) に切り下げる。
pub fn native_context_hostmem(memory_mb: i64) -> u64 {
    let mb = memory_mb;
    let mut hostmem_mb = (mb / 4).clamp(256, 2048);
    if mb > 0 {
        hostmem_mb = hostmem_mb.min(mb);
    }
    let mut pow2_mb: i64 = 256;
    while pow2_mb * 2 <= hostmem_mb {
        pow2_mb *= 2;
    }
    (pow2_mb as u64) * 1024 * 1024
}

/// libvirt XML から表示用 video_model を返す。
/// virtio GPU で qemu:override の drm_native_context=true が有効なら
/// "virtio-native-context"、それ以外は model type をそのまま返す。
pub fn video_model_from_xml(xml: &str) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return String::new();
    };
    let root = doc.root_element();
    let model_type = find_descendant(root, "video")
        .and_then(|v| child(v, "model"))
        .map(|m| attr(m, "type"))
        .unwrap_or_default();
    if model_type == "virtio" {
        for node in root.descendants() {
            if node.tag_name().name() == "property"
                && node.tag_name().namespace() == Some(QEMU_NS)
                && attr(node, "name") == "drm_native_context"
                && matches!(
                    attr(node, "value").trim().to_ascii_lowercase().as_str(),
                    "true" | "on" | "yes" | "1"
                )
            {
                return VIDEO_MODEL_VIRTIO_NATIVE_CONTEXT.to_string();
            }
        }
    }
    model_type
}

/// blob 利用に必須の memfd 共有メモリ定義行を返す。
pub fn native_context_memory_backing_lines() -> Vec<String> {
    vec![
        "  <memoryBacking>".to_string(),
        "    <source type='memfd'/>".to_string(),
        "    <access mode='shared'/>".to_string(),
        "  </memoryBacking>".to_string(),
    ]
}

/// モニタ解像度 (幅, 高さ) を返す。指定なし・不正なら None。
/// monitor_width/monitor_height、または "幅x高さ" 形式の monitor_resolution を受け付ける。
pub fn monitor_resolution(config: &Value) -> Option<(u32, u32)> {
    let mut w: i64 = 0;
    let mut h: i64 = 0;
    // Python 版: int(config.get("monitor_width") or 0) 等。どちらか不正なら両方 0。
    let parse_dim = |key: &str| -> Option<i64> {
        match cfg_get(config, key) {
            None => Some(0),
            Some(v) if val_is_falsy(v) => Some(0),
            Some(v) => val_to_i64(v),
        }
    };
    match (parse_dim("monitor_width"), parse_dim("monitor_height")) {
        (Some(pw), Some(ph)) => {
            w = pw;
            h = ph;
        }
        _ => {
            w = 0;
            h = 0;
        }
    }
    if w == 0 || h == 0 {
        let mr = cfg_str_or(config, "monitor_resolution", "")
            .trim()
            .to_ascii_lowercase();
        if let Some((w_s, h_s)) = mr.split_once('x') {
            match (w_s.trim().parse::<i64>(), h_s.trim().parse::<i64>()) {
                (Ok(pw), Ok(ph)) => {
                    w = pw;
                    h = ph;
                }
                _ => {
                    w = 0;
                    h = 0;
                }
            }
        }
    }
    if !(16..=16384).contains(&w) || !(16..=16384).contains(&h) {
        return None;
    }
    Some((w as u32, h as u32))
}

/// 定義 XML の qemu:override からモニタ解像度 (幅, 高さ) を返す。無ければ None。
pub fn monitor_resolution_from_xml(xml: &str) -> Option<(u32, u32)> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let mut w: Option<i64> = None;
    let mut h: Option<i64> = None;
    for node in root.descendants() {
        if node.tag_name().name() != "property" || node.tag_name().namespace() != Some(QEMU_NS) {
            continue;
        }
        match attr(node, "name").as_str() {
            "xres" => {
                if let Ok(v) = attr(node, "value").trim().parse::<i64>() {
                    w = Some(v);
                }
            }
            "yres" => {
                if let Ok(v) = attr(node, "value").trim().parse::<i64>() {
                    h = Some(v);
                }
            }
            _ => {}
        }
    }
    match (w, h) {
        (Some(w), Some(h)) if w != 0 && h != 0 => Some((w as u32, h as u32)),
        _ => None,
    }
}

/// virtio GPU へ QEMU プロパティを付与する qemu:override 行を返す。
/// Native Context (hostmem / drm_native_context) とモニタ解像度 (xres / yres) の両立に対応。
/// alias は libvirt が永続化するユーザー別名 ua-video0 を使う。
pub fn qemu_video_override_lines(
    video_model: &str,
    memory_mb: i64,
    monitor_res: Option<(u32, u32)>,
) -> Vec<String> {
    let mut props: Vec<String> = Vec::new();
    if is_virtio_native_context(video_model) {
        let hostmem = native_context_hostmem(memory_mb);
        props.push(format!(
            "        <qemu:property name='hostmem' type='unsigned' value='{}'/>",
            hostmem
        ));
        props.push(
            "        <qemu:property name='drm_native_context' type='bool' value='true'/>"
                .to_string(),
        );
    }
    if let Some((w, h)) = monitor_res {
        props.push(format!(
            "        <qemu:property name='xres' type='unsigned' value='{}'/>",
            w
        ));
        props.push(format!(
            "        <qemu:property name='yres' type='unsigned' value='{}'/>",
            h
        ));
    }
    if props.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "  <qemu:override>".to_string(),
        "    <qemu:device alias='ua-video0'>".to_string(),
        "      <qemu:frontend>".to_string(),
    ];
    lines.extend(props);
    lines.push("      </qemu:frontend>".to_string());
    lines.push("    </qemu:device>".to_string());
    lines.push("  </qemu:override>".to_string());
    lines
}

/// <video> ブロックの行を返す (作成・編集 XML 共通)。
/// qemu:override が必要な場合 (Native Context / モニタ解像度指定時) は alias ua-video0 を付与する。
pub fn video_lines(video_model: &str, monitor_res: Option<(u32, u32)>) -> Vec<String> {
    let needs_alias = is_virtio_native_context(video_model) || monitor_res.is_some();
    let mut lines = vec!["    <video>".to_string()];
    if is_virtio_native_context(video_model) {
        lines.push("      <model type='virtio' heads='1' primary='yes' blob='on'>".to_string());
        lines.push("        <acceleration accel3d='yes'/>".to_string());
        lines.push("      </model>".to_string());
        lines.push("      <alias name='ua-video0'/>".to_string());
    } else if video_model == "qxl" {
        lines.push(
            "      <model type='qxl' ram='65536' vram='65536' vgamem='16384' heads='1'/>"
                .to_string(),
        );
    } else if !video_model.is_empty() && video_model != "none" {
        lines.push(format!("      <model type='{}' heads='1'/>", video_model));
        if needs_alias {
            lines.push("      <alias name='ua-video0'/>".to_string());
        }
    } else if video_model.is_empty() {
        lines.push("      <model type='virtio' heads='1'/>".to_string());
        if needs_alias {
            lines.push("      <alias name='ua-video0'/>".to_string());
        }
    }
    lines.push("    </video>".to_string());
    lines
}

// ============================================================
// OVMF (UEFI ファームウェア) のパス解決
// ============================================================

/// CODE/VARS の実在ペアを返す。Debian と Arch (CachyOS) の両対応。
pub fn ovmf_pair(secure: bool) -> Option<(String, String)> {
    let candidates: &[(&str, &str)] = if secure {
        &[
            (
                "/usr/share/OVMF/OVMF_CODE_4M.ms.fd",
                "/usr/share/OVMF/OVMF_VARS_4M.ms.fd",
            ),
            // Arch/CachyOS (edk2-ovmf)。/usr/share/OVMF は /usr/share/edk2 への symlink の場合あり
            (
                "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd",
                "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
            ),
            (
                "/usr/share/edk2-ovmf/x64/OVMF_CODE.secboot.4m.fd",
                "/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd",
            ),
            (
                "/usr/share/OVMF/x64/OVMF_CODE.secboot.4m.fd",
                "/usr/share/OVMF/x64/OVMF_VARS.4m.fd",
            ),
        ]
    } else {
        &[
            (
                "/usr/share/OVMF/OVMF_CODE_4M.fd",
                "/usr/share/OVMF/OVMF_VARS_4M.fd",
            ),
            (
                "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
                "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
            ),
            (
                "/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd",
                "/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd",
            ),
            (
                "/usr/share/OVMF/x64/OVMF_CODE.4m.fd",
                "/usr/share/OVMF/x64/OVMF_VARS.4m.fd",
            ),
        ]
    };
    for (code, vars) in candidates {
        if Path::new(code).is_file() && Path::new(vars).is_file() {
            return Some((code.to_string(), vars.to_string()));
        }
    }
    None
}

/// UEFI 用の loader/nvram 行を返す。ファイルが無ければ空 (libvirt 自動解決に任せる)。
pub fn efi_loader_lines(vm_name: &str, secure: bool) -> Vec<String> {
    let Some((code, vars)) = ovmf_pair(secure) else {
        return Vec::new();
    };
    let nvram = format!("/var/lib/libvirt/qemu/nvram/{}_VARS.fd", vm_name);
    if secure {
        vec![
            format!(
                "    <loader readonly='yes' secure='yes' type='pflash' format='raw'>{}</loader>",
                code
            ),
            format!(
                "    <nvram template='{}' templateFormat='raw' format='raw'>{}</nvram>",
                vars, nvram
            ),
        ]
    } else {
        vec![
            format!(
                "    <loader readonly='yes' type='pflash' format='raw'>{}</loader>",
                code
            ),
            format!("    <nvram template='{}'>{}</nvram>", vars, nvram),
        ]
    }
}

// ============================================================
// Secure Boot 鍵登録 (CachyOS/Arch 対応)
// Arch 系 edk2-ovmf には鍵登録済み VARS テンプレートが無く空の変数ストアのため、
// SB 要求時は VM ごとの NVRAM へ virt-fw-vars で鍵を登録する。
// Debian 系の鍵登録済みテンプレート (.ms.fd) の場合は何もしない。
// ============================================================

// EFI Global Variable GUID (61dfe48b-ca93-d211-aa0d-00e098032b8c のリトルエンディアン表現)
const EFI_GLOBAL_GUID: [u8; 16] = [
    0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11, 0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c,
];
// 署名データベース用 GUID (virt-fw-vars が db/dbx に使う実効値・実機検証済み)
const EFI_IMAGE_SECURITY_DATABASE_GUID: [u8; 16] = [
    0xcb, 0xb2, 0x19, 0xd7, 0x3a, 0x3d, 0x96, 0x45, 0xa3, 0xbc, 0xda, 0xd0, 0x0e, 0x67, 0x65, 0x6f,
];
const EFI_VAR_ADDED: u8 = 0x3F;
const EFI_VAR_ALIGN: usize = 4;

fn read_u32_le(img: &[u8], off: usize) -> Option<u32> {
    let bytes = img.get(off..off + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// 認証変数ストア先頭を走査して返す。見つからなければ None。
fn sb_store_header_offset(img: &[u8]) -> Option<usize> {
    // VARIABLE_STORE_SIGNATURE (782cf3aa-7b94-9a43-a180-2e144ec37792)
    const SIG: [u8; 16] = [
        0x78, 0x2c, 0xf3, 0xaa, 0x7b, 0x94, 0x9a, 0x43, 0xa1, 0x80, 0x2e, 0x14, 0x4e, 0xc3, 0x77,
        0x92,
    ];
    let mut start = 0usize;
    while start + SIG.len() <= img.len() {
        let pos = img[start..]
            .windows(SIG.len())
            .position(|w| w == SIG)
            .map(|p| start + p)?;
        if pos + 28 <= img.len() {
            if let Some(size) = read_u32_le(img, pos + 16) {
                let fmt = img[pos + 20];
                if fmt == 0x5A && size > 0 && (size as usize) <= img.len() - pos {
                    return Some(pos);
                }
            }
        }
        start = pos + 1;
    }
    None
}

/// ストア内を 4 バイト刻みで走査し、有効 (VAR_ADDED) エントリを列挙する。
/// 起動後の reclaim で削除済みエントリやギャップが混在しても取りこぼさないよう
/// 再同期走査する。戻り値: (エントリオフセット, 名前, GUID, 属性, データ)。
fn sb_iter_live_vars(
    img: &[u8],
    store: usize,
    size: usize,
) -> Vec<(usize, String, [u8; 16], u32, Vec<u8>)> {
    let end = store + size;
    let limit = end.min(img.len());
    let mut off = store + 28;
    let mut found = Vec::new();
    while off + 60 <= end && off + 60 <= img.len() {
        if img[off] == 0xAA && img[off + 1] == 0x55 && img[off + 2] == EFI_VAR_ADDED {
            let attrs = read_u32_le(img, off + 4).unwrap_or(0);
            let nsize = read_u32_le(img, off + 36).unwrap_or(0) as usize;
            let dsize = read_u32_le(img, off + 40).unwrap_or(0) as usize;
            let mut guid = [0u8; 16];
            guid.copy_from_slice(&img[off + 44..off + 60]);
            if (2..=512).contains(&nsize)
                && nsize % 2 == 0
                && dsize <= 4 * 1024 * 1024
                && off + 60 + nsize + dsize <= limit
            {
                let name_bytes = &img[off + 60..off + 60 + nsize];
                let units: Vec<u16> = name_bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let name_full = String::from_utf16_lossy(&units);
                let name = name_full.trim_end_matches('\0');
                if !name.is_empty() && name.chars().all(|c| !c.is_control()) {
                    let data = img[off + 60 + nsize..off + 60 + nsize + dsize].to_vec();
                    found.push((off, name.to_string(), guid, attrs, data));
                    off += (60 + nsize + dsize + EFI_VAR_ALIGN - 1) & !(EFI_VAR_ALIGN - 1);
                    continue;
                }
            }
        }
        off += EFI_VAR_ALIGN;
    }
    found
}

/// NVRAM ファイル内の認証変数を {名前: (属性, データ)} で返す。失敗時は空。
/// PK/KEK は Global GUID、db 等は DB GUID で照合する (virt-fw-vars の実配置)。
/// 旧実装の誤登録 (db を別 GUID) は無視 = 未登録扱いとする。
fn sb_parse_vars(path: &str) -> HashMap<String, (u32, Vec<u8>)> {
    let mut result = HashMap::new();
    let Ok(img) = std::fs::read(path) else {
        return result;
    };
    let Some(store) = sb_store_header_offset(&img) else {
        return result;
    };
    let Some(size) = read_u32_le(&img, store + 16) else {
        return result;
    };
    for (_off, name, guid, attrs, data) in sb_iter_live_vars(&img, store, size as usize) {
        let accept = match name.as_str() {
            // virt-fw-vars は PK/KEK を Global GUID で書く (実機検証済み)
            "PK" | "KEK" => {
                guid == EFI_GLOBAL_GUID || guid == EFI_IMAGE_SECURITY_DATABASE_GUID
            }
            "db" | "dbx" | "dbt" | "dbr" | "dw" => guid == EFI_IMAGE_SECURITY_DATABASE_GUID,
            _ => guid == EFI_GLOBAL_GUID,
        };
        if accept {
            result.insert(name, (attrs, data));
        }
    }
    result
}

/// PK+db 登録済みなら true。SecureBoot/SetupMode があれば値も要求する。
/// virt-fw-vars 登録直後は SB/SM が未作成のため鍵の有無のみで判定する。
pub fn sb_nvram_enrolled(path: &str) -> bool {
    let vars = sb_parse_vars(path);
    if !vars.contains_key("PK") || !vars.contains_key("db") {
        return false;
    }
    if let Some((_, data)) = vars.get("SecureBoot") {
        if data.first() != Some(&0x01) {
            return false;
        }
    }
    if let Some((_, data)) = vars.get("SetupMode") {
        if data.first() != Some(&0x00) {
            return false;
        }
    }
    true
}

/// SB 用 VARS テンプレートの実在パスを返す。無ければ Err。
fn sb_find_template() -> Result<String, String> {
    if let Some((_, vars)) = ovmf_pair(true) {
        if Path::new(&vars).is_file() {
            return Ok(vars);
        }
    }
    // qemu ファームウェア記述子 JSON から secure-boot 対応テンプレートを探す
    let mut json_files: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/usr/share/qemu/firmware") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false) {
                json_files.push(path);
            }
        }
    }
    json_files.sort();
    for jf in json_files {
        let Ok(text) = std::fs::read_to_string(&jf) else {
            continue;
        };
        let Ok(desc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let feats = cfg_array(&desc, "features");
        let has_sb = feats
            .iter()
            .any(|f| f.as_str() == Some("secure-boot"));
        let tmpl = desc
            .get("mapping")
            .and_then(|m| m.get("nvram-template"))
            .and_then(|t| t.get("filename"))
            .and_then(|f| f.as_str())
            .unwrap_or("");
        if has_sb && !tmpl.is_empty() && Path::new(tmpl).is_file() {
            return Ok(tmpl.to_string());
        }
    }
    Err(
        "Secure Boot 用の NVRAM テンプレートが見つかりません (edk2-ovmf を確認してください)"
            .to_string(),
    )
}

/// 同期コマンドをタイムアウト付きで実行する。戻り値は (終了コード, stdout, stderr)。
fn run_sync_timeout(cmd: &str, args: &[&str], timeout_secs: u64) -> (i32, String, String) {
    use std::io::Read;
    let child = std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (-1, String::new(), format!("{}: {}", cmd, e)),
    };
    // 出力がパイプバッファを超えても詰まらないよう別スレッドで読み取る
    let stdout_thread = child.stdout.take().map(|mut so| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = so.read_to_string(&mut buf);
            buf
        })
    });
    let stderr_thread = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = se.read_to_string(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs.max(1));
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => break -1,
        }
    };
    let stdout = stdout_thread.and_then(|t| t.join().ok()).unwrap_or_default();
    let mut stderr = stderr_thread.and_then(|t| t.join().ok()).unwrap_or_default();
    if code == -1 && stderr.is_empty() {
        stderr = format!("Command timed out: {} {}", cmd, args.join(" "));
    }
    (code, stdout, stderr)
}

/// PATH から実行ファイルを探す (shutil.which 相当)。
fn which(cmd: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(cmd);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(candidate);
            }
        }
    }
    None
}

/// NVRAM ファイルを qemu 実行ユーザで読書きできるよう整える。
fn sb_chown_qemu(path: &str) {
    for owner in ["libvirt-qemu:libvirt-qemu", "libvirt-qemu:kvm", "qemu:kvm"] {
        let (code, _, _) = run_sync_timeout("chown", &[owner, path], 10);
        if code == 0 {
            break;
        }
    }
    let _ = run_sync_timeout("chmod", &["0600", path], 10);
}

/// SB 要求 VM の NVRAM に鍵が登録済みであることを保証する。
/// 登録済みなら何もしない。未登録ならテンプレートから virt-fw-vars で新規作成する
/// (Boot エントリは次回起動時に再生成される)。Python 版の RuntimeError は Err で返す。
pub fn ensure_sb_nvram(vm_name: &str) -> Result<(), String> {
    let nvram_path = format!("/var/lib/libvirt/qemu/nvram/{}_VARS.fd", vm_name);
    if Path::new(&nvram_path).is_file() && sb_nvram_enrolled(&nvram_path) {
        return Ok(());
    }
    let template = sb_find_template()?;
    if sb_nvram_enrolled(&template) {
        // 鍵登録済みテンプレート (Debian 系 .ms.fd) はコピーするだけ。
        // 既存 NVRAM がある場合は Boot エントリ保持のため触らない。
        if !Path::new(&nvram_path).is_file() {
            std::fs::copy(&template, &nvram_path)
                .map_err(|e| format!("NVRAM の作成に失敗しました: {}", e))?;
            sb_chown_qemu(&nvram_path);
        }
        return Ok(());
    }
    if which("virt-fw-vars").is_none() {
        return Err(
            "virt-fw-vars が見つかりません。Secure Boot の鍵登録に必要です \
             (CachyOS/Arch: sudo pacman -S virt-firmware)"
                .to_string(),
        );
    }
    if Path::new(&nvram_path).is_file() {
        std::fs::remove_file(&nvram_path)
            .map_err(|e| format!("NVRAM の作り直しに失敗しました: {}", e))?;
    }
    let pk_name = format!("VM-Manager {} Platform Key", vm_name);
    let (code, stdout, stderr) = run_sync_timeout(
        "virt-fw-vars",
        &[
            "-i",
            &template,
            "-o",
            &nvram_path,
            "--enroll-microsoft",
            "--microsoft-db",
            "all",
            "--microsoft-kek",
            "all",
            "--enroll-generate",
            &pk_name,
            "--sb",
        ],
        180,
    );
    if code != 0 {
        let detail = format!("{}\n{}", stderr, stdout);
        let detail = detail.trim();
        let tail: String = detail
            .chars()
            .skip(detail.chars().count().saturating_sub(500))
            .collect();
        return Err(format!("鍵登録に失敗しました (virt-fw-vars): {}", tail));
    }
    sb_chown_qemu(&nvram_path);
    if !sb_nvram_enrolled(&nvram_path) {
        return Err("鍵登録後の検証に失敗しました".to_string());
    }
    Ok(())
}

// ============================================================
// ディスクファイルのパーミッション
// ============================================================

/// libvirt-qemu が親ディレクトリを辿れるよう o+x を補う。
/// 一覧権限 (o+r) は付けず、既知パスの通過権限だけを足す。
pub fn ensure_qemu_traverse(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    let abs = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return,
        }
    };
    let mut dir = match abs.parent() {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    loop {
        match std::fs::metadata(&dir) {
            Ok(meta) => {
                let mode = meta.permissions().mode();
                if meta.is_dir() && mode & 0o001 == 0 {
                    let _ = std::fs::set_permissions(
                        &dir,
                        std::fs::Permissions::from_mode(mode | 0o001),
                    );
                }
            }
            Err(_) => return,
        }
        match dir.parent() {
            Some(parent) if parent != dir.as_path() => dir = parent.to_path_buf(),
            _ => return,
        }
    }
}

/// ボリュームのパーミッション修正。Debian/Arch の所有者差異を吸収する。
pub fn fix_vol_perms(path: &str) {
    ensure_qemu_traverse(path);
    for owner in [
        "libvirt-qemu:kvm",
        "libvirt-qemu:libvirt",
        "qemu:kvm",
        "root:kvm",
    ] {
        let (code, _, _) = run_sync_timeout("chown", &[owner, path], 10);
        if code == 0 {
            break;
        }
    }
    let _ = run_sync_timeout("chmod", &["0644", path], 10);
}

/// XML 中の書き込み可能な file ディスクの所有権を qemu ユーザ用に直す。
/// cdrom / readonly / block は触らない。disk 要素単体の XML も受け付ける。
pub fn fix_domain_disk_perms(xml: &str) {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return;
    };
    let root = doc.root_element();
    let disks: Vec<roxmltree::Node> = if root.has_tag_name("disk") {
        vec![root]
    } else {
        root.descendants()
            .filter(|n| n.has_tag_name("disk"))
            .collect()
    };
    for disk in disks {
        if attr(disk, "type") != "file" || attr(disk, "device") == "cdrom" {
            continue;
        }
        if child(disk, "readonly").is_some() {
            continue;
        }
        let Some(source) = child(disk, "source") else {
            continue;
        };
        let fpath = attr(source, "file");
        if !fpath.is_empty() && Path::new(&fpath).is_file() {
            fix_vol_perms(&fpath);
        }
    }
}

// ============================================================
// その他の XML 行ヘルパー
// ============================================================

/// ゲストのスタンバイ (ACPI S3) を有効にする <pm> 要素の XML 行。
///
/// suspend-to-disk (S4) は有効にしない。Debian の OVMF ファームウェア
/// 記述子に acpi-s4 が無く、UEFI VM の define が
/// "Unable to find 'efi' firmware that is compatible ..." で失敗するため
/// (Debian 版 app.py の _pm_lines と同一)。
pub fn pm_lines() -> Vec<String> {
    vec![
        "  <pm>".to_string(),
        "    <suspend-to-mem enabled='yes'/>".to_string(),
        "    <suspend-to-disk enabled='no'/>".to_string(),
        "  </pm>".to_string(),
    ]
}

/// QEMU ゲストエージェント用チャネルの XML 行。
pub fn guest_agent_channel_lines() -> Vec<String> {
    vec![
        "    <channel type='unix'>".to_string(),
        "      <target type='virtio' name='org.qemu.guest_agent.0'/>".to_string(),
        "    </channel>".to_string(),
    ]
}

/// vdagent チャネルの XML 行を返す。
/// SPICE 有効時は spicevmc、VNC のみの場合は qemu-vdagent (clipboard 有効) を使う。
pub fn vdagent_channel_lines(spice_enabled: bool) -> Vec<String> {
    if spice_enabled {
        vec![
            "    <channel type='spicevmc'>".to_string(),
            "      <target type='virtio' name='com.redhat.spice.0'/>".to_string(),
            "    </channel>".to_string(),
        ]
    } else {
        vec![
            "    <channel type='qemu-vdagent'>".to_string(),
            "      <source>".to_string(),
            "        <clipboard copypaste='yes'/>".to_string(),
            "        <mouse mode='client'/>".to_string(),
            "      </source>".to_string(),
            "      <target type='virtio' name='com.redhat.spice.0'/>".to_string(),
            "    </channel>".to_string(),
        ]
    }
}

/// VNC キーマップ名を安全な値に正規化する (既定: en-us)。
/// XML 注入を防ぐため、既存の keymap ファイル名かどうかも確認する。
pub fn normalize_vnc_keymap(value: Option<&str>) -> String {
    let name = value.map(|v| v.trim()).unwrap_or("");
    let valid_chars = !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid_chars {
        return "en-us".to_string();
    }
    for keymap_dir in ["/usr/share/qemu/keymaps", "/usr/share/qemu-kvm/keymaps"] {
        if Path::new(keymap_dir).join(name).is_file() {
            return name.to_string();
        }
    }
    // keymap ファイルが見つからない環境でも既定値だけは許可する
    if name == "en-us" || name == "ja" {
        name.to_string()
    } else {
        "en-us".to_string()
    }
}

/// config から vnc_keymap を読んで正規化する内部用。
fn cfg_vnc_keymap(config: &Value) -> String {
    match cfg_get(config, "vnc_keymap") {
        Some(Value::String(s)) => normalize_vnc_keymap(Some(s)),
        _ => normalize_vnc_keymap(None),
    }
}

// ============================================================
// 作成・編集 XML 共通の組み立て部品
// ============================================================

/// <clock> ブロックを追加する (作成・編集共通)。
fn append_clock(lines: &mut Vec<String>, hyperv_enabled: bool, clock_tuning: bool) {
    if hyperv_enabled {
        if clock_tuning {
            lines.push("  <clock offset='localtime'>".to_string());
            lines.push("    <timer name='rtc' tickpolicy='catchup'/>".to_string());
            lines.push("    <timer name='pit' tickpolicy='delay'/>".to_string());
            lines.push("    <timer name='hpet' present='no'/>".to_string());
            lines.push("    <timer name='hypervclock' present='yes'/>".to_string());
            lines.push("    <timer name='tsc' present='yes' mode='native'/>".to_string());
            lines.push("  </clock>".to_string());
        } else {
            lines.push("  <clock offset='localtime'>".to_string());
            lines.push("    <timer name='tsc' present='yes' mode='native'/>".to_string());
            lines.push("  </clock>".to_string());
        }
    } else if clock_tuning {
        lines.push("  <clock offset='localtime'>".to_string());
        lines.push("    <timer name='rtc' tickpolicy='catchup'/>".to_string());
        lines.push("    <timer name='pit' tickpolicy='delay'/>".to_string());
        lines.push("    <timer name='hpet' present='no'/>".to_string());
        lines.push("    <timer name='hypervclock' present='yes'/>".to_string());
        lines.push("  </clock>".to_string());
    } else {
        lines.push("  <clock offset='utc'/>".to_string());
    }
}

/// Hyper-V 拡張の <hyperv> ブロック内行を追加する。
fn append_hyperv_block(lines: &mut Vec<String>) {
    lines.push("    <hyperv>".to_string());
    lines.push("      <relaxed state='on'/>".to_string());
    lines.push("      <vapic state='on'/>".to_string());
    lines.push("      <spinlocks state='on' retries='8191'/>".to_string());
    lines.push("      <vpindex state='on'/>".to_string());
    lines.push("      <runtime state='on'/>".to_string());
    lines.push("      <synic state='on'/>".to_string());
    lines.push("      <stimer state='on'/>".to_string());
    lines.push("      <reset state='on'/>".to_string());
    lines.push("      <frequencies state='on'/>".to_string());
    lines.push("      <reenlightenment state='on'/>".to_string());
    lines.push("      <tlbflush state='on'/>".to_string());
    lines.push("      <ipi state='on'/>".to_string());
    lines.push("    </hyperv>".to_string());
    // Windows 時は kvm ドライバの ioapic で割り込み処理を高速化する
    lines.push("    <ioapic driver='kvm'/>".to_string());
}

/// SPICE graphics ブロックを追加する (作成・編集共通)。
fn append_spice_graphics(
    lines: &mut Vec<String>,
    spice_port: &str,
    spice_tls_port: &str,
    spice_listen: &str,
) {
    let mut spice_attrs = format!(
        "    <graphics type='spice' port='{}' autoport='yes' listen='{}'",
        spice_port, spice_listen
    );
    if !spice_tls_port.is_empty() {
        spice_attrs.push_str(&format!(" tlsPort='{}'", spice_tls_port));
    }
    spice_attrs.push('>');
    lines.push(spice_attrs);
    lines.push(format!(
        "      <listen type='address' address='{}'/>",
        spice_listen
    ));
    lines.push("      <image compression='off'/>".to_string());
    lines.push("      <playback compression='on'/>".to_string());
    lines.push("      <streaming mode='filter'/>".to_string());
    lines.push("      <clipboard copypaste='yes'/>".to_string());
    lines.push("      <filetransfer enable='yes'/>".to_string());
    lines.push("    </graphics>".to_string());
}

/// VNC graphics ブロックを追加する (作成・編集共通)。
fn append_vnc_graphics(
    lines: &mut Vec<String>,
    vnc_port: &str,
    vnc_listen: &str,
    vnc_keymap: &str,
) {
    lines.push(format!(
        "    <graphics type='vnc' port='{}' autoport='yes' listen='{}' keymap='{}'>",
        vnc_port, vnc_listen, vnc_keymap
    ));
    lines.push(format!(
        "      <listen type='address' address='{}'/>",
        vnc_listen
    ));
    lines.push("    </graphics>".to_string());
}

/// ネットワークインターフェースを追加する (作成・編集共通)。
#[allow(clippy::too_many_arguments)]
fn append_interface(
    lines: &mut Vec<String>,
    net_type: &str,
    net_source: &str,
    net_model: &str,
    net_mac: &str,
    hyperv_enabled: bool,
    vcpus: i64,
) {
    lines.push(format!("    <interface type='{}'>", net_type));
    if !net_mac.is_empty() {
        lines.push(format!("      <mac address='{}'/>", net_mac));
    }
    match net_type {
        "network" => lines.push(format!("      <source network='{}'/>", net_source)),
        "bridge" => lines.push(format!("      <source bridge='{}'/>", net_source)),
        "direct" => lines.push(format!("      <source dev='{}'/>", net_source)),
        _ => {}
    }
    lines.push(format!("      <model type='{}'/>", net_model));
    if hyperv_enabled && net_model == "virtio" && vhost_available() {
        // Windows+virtio-net 時は vhost 加速 + マルチキュー (vCPU 連動・上限 8)
        lines.push(format!(
            "      <driver name='vhost' queues='{}'/>",
            vcpus.clamp(1, 8)
        ));
    }
    lines.push("    </interface>".to_string());
}

/// PCI hostdev 群を追加する (作成・編集共通)。
fn append_pci_hostdevs(lines: &mut Vec<String>, hostdevs: &[Value]) {
    for hd in hostdevs {
        lines.push("    <hostdev mode='subsystem' type='pci' managed='yes'>".to_string());
        lines.push("      <source>".to_string());
        lines.push(format!(
            "        <address domain='{}' bus='{}' slot='{}' function='{}'/>",
            cfg_str(hd, "domain", "0x0000"),
            cfg_str(hd, "bus", "0x00"),
            cfg_str(hd, "slot", "0x00"),
            cfg_str(hd, "function", "0x0")
        ));
        lines.push("      </source>".to_string());
        lines.push("    </hostdev>".to_string());
    }
}

/// USB hostdev 群を追加する。既存分 (existing_usbs) は id そのまま、
/// 新規分 (usb_hostdevs) は 0x 接頭辞付きで出す Python 版の差異を保つ。
fn append_usb_hostdevs(lines: &mut Vec<String>, existing_usbs: &[Value], usb_hostdevs: &[Value]) {
    for uhd in existing_usbs {
        lines.push("    <hostdev mode='subsystem' type='usb' managed='yes'>".to_string());
        lines.push("      <source>".to_string());
        lines.push(format!(
            "        <vendor id='{}'/>",
            cfg_str(uhd, "vendor_id", "")
        ));
        lines.push(format!(
            "        <product id='{}'/>",
            cfg_str(uhd, "product_id", "")
        ));
        lines.push("      </source>".to_string());
        lines.push("    </hostdev>".to_string());
    }
    for uhd in usb_hostdevs {
        lines.push("    <hostdev mode='subsystem' type='usb' managed='yes'>".to_string());
        lines.push("      <source>".to_string());
        lines.push(format!(
            "        <vendor id='0x{}'/>",
            cfg_str(uhd, "vendor_id", "")
        ));
        lines.push(format!(
            "        <product id='0x{}'/>",
            cfg_str(uhd, "product_id", "")
        ));
        lines.push("      </source>".to_string());
        lines.push("    </hostdev>".to_string());
    }
}

/// devices 末尾 (video 以降) を追加する (作成・編集共通)。
#[allow(clippy::too_many_arguments)]
fn append_devices_tail(
    lines: &mut Vec<String>,
    video_model: &str,
    monitor_res: Option<(u32, u32)>,
    tpm_enabled: bool,
    sound_enabled: bool,
    channel_spice: bool,
    spice_enabled: bool,
    usb_tablet: bool,
    usb_redirector_1: bool,
    usb_redirector_2: bool,
    has_scsi: bool,
) {
    lines.extend(video_lines(video_model, monitor_res));
    if tpm_enabled {
        lines.push("    <tpm model='tpm-crb'>".to_string());
        lines.push("      <backend type='emulator'/>".to_string());
        lines.push("    </tpm>".to_string());
    }
    if sound_enabled {
        lines.push("    <sound model='ich9'/>".to_string());
    }
    if channel_spice {
        lines.extend(vdagent_channel_lines(spice_enabled));
    }
    lines.extend(guest_agent_channel_lines());
    if usb_tablet {
        lines.push("    <input type='tablet' bus='usb'/>".to_string());
    }
    if usb_redirector_1 {
        lines.push("    <redirdev bus='usb' type='spicevmc'/>".to_string());
    }
    if usb_redirector_2 {
        lines.push("    <redirdev bus='usb' type='spicevmc'/>".to_string());
    }
    if has_scsi {
        lines.push("    <controller type='scsi' index='0' model='virtio-scsi'/>".to_string());
    }
    lines.push("    <memballoon model='virtio'/>".to_string());
}

/// domain 冒頭 (name〜cpu) を追加する (作成・編集共通)。
/// uuid は編集時のみ渡す (作成時は None)。
#[allow(clippy::too_many_arguments)]
fn append_domain_head(
    lines: &mut Vec<String>,
    domain_type: &str,
    qemu_ns_attr: &str,
    name: &str,
    uuid: Option<&str>,
    memory_kb: i64,
    native_context: bool,
    vcpus: i64,
    cpu_pinning: bool,
    cpu_pinning_set: &str,
) {
    lines.push(format!("<domain type=\"{}\"{}>", domain_type, qemu_ns_attr));
    lines.push(format!("  <name>{}</name>", name));
    if let Some(uuid) = uuid {
        if !uuid.is_empty() {
            lines.push(format!("  <uuid>{}</uuid>", uuid));
        }
    }
    lines.push(format!("  <memory unit='KiB'>{}</memory>", memory_kb));
    lines.push(format!(
        "  <currentMemory unit='KiB'>{}</currentMemory>",
        memory_kb
    ));
    if native_context {
        lines.extend(native_context_memory_backing_lines());
    }
    lines.push(format!("  <vcpu placement='static'>{}</vcpu>", vcpus));
    if cpu_pinning && !cpu_pinning_set.is_empty() {
        lines.push("  <cputune>".to_string());
        for i in 0..vcpus {
            lines.push(format!(
                "    <vcpupin vcpu='{}' cpuset='{}'/>",
                i, cpu_pinning_set
            ));
        }
        lines.push("  </cputune>".to_string());
    }
    lines.push("  <cpu mode='host-passthrough' check='none'>".to_string());
    lines.push(format!(
        "    <topology sockets='1' dies='1' cores='{}' threads='1'/>",
        vcpus
    ));
    lines.push("  </cpu>".to_string());
}

/// ISO 1 件分から (パス, ターゲット) を取り出す。
/// dict 形式 {path, target} と文字列形式の両方を受ける。
fn iso_path_target(iso: &Value) -> (String, String) {
    match iso {
        Value::Object(_) => (
            cfg_str(iso, "path", "").trim().to_string(),
            cfg_str(iso, "target", "").trim().to_string(),
        ),
        _ => (
            val_to_string(iso).unwrap_or_default().trim().to_string(),
            String::new(),
        ),
    }
}

/// video_model の既定値解決と Native Context / モニタ解像度 / qemu 名前空間の判定。
/// 戻り値: (video_model, native_context, monitor_res, qemu_ns_attr)
fn resolve_video(
    config: &Value,
    spice_enabled: bool,
) -> (String, bool, Option<(u32, u32)>, String) {
    let mut video_model = cfg_str_or(config, "video_model", "");
    if video_model.is_empty() {
        video_model = if spice_enabled { "qxl" } else { "virtio" }.to_string();
    }
    let native_context = is_virtio_native_context(&video_model);
    let monitor_res = if video_model == "virtio" || native_context {
        monitor_resolution(config)
    } else {
        None
    };
    let qemu_ns_attr = if native_context || monitor_res.is_some() {
        format!(" xmlns:qemu='{}'", QEMU_NS)
    } else {
        String::new()
    };
    (video_model, native_context, monitor_res, qemu_ns_attr)
}

// ============================================================
// _build_edit_xml (VM 編集)
// ============================================================

/// 編集用 domain XML を生成する。Python 版が None を返す条件では Err を返す。
pub fn build_edit_xml_result(config: &Value) -> Result<String, String> {
    let name = cfg_str(config, "name", "");
    let domain_type = cfg_str(config, "domain_type", "kvm");
    let vcpus = cfg_i64(config, "vcpus", 2).ok_or("XMLの生成に失敗しました")?;
    let memory_mb = cfg_i64(config, "memory_mb", 4096).ok_or("XMLの生成に失敗しました")?;
    if vcpus < 1 || memory_mb < 1 {
        return Err("XMLの生成に失敗しました".to_string());
    }
    let memory_kb = memory_mb * 1024;
    let arch = cfg_str(config, "arch", "x86_64");
    let machine = cfg_str(config, "machine", DEFAULT_MACHINE_TYPE);
    let uefi = cfg_bool(config, "uefi", false);
    if want_secure_boot(config) && secure_boot_machine_error(&machine).is_some() {
        return Err("XMLの生成に失敗しました".to_string());
    }

    let vnc_enabled = cfg_bool(config, "vnc_enabled", true);
    let vnc_port = cfg_port(config, "vnc_port");
    let vnc_listen = cfg_str_or(config, "vnc_listen", "127.0.0.1");
    let vnc_keymap = cfg_vnc_keymap(config);
    let spice_enabled = cfg_bool(config, "spice_enabled", false);
    let spice_port = cfg_port(config, "spice_port");
    let spice_tls_port = cfg_str_or(config, "spice_tls_port", "");
    let spice_listen = cfg_str_or(config, "spice_listen", "127.0.0.1");

    let (video_model, native_context, monitor_res, qemu_ns_attr) =
        resolve_video(config, spice_enabled);
    let tpm_enabled = cfg_bool(config, "tpm_enabled", false);

    let net_type = cfg_str(config, "net_type", "network");
    let net_source = cfg_str(config, "net_source", "default");
    let net_model = cfg_str(config, "net_model", "virtio");
    let net_mac = cfg_str_or(config, "net_mac", "").trim().to_string();

    let mut existing_disks = cfg_array(config, "existing_disks");
    let disk_order = cfg_array(config, "disk_order");
    let new_disks = cfg_array(config, "disks");
    let iso_paths = cfg_array(config, "iso_paths");
    let hostdevs = cfg_array(config, "hostdevs");
    let existing_usbs = cfg_array(config, "existing_usbs");
    let usb_hostdevs = cfg_array(config, "usb_hostdevs");
    let boot_order = cfg_array(config, "boot_order");
    let mut boot_map: HashMap<String, usize> = HashMap::new();
    for (idx, dev) in boot_order.iter().enumerate() {
        if let Some(dev_name) = val_to_string(dev) {
            boot_map.insert(dev_name, idx + 1);
        }
    }

    let mut lines: Vec<String> = Vec::new();
    let cpu_pinning = cfg_bool(config, "cpu_pinning", false);
    let cpu_pinning_set = cfg_str_or(config, "cpu_pinning_set", "").trim().to_string();
    let uuid = cfg_str_or(config, "uuid", "");
    append_domain_head(
        &mut lines,
        &domain_type,
        &qemu_ns_attr,
        &name,
        Some(&uuid),
        memory_kb,
        native_context,
        vcpus,
        cpu_pinning,
        &cpu_pinning_set,
    );

    if uefi {
        let secure_boot = cfg_bool(config, "secure_boot", false);
        lines.push("  <os firmware='efi'>".to_string());
        lines.push(format!(
            "    <type arch='{}' machine='{}'>hvm</type>",
            arch, machine
        ));
        lines.push("    <firmware>".to_string());
        if secure_boot {
            // enrolled-keys=yes は要求しない (Arch 系記述子に無く define 失敗するため)
            lines.push("      <feature enabled='yes' name='secure-boot'/>".to_string());
            lines.push("    </firmware>".to_string());
            lines.extend(efi_loader_lines(&name, true));
        } else {
            lines.push("      <feature enabled='no' name='enrolled-keys'/>".to_string());
            lines.push("      <feature enabled='no' name='secure-boot'/>".to_string());
            lines.push("    </firmware>".to_string());
            lines.extend(efi_loader_lines(&name, false));
        }
        lines.push("    <bootmenu enable='yes'/>".to_string());
    } else {
        lines.push("  <os>".to_string());
        lines.push(format!(
            "    <type arch='{}' machine='{}'>hvm</type>",
            arch, machine
        ));
    }
    lines.push("  </os>".to_string());

    let hyperv_enabled = cfg_bool(config, "hyperv_enabled", false);
    let clock_tuning = cfg_bool(config, "clock_tuning", hyperv_enabled);
    let want_secure = uefi && cfg_bool(config, "secure_boot", false);
    if hyperv_enabled {
        lines.push("  <features>".to_string());
        lines.push("    <acpi/>".to_string());
        lines.push("    <apic/>".to_string());
        if want_secure {
            lines.push("    <smm state='on'/>".to_string());
        }
        append_hyperv_block(&mut lines);
        lines.push("  </features>".to_string());
    } else if want_secure {
        lines.push("  <features><acpi/><apic/><smm state='on'/></features>".to_string());
    } else {
        lines.push("  <features><acpi/><apic/></features>".to_string());
    }
    append_clock(&mut lines, hyperv_enabled, clock_tuning);
    lines.extend(pm_lines());
    lines.push("  <devices>".to_string());

    // disk_order に従って既存ディスクを並べ替える (残りは元の順で末尾へ)
    if !disk_order.is_empty() {
        let mut remaining = existing_disks;
        let mut reordered: Vec<Value> = Vec::new();
        for item in &disk_order {
            let target = match item {
                Value::Object(_) => cfg_str(item, "target", ""),
                _ => val_to_string(item).unwrap_or_default(),
            };
            if let Some(pos) = remaining
                .iter()
                .position(|ed| cfg_get(ed, "target_dev").is_some()
                    && cfg_str(ed, "target_dev", "") == target)
            {
                reordered.push(remaining.remove(pos));
            }
        }
        reordered.extend(remaining);
        existing_disks = reordered;
    }

    for ed in &existing_disks {
        let ed_type = cfg_str(ed, "type", "");
        let ed_device = cfg_str(ed, "device", "");
        lines.push(format!(
            "    <disk type='{}' device='{}'>",
            ed_type, ed_device
        ));
        lines.push(disk_driver_line(
            &cfg_str(ed, "driver_type", ""),
            &cfg_str(ed, "target_bus", "virtio"),
            hyperv_enabled,
        ));
        if ed_type == "file" && !cfg_str(ed, "source_file", "").is_empty() {
            lines.push(format!(
                "      <source file='{}'/>",
                cfg_str(ed, "source_file", "")
            ));
        } else if ed_type == "block" && !cfg_str(ed, "source_dev", "").is_empty() {
            lines.push(format!(
                "      <source dev='{}'/>",
                cfg_str(ed, "source_dev", "")
            ));
        } else if ed_type == "volume" {
            lines.push(format!(
                "      <source pool='{}' volume='{}'/>",
                cfg_str(ed, "source_pool", "default"),
                cfg_str(ed, "source_volume", "")
            ));
        } else if ed_type == "network" {
            lines.push(format!(
                "      <source protocol='{}' name='{}'/>",
                cfg_str(ed, "source_protocol", "iscsi"),
                cfg_str(ed, "source_name", "")
            ));
        }
        let target_dev = cfg_str(ed, "target_dev", "vda");
        let target_bus = cfg_str(ed, "target_bus", "virtio");
        lines.push(format!(
            "      <target dev='{}' bus='{}'/>",
            target_dev, target_bus
        ));
        if let Some(boot_n) = boot_map.get(&target_dev) {
            lines.push(format!("      <boot order='{}'/>", boot_n));
        }
        if cfg_bool(ed, "readonly", false) {
            lines.push("      <readonly/>".to_string());
        }
        lines.push("    </disk>".to_string());
    }

    for nd in &new_disks {
        match cfg_str(nd, "type", "").as_str() {
            "block_lun" => {
                lines.push("    <disk type='block' device='lun'>".to_string());
                lines.push(format!(
                    "      <driver name='qemu' type='{}'/>",
                    cfg_str(nd, "driver_type", "raw")
                ));
                lines.push(format!(
                    "      <source dev='{}'/>",
                    cfg_str(nd, "source_dev", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='scsi'/>",
                    cfg_str(nd, "target_dev", "sdb")
                ));
                lines.push("    </disk>".to_string());
            }
            "block" => {
                lines.push("    <disk type='block' device='disk'>".to_string());
                lines.push(format!(
                    "      <driver name='qemu' type='{}'/>",
                    cfg_str(nd, "driver_type", "raw")
                ));
                lines.push(format!(
                    "      <source dev='{}'/>",
                    cfg_str(nd, "source_dev", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='{}'/>",
                    cfg_str(nd, "target_dev", "vdb"),
                    cfg_str(nd, "target_bus", "virtio")
                ));
                lines.push("    </disk>".to_string());
            }
            "file" => {
                lines.push("    <disk type='file' device='disk'>".to_string());
                lines.push(disk_driver_line(
                    &cfg_str(nd, "driver_type", "qcow2"),
                    &cfg_str(nd, "target_bus", "virtio"),
                    hyperv_enabled,
                ));
                lines.push(format!(
                    "      <source file='{}'/>",
                    cfg_str(nd, "source_file", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='{}'/>",
                    cfg_str(nd, "target_dev", "vdb"),
                    cfg_str(nd, "target_bus", "virtio")
                ));
                lines.push("    </disk>".to_string());
            }
            _ => {}
        }
    }

    let mut iso_idx: u32 = 0;
    for iso in &iso_paths {
        let (iso_path, iso_target) = iso_path_target(iso);
        if !iso_path.is_empty() {
            let dev = if !iso_target.is_empty() {
                iso_target
            } else {
                format!("sd{}", char::from_u32(b'c' as u32 + iso_idx).unwrap_or('z'))
            };
            lines.push("    <disk type='file' device='cdrom'>".to_string());
            lines.push("      <driver name='qemu' type='raw'/>".to_string());
            lines.push(format!("      <source file='{}'/>", iso_path));
            lines.push(format!("      <target dev='{}' bus='sata'/>", dev));
            lines.push("      <readonly/>".to_string());
            lines.push("    </disk>".to_string());
            iso_idx += 1;
        }
    }

    if vnc_enabled {
        append_vnc_graphics(&mut lines, &vnc_port, &vnc_listen, &vnc_keymap);
    }
    if spice_enabled {
        append_spice_graphics(&mut lines, &spice_port, &spice_tls_port, &spice_listen);
    }
    if native_context {
        // GL 表示バックエンド。SPICE GL は distro の spice ビルド依存で
        // 起動できない場合があるため egl-headless を使い、VNC/SPICE(2D) は併用する。
        lines.push("    <graphics type='egl-headless'/>".to_string());
    }

    append_interface(
        &mut lines,
        &net_type,
        &net_source,
        &net_model,
        &net_mac,
        hyperv_enabled,
        vcpus,
    );
    append_pci_hostdevs(&mut lines, &hostdevs);
    append_usb_hostdevs(&mut lines, &existing_usbs, &usb_hostdevs);

    let sound_enabled = cfg_bool(config, "sound_enabled", false);
    let channel_spice = cfg_bool(config, "channel_spice", false);
    let usb_redirector_1 = cfg_bool(config, "usb_redirector_1", false);
    let usb_redirector_2 = cfg_bool(config, "usb_redirector_2", false);
    let usb_tablet = cfg_bool(config, "usb_tablet", false);
    let has_scsi = new_disks.iter().any(|nd| {
        cfg_str(nd, "target_bus", "") == "scsi" || cfg_str(nd, "type", "") == "block_lun"
    }) || existing_disks
        .iter()
        .any(|ed| cfg_str(ed, "target_bus", "") == "scsi");

    append_devices_tail(
        &mut lines,
        &video_model,
        monitor_res,
        tpm_enabled,
        sound_enabled,
        channel_spice,
        spice_enabled,
        usb_tablet,
        usb_redirector_1,
        usb_redirector_2,
        has_scsi,
    );
    lines.push("  </devices>".to_string());
    lines.extend(seclabel_lines());
    lines.extend(qemu_video_override_lines(&video_model, memory_mb, monitor_res));
    lines.push("</domain>".to_string());

    Ok(lines.join("\n"))
}

/// 編集用 domain XML を生成する。生成失敗時は空文字列を返す
/// (エラー理由が必要な場合は build_edit_xml_result を使う)。
pub fn build_edit_xml(config: &Value) -> String {
    build_edit_xml_result(config).unwrap_or_default()
}

// ============================================================
// _create_volume (ストレージプールへのボリューム作成)
// ============================================================

/// プール内に {vm_name}.qcow2 ボリュームを作成し、そのパスを返す。
/// Python 版と同じく、プールが無い / 作成も既存参照もできない場合は
/// 空文字列を Ok で返す (呼び出し側は空なら volume 参照の XML に切り替える)。
pub async fn create_volume(
    vm_name: &str,
    pool_name: &str,
    size_gb: u64,
) -> Result<String, String> {
    // プールの存在確認 (storagePoolLookupByName 相当)
    if virsh(&["pool-info", pool_name]).await.is_err() {
        return Ok(String::new());
    }
    let vol_name = format!("{}.qcow2", vm_name);
    let vol_xml = format!(
        "\n    <volume>\n      <name>{}</name>\n      <capacity unit='G'>{}</capacity>\n      <target>\n        <format type='qcow2'/>\n      </target>\n    </volume>",
        vol_name, size_gb
    );
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path: PathBuf = std::env::temp_dir().join(format!(
        "vmmanager-volume-{}-{}.xml",
        std::process::id(),
        n
    ));
    let created = match std::fs::write(&tmp_path, &vol_xml) {
        Ok(()) => {
            let tmp_str = tmp_path.to_string_lossy().to_string();
            let r = virsh(&["vol-create", pool_name, &tmp_str]).await;
            let _ = std::fs::remove_file(&tmp_path);
            r.is_ok()
        }
        Err(_) => false,
    };
    if !created {
        // 作成失敗時は既存ボリューム参照を試みる (storageVolLookupByName 相当)
        if virsh(&["vol-info", pool_name, &vol_name]).await.is_err() {
            return Ok(String::new());
        }
    }
    let vol_path = match virsh(&["vol-path", pool_name, &vol_name]).await {
        Ok(out) => out.trim().to_string(),
        Err(_) => String::new(),
    };
    if !vol_path.is_empty() {
        fix_vol_perms(&vol_path);
    }
    Ok(vol_path)
}

// ============================================================
// _build_vm_xml (VM 新規作成)
// ============================================================

/// 新規作成用 domain XML を生成する。Python 版が (None, エラー) を返す条件では
/// Err(エラー文) を返す。
pub fn build_vm_xml_result(config: &Value) -> Result<String, String> {
    let name = cfg_str(config, "name", "").trim().to_string();
    if name.is_empty() {
        return Err("VM名を入力してください".to_string());
    }
    let domain_type = cfg_str(config, "domain_type", "kvm");
    let vcpus = cfg_i64(config, "vcpus", 2).ok_or("vCPU数・メモリ容量が不正です")?;
    let memory_mb = cfg_i64(config, "memory_mb", 4096).ok_or("vCPU数・メモリ容量が不正です")?;
    if vcpus < 1 || memory_mb < 1 {
        return Err("vCPU数・メモリ容量が不正です".to_string());
    }
    let memory_kb = memory_mb * 1024;

    let arch = cfg_str(config, "arch", "x86_64");
    let machine = cfg_str(config, "machine", DEFAULT_MACHINE_TYPE);

    // disk_size_gb は数値・文字列 ("existing" 含む) の両方を受け付ける
    let disk_size_gb = cfg_str_or(config, "disk_size_gb", "");
    let disk_pool = cfg_str(config, "disk_pool", "default");
    let disk_bus = cfg_str(config, "disk_bus", "virtio");

    let net_type = cfg_str(config, "net_type", "network");
    let net_source = cfg_str(config, "net_source", "default");
    let net_model = cfg_str(config, "net_model", "virtio");
    let net_mac = cfg_str_or(config, "net_mac", "").trim().to_string();

    let vnc_port = cfg_port(config, "vnc_port");
    let vnc_listen = cfg_str_or(config, "vnc_listen", "127.0.0.1");
    let vnc_keymap = cfg_vnc_keymap(config);
    // Python 版は vnc_passwd を読み取るが XML には使わない
    let _vnc_passwd = cfg_str(config, "vnc_passwd", "");

    let spice_enabled = cfg_bool(config, "spice_enabled", false);
    let spice_port = cfg_port(config, "spice_port");
    let spice_tls_port = cfg_str_or(config, "spice_tls_port", "");
    let spice_listen = cfg_str_or(config, "spice_listen", "127.0.0.1");

    let (video_model, native_context, monitor_res, qemu_ns_attr) =
        resolve_video(config, spice_enabled);
    let tpm_enabled = cfg_bool(config, "tpm_enabled", false);
    let sound_enabled = cfg_bool(config, "sound_enabled", false);
    let channel_spice = cfg_bool(config, "channel_spice", false);
    let usb_redirector_1 = cfg_bool(config, "usb_redirector_1", false);
    let usb_redirector_2 = cfg_bool(config, "usb_redirector_2", false);
    let boot_order = cfg_array(config, "boot_order");

    let disks_config = cfg_array(config, "disks");
    let hostdevs = cfg_array(config, "hostdevs");
    let existing_usbs = cfg_array(config, "existing_usbs");
    let usb_hostdevs = cfg_array(config, "usb_hostdevs");

    let mut lines: Vec<String> = Vec::new();
    let cpu_pinning = cfg_bool(config, "cpu_pinning", false);
    let cpu_pinning_set = cfg_str_or(config, "cpu_pinning_set", "").trim().to_string();
    append_domain_head(
        &mut lines,
        &domain_type,
        &qemu_ns_attr,
        &name,
        None,
        memory_kb,
        native_context,
        vcpus,
        cpu_pinning,
        &cpu_pinning_set,
    );

    let uefi = cfg_bool(config, "uefi", false);
    let secure_boot = cfg_bool(config, "secure_boot", false);
    if uefi && secure_boot {
        if let Some(err) = secure_boot_machine_error(&machine) {
            return Err(err);
        }
    }
    if uefi {
        lines.push("  <os firmware='efi'>".to_string());
        lines.push(format!(
            "    <type arch='{}' machine='{}'>hvm</type>",
            arch, machine
        ));
        lines.push("    <firmware>".to_string());
        if secure_boot {
            // enrolled-keys=yes は要求しない (Arch 系記述子に無く define 失敗するため)
            lines.push("      <feature enabled='yes' name='secure-boot'/>".to_string());
            lines.push("    </firmware>".to_string());
            lines.extend(efi_loader_lines(&name, true));
        } else {
            lines.push("      <feature enabled='no' name='enrolled-keys'/>".to_string());
            lines.push("      <feature enabled='no' name='secure-boot'/>".to_string());
            lines.push("    </firmware>".to_string());
            lines.extend(efi_loader_lines(&name, false));
        }
        if !boot_order.is_empty() {
            for dev in &boot_order {
                lines.push(format!(
                    "    <boot dev='{}'/>",
                    val_to_string(dev).unwrap_or_default()
                ));
            }
        } else {
            lines.push("    <boot dev='hd'/>".to_string());
        }
        lines.push("    <bootmenu enable='yes'/>".to_string());
    } else {
        lines.push("  <os>".to_string());
        lines.push(format!(
            "    <type arch='{}' machine='{}'>hvm</type>",
            arch, machine
        ));
        if !boot_order.is_empty() {
            for dev in &boot_order {
                lines.push(format!(
                    "    <boot dev='{}'/>",
                    val_to_string(dev).unwrap_or_default()
                ));
            }
        } else {
            lines.push("    <boot dev='hd'/>".to_string());
        }
    }
    lines.push("  </os>".to_string());

    let hyperv_enabled = cfg_bool(config, "hyperv_enabled", false);
    let clock_tuning = cfg_bool(config, "clock_tuning", hyperv_enabled);
    lines.push("  <features>".to_string());
    lines.push("    <acpi/>".to_string());
    lines.push("    <apic/>".to_string());
    if uefi && secure_boot {
        lines.push("    <smm state='on'/>".to_string());
    }
    if hyperv_enabled {
        append_hyperv_block(&mut lines);
    }
    lines.push("  </features>".to_string());
    append_clock(&mut lines, hyperv_enabled, clock_tuning);
    lines.extend(pm_lines());
    lines.push("  <devices>".to_string());

    let disk_size_int: i64 = if disk_size_gb.is_empty() {
        0
    } else {
        disk_size_gb.trim().parse::<i64>().unwrap_or(0)
    };
    if disk_size_int > 0 {
        let disk_path = cfg_str(config, "_disk_path", "");
        if !disk_path.is_empty() {
            lines.push("    <disk type='file' device='disk'>".to_string());
            lines.push(disk_driver_line("qcow2", &disk_bus, hyperv_enabled));
            lines.push(format!("      <source file='{}'/>", disk_path));
            lines.push(format!(
                "      <target dev='vda' bus='{}'/>",
                disk_bus
            ));
            lines.push("    </disk>".to_string());
        } else {
            lines.push("    <disk type='volume' device='disk'>".to_string());
            lines.push(disk_driver_line("qcow2", &disk_bus, hyperv_enabled));
            lines.push(format!(
                "      <source pool='{}' volume='{}.qcow2'/>",
                disk_pool, name
            ));
            lines.push(format!(
                "      <target dev='vda' bus='{}'/>",
                disk_bus
            ));
            lines.push("    </disk>".to_string());
        }
    } else if disk_size_gb == "existing" {
        let existing_path = cfg_str(config, "existing_disk_path", "")
            .trim()
            .to_string();
        if !existing_path.is_empty() {
            lines.push("    <disk type='file' device='disk'>".to_string());
            lines.push(disk_driver_line("qcow2", &disk_bus, hyperv_enabled));
            lines.push(format!("      <source file='{}'/>", existing_path));
            lines.push(format!(
                "      <target dev='vda' bus='{}'/>",
                disk_bus
            ));
            lines.push("    </disk>".to_string());
        }
    }

    // 追加ディスクの既定デバイス文字 (b, c, d, ...)。Python 版は 15 件超で
    // IndexError になるが、ここでは文字を進めて生成を続ける。
    let dev_letter = |idx: usize| -> char { (b'b' + (idx as u8).min(24)) as char };
    let mut dev_idx: usize = 0;

    let iso_paths = cfg_array(config, "iso_paths");
    let mut iso_idx: u32 = 0;
    for iso in &iso_paths {
        let (iso_path, iso_target) = iso_path_target(iso);
        if !iso_path.is_empty() || !iso_target.is_empty() {
            let dev = if !iso_target.is_empty() {
                iso_target
            } else {
                format!("sd{}", char::from_u32(b'c' as u32 + iso_idx).unwrap_or('z'))
            };
            lines.push("    <disk type='file' device='cdrom'>".to_string());
            lines.push("      <driver name='qemu' type='raw'/>".to_string());
            if !iso_path.is_empty() {
                lines.push(format!("      <source file='{}'/>", iso_path));
            }
            lines.push(format!("      <target dev='{}' bus='sata'/>", dev));
            lines.push("      <readonly/>".to_string());
            lines.push("    </disk>".to_string());
            iso_idx += 1;
        }
    }

    for dc in &disks_config {
        match cfg_str(dc, "type", "").as_str() {
            "block_lun" => {
                lines.push("    <disk type='block' device='lun'>".to_string());
                lines.push(format!(
                    "      <driver name='qemu' type='{}'/>",
                    cfg_str(dc, "driver_type", "raw")
                ));
                lines.push(format!(
                    "      <source dev='{}'/>",
                    cfg_str(dc, "source_dev", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='{}'/>",
                    cfg_str(dc, "target_dev", &format!("sd{}", dev_letter(dev_idx))),
                    cfg_str(dc, "target_bus", "scsi")
                ));
                lines.push("    </disk>".to_string());
            }
            "block" => {
                let target_bus = cfg_str(dc, "target_bus", "virtio");
                lines.push("    <disk type='block' device='disk'>".to_string());
                lines.push(disk_driver_line(
                    &cfg_str(dc, "driver_type", "raw"),
                    &target_bus,
                    hyperv_enabled,
                ));
                lines.push(format!(
                    "      <source dev='{}'/>",
                    cfg_str(dc, "source_dev", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='{}'/>",
                    cfg_str(dc, "target_dev", &format!("vd{}", dev_letter(dev_idx))),
                    target_bus
                ));
                lines.push("    </disk>".to_string());
            }
            "file" => {
                let target_bus = cfg_str(dc, "target_bus", "virtio");
                lines.push("    <disk type='file' device='disk'>".to_string());
                lines.push(disk_driver_line(
                    &cfg_str(dc, "driver_type", "qcow2"),
                    &target_bus,
                    hyperv_enabled,
                ));
                lines.push(format!(
                    "      <source file='{}'/>",
                    cfg_str(dc, "source_file", "")
                ));
                lines.push(format!(
                    "      <target dev='{}' bus='{}'/>",
                    cfg_str(dc, "target_dev", &format!("vd{}", dev_letter(dev_idx))),
                    target_bus
                ));
                lines.push("    </disk>".to_string());
            }
            _ => {}
        }
        dev_idx += 1;
    }

    // 作成時は VNC を常に出す (編集時の vnc_enabled 切替は無い)
    append_vnc_graphics(&mut lines, &vnc_port, &vnc_listen, &vnc_keymap);
    if spice_enabled {
        append_spice_graphics(&mut lines, &spice_port, &spice_tls_port, &spice_listen);
    }
    if native_context {
        lines.push("    <graphics type='egl-headless'/>".to_string());
    }

    append_interface(
        &mut lines,
        &net_type,
        &net_source,
        &net_model,
        &net_mac,
        hyperv_enabled,
        vcpus,
    );
    append_pci_hostdevs(&mut lines, &hostdevs);
    append_usb_hostdevs(&mut lines, &existing_usbs, &usb_hostdevs);

    let usb_tablet = cfg_bool(config, "usb_tablet", false);
    let has_scsi = disks_config.iter().any(|dc| {
        cfg_str(dc, "target_bus", "") == "scsi" || cfg_str(dc, "type", "") == "block_lun"
    });

    append_devices_tail(
        &mut lines,
        &video_model,
        monitor_res,
        tpm_enabled,
        sound_enabled,
        channel_spice,
        spice_enabled,
        usb_tablet,
        usb_redirector_1,
        usb_redirector_2,
        has_scsi,
    );
    lines.push("  </devices>".to_string());
    lines.extend(seclabel_lines());
    lines.extend(qemu_video_override_lines(&video_model, memory_mb, monitor_res));
    lines.push("</domain>".to_string());

    Ok(lines.join("\n"))
}

/// 新規作成用 domain XML を生成する。生成失敗時は空文字列を返す
/// (エラー理由が必要な場合は build_vm_xml_result を使う)。
pub fn build_vm_xml(config: &Value) -> String {
    build_vm_xml_result(config).unwrap_or_default()
}
