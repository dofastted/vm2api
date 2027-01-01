use serde_json::{Map, Value, json};

use super::hardware::{check_mac_profile, check_mac_version, check_pc_profile};
use super::schema::{
    F, MAC_ARCH_WEIGHTS, MAC_PROFILE, MAC_VERSION, PC_PROFILE, rebuild_obj, rebuild_val,
};
use super::{
    Dropped, MAX_APPLE_OUIS, MAX_MACOS_VERSIONS, MAX_PAYLOAD_BYTES, MAX_PROFILES_PER_DB, SpecError,
    inspect, normalize_oui,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedInput {
    pub root: Map<String, Value>,
    pub profiles: Vec<Value>,
}

pub fn parse_database_input(content: &Value) -> Result<ParsedInput, SpecError> {
    let doc = match content {
        Value::String(text) => {
            if text.len() > MAX_PAYLOAD_BYTES {
                return Err(SpecError::new(
                    413,
                    "payload_too_large",
                    "内容超过 2 MiB 上限",
                ));
            }
            parse_text(text)?
        }
        Value::Array(_) | Value::Object(_) => {
            inspect(content, "")?;
            content.clone()
        }
        _ => {
            return Err(SpecError::new(
                400,
                "invalid_database",
                "content 应为 JSON / JSONL 文本",
            ));
        }
    };
    let mut out = ParsedInput::default();
    match doc {
        Value::Array(items) => out.profiles = items,
        Value::Object(mut root) => match root.remove("profiles") {
            Some(Value::Array(items)) => {
                out.profiles = items;
                out.root = root;
            }
            Some(_) => {
                return Err(SpecError::new(400, "invalid_database", "profiles 应为数组"));
            }
            None => out.profiles = vec![Value::Object(root)],
        },
        _ => {
            return Err(SpecError::new(
                400,
                "invalid_database",
                "应为 JSON 数组、{\"profiles\": [...]} 或 JSONL",
            ));
        }
    }
    if out.profiles.is_empty() {
        return Err(SpecError::new(400, "empty_database", "没有任何模板条目"));
    }
    if out.profiles.len() > MAX_PROFILES_PER_DB {
        return Err(SpecError::new(
            400,
            "too_many_profiles",
            format!("单库最多 {MAX_PROFILES_PER_DB} 条模板"),
        ));
    }
    Ok(out)
}

fn parse_text(text: &str) -> Result<Value, SpecError> {
    let t = text.trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err(SpecError::new(400, "empty_database", "没有任何模板条目"));
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        inspect(&v, "")?;
        return Ok(v);
    }
    let mut items = Vec::new();
    for (i, line) in t.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(l) {
            Ok(v @ Value::Object(_)) => {
                inspect(&v, &format!("line {}", i + 1))?;
                items.push(v);
            }
            _ => {
                return Err(SpecError::new(
                    400,
                    "invalid_json",
                    format!("第 {} 行不是合法的 JSON 对象", i + 1),
                ));
            }
        }
        if items.len() > MAX_PROFILES_PER_DB {
            return Err(SpecError::new(
                400,
                "too_many_profiles",
                format!("单库最多 {MAX_PROFILES_PER_DB} 条模板"),
            ));
        }
    }
    Ok(Value::Array(items))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbReport {
    pub macos_corpus: Option<Value>,
    pub linux_corpus: Option<Value>,
    pub windows_corpus: Option<Value>,
    pub pc_corpus: Option<Value>,
    pub macos_count: usize,
    pub linux_count: usize,
    pub windows_count: usize,
    pub pc_count: usize,
    pub total: usize,
    pub dropped: Dropped,
    pub warnings: Vec<String>,
    pub errors: Vec<Value>,
}

impl DbReport {
    pub fn entries(&self) -> usize {
        self.macos_count + self.linux_count + self.windows_count
    }

    pub fn valid(&self) -> bool {
        self.errors.is_empty() && self.entries() > 0
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        let mut k = Vec::new();
        if self.linux_count > 0 {
            k.push("linux");
        }
        if self.windows_count > 0 {
            k.push("windows");
        }
        if self.macos_count > 0 {
            k.push("macos");
        }
        k
    }

    pub fn to_json(&self) -> Value {
        json!({
            "valid": self.valid(),
            "total": self.total,
            "entries": self.entries(),
            "kinds": self.kinds(),
            "distribution": {
                "linux": self.linux_count,
                "windows": self.windows_count,
                "macos": self.macos_count,
                "pc": self.linux_count,
            },
            "stripped_fields": self.dropped.stripped,
            "ignored_fields": self.dropped.ignored,
            "warnings": self.warnings,
            "errors": self.errors,
        })
    }
}

pub fn sanitize_database(input: &ParsedInput) -> DbReport {
    sanitize_database_with_os(input, None)
}

