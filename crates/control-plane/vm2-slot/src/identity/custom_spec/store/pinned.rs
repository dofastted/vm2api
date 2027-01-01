use std::path::Path;

use serde_json::{Map, Value, json};

use crate::env::SlotEnv;
use crate::jscompat_local::json::JsValue;

use super::super::schema::{has_fixed_identifier, printable};
use super::{
    ComputerSource, ComputerSpecStore, MAX_PAYLOAD_BYTES, PINNED_FILES, SHARED_DB_ID, SPEC_ID,
    SpecError, computer_specs_root, inspect, parse_database_input, read_regular,
    sanitize_database_with_os, sanitize_spec_input, sha256_hex,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerInput {
    pub flag: &'static str,
    pub path: String,
    pub corpus_mode: Option<&'static str>,
}

impl ComputerInput {
    pub fn required_flags(&self) -> Vec<&'static str> {
        let mut v = vec![self.flag];
        if self.corpus_mode.is_some() {
            v.push("--corpus-mode");
        }
        v
    }
}

pub fn record_computer_source(vm: &JsValue) -> ComputerSource {
    vm.get("computer_source")
        .and_then(JsValue::as_str)
        .and_then(ComputerSource::parse)
        .unwrap_or(ComputerSource::Builtin)
}

/// Missing or digest-mismatched pinned copy must error; never silently fall back to builtin.
pub fn slot_computer_input(
    project_root: &str,
    env: &SlotEnv,
    vm: &JsValue,
) -> Result<Option<ComputerInput>, SpecError> {
    let source = record_computer_source(vm);
    if matches!(source, ComputerSource::Builtin | ComputerSource::Synthetic) {
        return Ok(None);
    }
    let missing = || {
        SpecError::new(
            409,
            "computer_spec_snapshot_missing",
            "槽位的自定义规格 / 真机库固定副本缺失或已损坏，无法按原来源重建计算机",
        )
    };
    let snap = vm.get("computer_spec_snapshot").ok_or_else(missing)?;
    if source == ComputerSource::MergedPreferUser
        && snap.get("file").is_some_and(JsValue::is_null)
        && snap.get("entries").and_then(JsValue::as_f64) == Some(0.0)
    {
        return Ok(None);
    }
    let file = snap.get("file").and_then(JsValue::as_str).unwrap_or("");
    let os = snap.get("os").and_then(JsValue::as_str).unwrap_or("");
    let digest = snap.get("sha256").and_then(JsValue::as_str).unwrap_or("");
    if !PINNED_FILES.contains(&file) || digest.is_empty() {
        return Err(missing());
    }
    let id = vm.get("id").and_then(JsValue::as_str).unwrap_or("");
    let store = ComputerSpecStore::new(computer_specs_root(project_root, env));
    let path = store.safe_slot_dir(id).ok_or_else(missing)?.join(file);
    let bytes = read_regular(&path, MAX_PAYLOAD_BYTES as u64).map_err(|_| missing())?;
    if sha256_hex(&bytes) != digest {
        return Err(missing());
    }
    if !pinned_content_ok(file, os, &bytes) {
        return Err(missing());
    }
    let flag = match file {
        "spec.json" => "--spec-file",
        "macos-corpus.json" => "--macos-corpus",
        "linux-corpus.json" => "--linux-corpus",
        "windows-corpus.json" => "--windows-corpus",
        _ => "--pc-corpus",
    };
    if (flag == "--spec-file") != (source == ComputerSource::CustomSpec) {
        return Err(missing());
    }
    Ok(Some(ComputerInput {
        flag,
        path: path.to_string_lossy().into_owned(),
        corpus_mode: source.corpus_mode(),
    }))
}

const PC_KIN_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "system",
        &[
            ("manufacturer", "Manufacturer"),
            ("product_name", "Product Name"),
            ("version", "Version"),
            ("sku", "SKU Number"),
            ("family", "Family"),
        ],
    ),
    (
        "bios",
        &[
            ("bios_vendor", "Vendor"),
            ("bios_version", "Version"),
            ("bios_date", "Release Date"),
        ],
    ),
    (
        "baseboard",
        &[
            ("board_manufacturer", "Manufacturer"),
            ("board_product", "Product Name"),
        ],
    ),
    ("chassis", &[("chassis_type", "Type")]),
    (
        "processor",
        &[
            ("cpu_model", "Version"),
            ("cpuid_vendor", "cpuid_vendor"),
            ("cores", "cores"),
            ("threads", "threads"),
        ],
    ),
    ("disk_hint", &[("disk_model", "model")]),
];

