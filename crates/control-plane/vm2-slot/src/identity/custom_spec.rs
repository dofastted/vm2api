use crate::jscompat_local::json::js_trim;

use super::projection;

mod database;
mod hardware;
mod schema;
mod store;

pub use database::{
    DbReport, ParsedInput, database_template, parse_database_input, sanitize_database,
    sanitize_database_with_os,
};
pub use hardware::{
    BUNDLED_MACOS_RELEASES, MAC_CHASSIS_NAMES, SpecBody, effective_min_macos, sanitize_spec_input,
    spec_kin_file,
};
pub use schema::{
    Dropped, IDENTIFIER_KEYS, REDACTED, inspect, is_identifier_key, key_label, normalize_key,
    normalize_oui,
};
pub use store::{
    ComputerInput, ComputerSpecStore, ImportMode, ImportOutcome, PackagedSource, SHARED_DB_ID,
    computer_specs_root, database_empty, database_supports, export_slot_source,
    parse_packaged_source, record_computer_source, slot_computer_input, sweep_orphan_slot_pins,
};

pub const MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// kin-computer reads at most 200 profiles from one corpus file.
pub const MAX_PROFILES_PER_DB: usize = 200;
pub const MAX_SHARED_DB_ENTRIES: usize = 3 * MAX_PROFILES_PER_DB;
pub const MAX_SHARED_SPECS: usize = 100;
pub const MAX_DEPTH: usize = 8;
const MAX_MACOS_VERSIONS: usize = 50;
const MAX_APPLE_OUIS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerSource {
    Builtin,
    Synthetic,
    UserDb,
    MergedPreferUser,
    CustomSpec,
}

impl ComputerSource {
    pub fn parse(raw: &str) -> Option<Self> {
        match js_trim(raw) {
            "builtin" => Some(Self::Builtin),
            "synthetic" | "algorithm" => Some(Self::Synthetic),
            "user_db" => Some(Self::UserDb),
            "merged_prefer_user" => Some(Self::MergedPreferUser),
            "custom_spec" => Some(Self::CustomSpec),
            "shared_db" => Some(Self::UserDb),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Synthetic => "synthetic",
            Self::UserDb => "user_db",
            Self::MergedPreferUser => "merged_prefer_user",
            Self::CustomSpec => "custom_spec",
        }
    }

    pub fn corpus_mode(self) -> Option<&'static str> {
        match self {
            Self::UserDb => Some("replace"),
            Self::MergedPreferUser => Some("merge_prefer_custom"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequest {
    pub source: ComputerSource,
    pub db_id: Option<String>,
    pub spec_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub path: Option<String>,
}

impl SpecError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            path: None,
        }
    }

    fn at(mut self, path: &str) -> Self {
        self.path = Some(path.to_string());
        self
    }

    fn not_found() -> Self {
        Self::new(404, "not_found", "规格或真机库不存在")
    }
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::{Map, Value, json};

    use crate::env::SlotEnv;
    use crate::jscompat_local::json::JsValue;

    use super::*;

    mod intake;
    mod persistence;

    const MAC_SAMPLE: &str =
        include_str!("../../tests/fixtures/computer-corpus/macos_machine_profiles.sample.json");
    const PC_SAMPLE: &str =
        include_str!("../../tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json");

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "vm2-custom-spec-{tag}-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn pc_spec(name: &str) -> Value {
        json!({
            "name": name,
            "os": "linux",
            "hardware": {
                "manufacturer": "Dell Inc.",
                "product_name": "OptiPlex 7010",
                "cpu_model": "Intel Core i5-13500",
                "cpuid_vendor": "GenuineIntel",
                "cores": 6,
                "threads": 12,
                "ram_gb": 16,
                "bios_vendor": "Dell Inc.",
                "chassis_type": "Desktop",
                "disk_model": "PM9A1",
                "serial_number": "C02XXXXXXX",
                "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107"
            },
            "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
            "mac_oui": "3C-22-FB"
        })
    }

    fn mac_spec(name: &str) -> Value {
        json!({
            "name": name,
            "os": "macos",
            "hardware": {
                "model_identifier": "Mac14,2", "model_name": "MacBook Air", "arch": "arm64",
                "chip_brand": "Apple M2", "cores_total": 8, "cores_perf": 4, "cores_eff": 4,
                "threads": 8, "ram_gb": 16, "ssd_model": "APPLE SSD AP0512Z", "macos_version": "15.7.3",
                "macos_build": "24G419",
                "serial_number": "C02XXXXXXX", "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107"
            },
            "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
            "mac_oui": "3C-22-FB"
        })
    }

    fn first_pc() -> Value {
        serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[0].clone()
    }

    fn first_mac() -> (Value, Value) {
        let mac: Value = serde_json::from_str(MAC_SAMPLE).unwrap();
        (mac["profiles"][0].clone(), mac["macos_versions"][0].clone())
    }

    fn refused(content: Value) -> String {
        let r = sanitize_database(&parse_database_input(&content).unwrap());
        assert!(!r.valid(), "accepted: {content}");
        r.errors[0]["message"].as_str().unwrap_or("").to_string()
    }

    const NOW: &str = "2026-01-01T00:00:00.000Z";

    fn x64_profile() -> Value {
        serde_json::from_str::<Value>(MAC_SAMPLE).unwrap()["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["arch"] == "x64")
            .cloned()
            .unwrap()
    }

    fn import_body(content: &Value, mode: Option<&str>) -> Value {
        let mut b = json!({ "content": content.to_string() });
        if let Some(m) = mode {
            b["mode"] = json!(m);
        }
        b
    }
}