pub fn sanitize_database_with_os(input: &ParsedInput, target_os_hint: Option<&str>) -> DbReport {
    let mut r = DbReport {
        total: input.profiles.len(),
        ..DbReport::default()
    };
    let hint_os = target_os_hint
        .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)))
        .or_else(|| {
            input
                .root
                .get("os")
                .or_else(|| input.root.get("target_os"))
                .and_then(Value::as_str)
                .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)))
        });
    let mut mac = Vec::new();
    let mut linux = Vec::new();
    let mut windows = Vec::new();
    for (i, entry) in input.profiles.iter().enumerate() {
        let path = format!("profiles[{i}]");
        let Some(o) = entry.as_object() else {
            r.errors
                .push(json!({ "index": i, "message": format!("{path} 应为对象") }));
            continue;
        };
        let is_mac = o.contains_key("model_identifier");
        let is_pc = ["system", "bios", "processor", "baseboard"]
            .iter()
            .any(|k| o.contains_key(*k));
        let entry_os = o
            .get("target_os")
            .or_else(|| o.get("os"))
            .or_else(|| o.get("os_release").and_then(|r| r.get("id")))
            .and_then(Value::as_str)
            .and_then(|s| crate::machine_spec::normalize_computer_os(Some(s)));
        let mut d = Dropped::default();
        if is_mac {
            match rebuild_obj(MAC_PROFILE, o, &path, &mut d)
                .and_then(|p| check_mac_profile(&p, &path).map(|()| p))
            {
                Ok(p) => {
                    r.dropped.merge(d);
                    mac.push(Value::Object(p));
                }
                Err(m) => r.errors.push(json!({ "index": i, "message": m })),
            }
        } else if is_pc {
            let mut stripped_entry = o.clone();
            stripped_entry.remove("os");
            stripped_entry.remove("target_os");
            match rebuild_obj(PC_PROFILE, &stripped_entry, &path, &mut d)
                .and_then(|p| check_pc_profile(&p, &path).map(|()| p))
            {
                Ok(p) => {
                    r.dropped.merge(d);
                    let bucket = entry_os.or(hint_os).unwrap_or("linux");
                    if bucket == "windows" {
                        windows.push(Value::Object(p));
                    } else {
                        linux.push(Value::Object(p));
                    }
                }
                Err(m) => r.errors.push(json!({ "index": i, "message": m })),
            }
        } else {
            r.errors.push(json!({
                "index": i,
                "message": format!("{path} 无法识别：既不是 macOS 模板（缺 model_identifier），也不是 PC DMI 模板（缺 system / bios / processor）")
            }));
        }
    }
    r.macos_count = mac.len();
    r.linux_count = linux.len();
    r.windows_count = windows.len();
    r.pc_count = linux.len();
    let mut root = Map::new();
    let mut root_drop = Dropped::default();
    for (k, v) in &input.root {
        let res = match k.as_str() {
            "macos_versions" => rebuild_val(
                F::ObjList(MAC_VERSION, MAX_MACOS_VERSIONS),
                v,
                k,
                &mut root_drop,
            )
            .and_then(|list| {
                let items = list.as_array().map(Vec::as_slice).unwrap_or(&[]);
                if items.is_empty() {
                    return Err("macos_versions 至少一项".to_string());
                }
                for (i, x) in items.iter().enumerate() {
                    let o = x.as_object().cloned().unwrap_or_default();
                    check_mac_version(&o, &format!("macos_versions[{i}]"))?;
                }
                Ok(list)
            }),
            "arch_weights" => arch_weights_ok(v, &mut root_drop),
            "apple_ouis" => match v.as_array() {
                Some(a) if a.len() <= MAX_APPLE_OUIS => {
                    let mut ok = Vec::new();
                    for x in a {
                        match x.as_str().and_then(normalize_oui) {
                            Some(o) => ok.push(Value::String(o)),
                            None => r
                                .warnings
                                .push("apple_ouis 中有非单播或格式错误的前缀，已忽略".into()),
                        }
                    }
                    Ok(Value::Array(ok))
                }
                _ => Err("apple_ouis 应为不超过 64 项的数组".to_string()),
            },
            "schema_version" | "note" | "os" | "target_os" => continue,
            _ => {
                root_drop.note(k, v);
                continue;
            }
        };
        match res {
            Ok(v) => {
                root.insert(k.clone(), v);
            }
            Err(m) => r.errors.push(json!({ "index": null, "message": m })),
        }
    }
    r.dropped.merge(root_drop);
    if !mac.is_empty() {
        let mut ouis: Vec<Value> = root
            .get("apple_ouis")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for o in &r.dropped.ouis {
            let v = Value::String(o.clone());
            if !ouis.contains(&v) {
                ouis.push(v);
            }
        }
        let mut corpus = Map::new();
        corpus.insert("schema_version".into(), json!(2));
        corpus.insert("profiles".into(), Value::Array(mac));
        for k in ["macos_versions", "arch_weights"] {
            if let Some(v) = root.get(k) {
                corpus.insert(k.into(), v.clone());
            }
        }
        if !ouis.is_empty() {
            corpus.insert("apple_ouis".into(), Value::Array(ouis));
        }
        r.macos_corpus = Some(Value::Object(corpus));
    } else if !root.is_empty() {
        r.warnings
            .push("没有 macOS 机型模板，macos_versions / apple_ouis 等根字段未使用".into());
    }
    if !linux.is_empty() {
        r.linux_corpus = Some(Value::Array(linux.clone()));
        r.pc_corpus = Some(Value::Array(linux));
    }
    if !windows.is_empty() {
        r.windows_corpus = Some(Value::Array(windows));
    }
    r
}