/// Digest match alone is insufficient: verify pinned bytes match kin-computer's structure and contain no secrets.
fn pinned_content_ok(file: &str, os: &str, bytes: &[u8]) -> bool {
    let Ok(doc) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    if inspect(&doc, "").is_err() {
        return false;
    }
    let mac = |p: &Value| {
        p.get("model_identifier")
            .and_then(Value::as_str)
            .is_some_and(|m| !m.trim().is_empty())
    };
    let pc = |p: &Value| {
        p.is_object()
            && PC_KIN_SECTIONS
                .iter()
                .all(|(k, _)| p.get(*k).is_none_or(Value::is_object))
            && ["system", "bios", "baseboard", "processor"]
                .iter()
                .any(|k| p.get(*k).is_some_and(Value::is_object))
    };
    let all = |a: Option<&Vec<Value>>, f: &dyn Fn(&Value) -> bool| {
        a.is_some_and(|a| !a.is_empty() && a.iter().all(f))
    };
    match (file, os == "macos") {
        ("spec.json", true) => mac(&doc),
        ("spec.json", false) => pc(&doc),
        ("macos-corpus.json", true) => {
            doc.get("schema_version").and_then(Value::as_u64) == Some(2)
                && all(doc.get("profiles").and_then(Value::as_array), &mac)
        }
        ("pc-corpus.json" | "linux-corpus.json" | "windows-corpus.json", false) => {
            all(doc.as_array(), &pc)
        }
        _ => false,
    }
}

fn spec_input_from_kin(kin: &Map<String, Value>, os: &str, name: &str) -> Value {
    let mut hw = Map::new();
    let mut preset = Map::new();
    let mut mac_oui = Value::Null;
    for (k, v) in kin {
        match k.as_str() {
            "locale" | "theme" | "timezone" => {
                preset.insert(k.clone(), v.clone());
            }
            "mac_oui" => mac_oui = v.clone(),
            "cores" if os == "macos" => {
                for (src, dst) in [
                    ("total", "cores_total"),
                    ("perf", "cores_perf"),
                    ("eff", "cores_eff"),
                ] {
                    if let Some(x) = v.get(src) {
                        hw.insert(dst.into(), x.clone());
                    }
                }
            }
            "macos_product_version" if os == "macos" => {
                hw.insert("macos_version".into(), v.clone());
            }
            "macos_build_version" if os == "macos" => {
                hw.insert("macos_build".into(), v.clone());
            }
            section if os != "macos" && v.is_object() => {
                match PC_KIN_SECTIONS.iter().find(|(s, _)| *s == section) {
                    Some((_, pairs)) => {
                        for (form, smbios) in *pairs {
                            if let Some(x) = v.get(*smbios) {
                                hw.insert((*form).into(), x.clone());
                            }
                        }
                    }
                    None => {
                        hw.insert(k.clone(), v.clone());
                    }
                }
            }
            _ => {
                hw.insert(k.clone(), v.clone());
            }
        }
    }
    json!({ "name": name, "os": os, "hardware": hw, "preset": preset, "mac_oui": mac_oui })
}