pub(super) fn arch_weights_cover(weights: &Value, profiles: &[Value]) -> Result<(), String> {
    let covered = profiles.iter().any(|p| {
        p.get("arch")
            .and_then(Value::as_str)
            .and_then(|a| weights.get(a))
            .and_then(Value::as_i64)
            .is_some_and(|w| w > 0)
    });
    if profiles.is_empty() || covered {
        Ok(())
    } else {
        Err("arch_weights 给现有 macOS 模板的架构权重都是 0（kin-computer 会拒收整个库）".into())
    }
}

pub(super) fn arch_weights_ok(v: &Value, d: &mut Dropped) -> Result<Value, String> {
    let w = rebuild_val(F::Obj(MAC_ARCH_WEIGHTS), v, "arch_weights", d)?;
    let sum: i64 = ["arm64", "x64"]
        .iter()
        .filter_map(|a| w.get(*a).and_then(Value::as_i64))
        .sum();
    if sum <= 0 {
        Err("arch_weights 至少一项大于 0".to_string())
    } else {
        Ok(w)
    }
}

pub fn database_template(kind: &str) -> Option<Value> {
    match kind {
        "linux" | "pc" => Some(json!([{
            "profile_id": "Workstation/Example/Linux-WS500",
            "category": "Desktop",
            "bios": { "Vendor": "Example Firmware Corp.", "Version": "1.0.0", "Release Date": "06/15/2024" },
            "system": { "Manufacturer": "Example Systems", "Product Name": "Workstation WS-500", "Family": "Workstation" },
            "baseboard": { "Manufacturer": "Example Systems", "Product Name": "MB-WS500" },
            "chassis": { "Manufacturer": "Example Systems", "Type": "Desktop" },
            "processor": {
                "Manufacturer": "Intel(R) Corporation", "Version": "13th Gen Intel(R) Core(TM) i5-13500",
                "core_count_num": 14, "thread_count_num": 20, "cpuid_vendor": "GenuineIntel",
                "cpu_model_id": "13th Gen Intel(R) Core(TM) i5-13500"
            },
            "mem_devices": [{ "Size": "16 GB", "Type": "DDR5", "Speed": "4800 MT/s", "Manufacturer": "Example Memory" }],
            "disk_hint": { "bus": "nvme", "model": "NVMe SSD 512GB" },
            "os_release": { "id": "debian", "version_id": "13", "pretty_name": "Debian GNU/Linux 13 (trixie)" }
        }])),
        "windows" => Some(json!([{
            "target_os": "windows",
            "profile_id": "Desktop/Example/Win-WS700",
            "category": "Desktop",
            "bios": { "Vendor": "Example Firmware Corp.", "Version": "2.1.0", "Release Date": "09/10/2024" },
            "system": { "Manufacturer": "Example Systems", "Product Name": "Workstation WS-700", "Family": "Workstation" },
            "baseboard": { "Manufacturer": "Example Systems", "Product Name": "MB-WS700" },
            "chassis": { "Manufacturer": "Example Systems", "Type": "Desktop" },
            "processor": {
                "Manufacturer": "Intel(R) Corporation", "Version": "13th Gen Intel(R) Core(TM) i7-13700",
                "core_count_num": 16, "thread_count_num": 24, "cpuid_vendor": "GenuineIntel",
                "cpu_model_id": "13th Gen Intel(R) Core(TM) i7-13700"
            },
            "mem_devices": [{ "Size": "32 GB", "Type": "DDR5", "Speed": "4800 MT/s", "Manufacturer": "Example Memory" }],
            "disk_hint": { "bus": "nvme", "model": "NVMe SSD 1TB" }
        }])),
        "macos" => Some(json!({
            "schema_version": 2,
            "profiles": [{
                "model_identifier": "Mac15,3",
                "arch": "arm64",
                "model_name": "MacBook Pro",
                "marketing_name": "MacBook Pro (14-inch, M3)",
                "chip_brand": "Apple M3",
                "cores": { "total": 8, "perf": 4, "eff": 4 },
                "threads": 8,
                "ram_options_gb": [16, 24],
                "ssd_models": ["APPLE SSD AP0512Z"],
                "en0": "wifi",
                "min_macos": "14.1"
            }]
        })),
        _ => None,
    }
}