pub fn export_slot_source(
    project_root: &str,
    env: &SlotEnv,
    vm: &JsValue,
) -> Result<Option<Value>, SpecError> {
    let source = record_computer_source(vm);
    if matches!(source, ComputerSource::Builtin | ComputerSource::Synthetic) {
        return Ok(None);
    }
    let snap = vm
        .get("computer_spec_snapshot")
        .map(crate::json_bridge::to_serde)
        .unwrap_or(Value::Null);
    let input = slot_computer_input(project_root, env, vm)?;
    let missing = || {
        SpecError::new(
            409,
            "computer_spec_snapshot_missing",
            "槽位的自定义规格 / 真机库固定副本缺失或已损坏，无法导出",
        )
    };
    let content = match input {
        None => Value::Null,
        Some(i) => {
            let bytes = read_regular(Path::new(&i.path), MAX_PAYLOAD_BYTES as u64)
                .map_err(|_| missing())?;
            if Some(sha256_hex(&bytes).as_str()) != snap.get("sha256").and_then(Value::as_str) {
                return Err(missing());
            }
            serde_json::from_slice::<Value>(&bytes).map_err(|_| missing())?
        }
    };
    Ok(Some(json!({
        "source": source.as_str(),
        "spec_id": snap.get("spec_id").cloned().unwrap_or(Value::Null),
        "os": snap.get("os").cloned().unwrap_or(Value::Null),
        "name": snap.get("name").cloned().unwrap_or(Value::Null),
        "sha256": snap.get("sha256").cloned().unwrap_or(Value::Null),
        "content": content,
    })))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackagedSource {
    pub source: ComputerSource,
    pub os: &'static str,
    pub doc: Value,
}

/// Re-validates imported package `computer_spec` with full intake rules; never trust exported bytes.
pub fn parse_packaged_source(v: &Value) -> Result<PackagedSource, SpecError> {
    inspect(v, "computer_spec")?;
    let bad = |m: &str| SpecError::new(400, "invalid_package", format!("computer_spec：{m}"));
    let o = v.as_object().ok_or_else(|| bad("应为对象"))?;
    let source = o
        .get("source")
        .and_then(Value::as_str)
        .and_then(ComputerSource::parse)
        .filter(|s| !matches!(s, ComputerSource::Builtin | ComputerSource::Synthetic))
        .ok_or_else(|| bad("source 无效"))?;
    let os = match crate::machine_spec::normalize_computer_os(o.get("os").and_then(Value::as_str)) {
        Some(os @ ("linux" | "macos" | "windows")) => os,
        _ => return Err(bad("仅支持 linux、macos 或 windows 系统规格")),
    };
    let name = o
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| {
            !n.is_empty() && n.chars().count() <= 64 && printable(n) && !has_fixed_identifier(n)
        })
        .unwrap_or("导入的规格");
    let content = o.get("content").cloned().unwrap_or(Value::Null);
    let doc = match source {
        ComputerSource::CustomSpec => {
            let kin = content.as_object().ok_or_else(|| bad("content 应为对象"))?;
            let b = sanitize_spec_input(&spec_input_from_kin(kin, os, name))?;
            if b.os != os {
                return Err(bad("规格系统与 os 不一致"));
            }
            let id = o
                .get("spec_id")
                .and_then(Value::as_str)
                .filter(|s| SPEC_ID.is_match(s));
            let mut doc = json!({
                "id": id,
                "name": b.name,
                "os": b.os,
                "hardware": b.hardware,
                "preset": b.preset,
            });
            if let Some(m) = b.mac_oui {
                doc["mac_oui"] = json!(m);
            }
            doc
        }
        _ => {
            let kind = os;
            let mut section = Map::new();
            let mut entries = Vec::new();
            if content.is_null() {
                if source != ComputerSource::MergedPreferUser {
                    return Err(bad("content 缺失"));
                }
            } else {
                let report = sanitize_database_with_os(&parse_database_input(&content)?, Some(os));
                if !report.valid() || report.kinds() != vec![kind] {
                    let first = report
                        .errors
                        .first()
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("模板与系统不一致")
                        .to_string();
                    return Err(SpecError::new(400, "invalid_database", first));
                }
                let corpus = match kind {
                    "macos" => report.macos_corpus,
                    "windows" => report.windows_corpus,
                    _ => report.linux_corpus,
                }
                .unwrap_or(Value::Null);
                let profiles = match &corpus {
                    Value::Array(a) => a.clone(),
                    c => c
                        .get("profiles")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                };
                entries = profiles
                    .into_iter()
                    .map(|p| json!({ "profile": p }))
                    .collect();
                for k in ["macos_versions", "apple_ouis", "arch_weights"] {
                    if let Some(x) = corpus.get(k) {
                        section.insert(k.into(), x.clone());
                    }
                }
            }
            section.insert("entries".into(), Value::Array(entries));
            let mut doc = json!({ "id": SHARED_DB_ID, "name": name });
            doc[kind] = Value::Object(section);
            ComputerSpecStore::check_final_database(&doc)?;
            doc
        }
    };
    Ok(PackagedSource { source, os, doc })
}
