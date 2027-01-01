use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};
use vm2_slot::env::SlotEnv;
use vm2_slot::identity::computer::{
    ComputerEnv, ComputerTool, SlotComputerOpts, ensure_slot_computer,
};
use vm2_slot::identity::custom_spec::{
    ComputerSource, ComputerSpecStore, computer_specs_root, sanitize_spec_input, spec_kin_file,
};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::machine_spec::SystemRandom;
use vm2_slot::package_import::parse_vm_package;

const NOW: &str = "2026-12-22T00:00:00.000Z";

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vm2-import-macos-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn web_spec_body() -> Value {
    json!({
        "name": "合成 Pro M3",
        "os": "macos",
        "hardware": {
            "model_identifier": "Mac15,3",
            "model_name": "MacBook Pro",
            "arch": "arm64",
            "chip_brand": "Apple M3",
            "cores_total": 8,
            "cores_perf": 4,
            "cores_eff": 4,
            "threads": 8,
            "ram_gb": 24,
            "ssd_model": "APPLE SSD AP1024Z",
            "macos_version": "14.8.4",
            "macos_build": "23J319",
            "min_macos": "14.1",
            "board_id": "J514sAP"
        },
        "preset": { "theme": "light", "locale": "ja_JP.UTF-8", "timezone": "Asia/Tokyo" },
        "mac_oui": "3c:22:fb"
    })
}

struct RecordingTool {
    runs: Mutex<Vec<Vec<String>>>,
}

impl RecordingTool {
    fn new() -> Self {
        Self {
            runs: Mutex::new(Vec::new()),
        }
    }
}

fn arg<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    let i = argv.iter().position(|a| a == flag)?;
    argv.get(i + 1).map(String::as_str)
}

impl ComputerTool for RecordingTool {
    fn bin(&self) -> String {
        "/opt/kin/bin/kin-computer".into()
    }
    fn exists(&self) -> bool {
        true
    }
    fn create_flags(&self) -> Option<BTreeSet<String>> {
        Some(
            [
                "--runtime",
                "--vm-id",
                "--out",
                "--os",
                "--tz",
                "--locale",
                "--theme",
                "--telemetry",
                "--cpu-vendor",
                "--os-family",
                "--username",
                "--exclude-usernames",
                "--spec-file",
                "--macos-corpus",
                "--pc-corpus",
                "--corpus-mode",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        )
    }
    fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
        self.runs.lock().unwrap().push(argv.to_vec());
        let out = PathBuf::from(arg(argv, "--out").unwrap());
        let w = |rel: &str, body: &str| {
            let p = out.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        w("system/etc/hostname", "synthetic-mbp\n");
        w(
            "system/etc/machine-id",
            "0123456789abcdef0123456789abcdef\n",
        );
        w("system/hardware/mac", "3c:22:fb:00:00:01\n");
        fs::create_dir_all(out.join("system/dmi/id")).unwrap();
        if arg(argv, "--os") == Some("macos") {
            w(
                "macos_persona.json",
                r#"{"macos_product_version":"14.8.4","model_identifier":"Mac15,3"}"#,
            );
        }
        Ok(())
    }
}

#[test]
fn macos_and_linux_specs_are_stored_pinned_and_invoked_with_matching_os() {
    let tmp = TempRoot::new("spec-effect");
    let root_str = tmp.0.to_string_lossy().to_string();
    let env = SlotEnv::empty();
    let store = ComputerSpecStore::new(computer_specs_root(&root_str, &env));

    // macOS custom spec stores, pins, and drives kin-computer with --os macos --spec-file.
    let (mac_doc, mac_dropped) = store
        .create_spec(Some("u-synthetic"), &web_spec_body(), NOW)
        .expect("后端接受 macOS 自定义规格");
    assert!(
        mac_dropped.stripped.is_empty() && mac_dropped.ignored.is_empty(),
        "{mac_dropped:?}"
    );
    assert_eq!(mac_doc["os"], "macos");
    let mac_id = mac_doc["id"].as_str().unwrap().to_string();
    let mac_snap = store
        .pin_for_slot(
            "vm-a-06",
            ComputerSource::CustomSpec,
            &mac_doc,
            "macos",
            NOW,
        )
        .unwrap();
    let mac_pinned = store.slot_dir("vm-a-06").unwrap().join("spec.json");
    let mac_vm = JsObject::new()
        .with("id", "vm-a-06")
        .with("platform", "anthropic")
        .with("computer_os", "macos")
        .with("target_computer_os", "macos")
        .with("computer_source", "custom_spec")
        .with("computer_spec_id", mac_id.as_str())
        .with("computer_spec_snapshot", from_serde(&mac_snap))
        .with("runtime", JsObject::new().with("type", "docker"));
    let tool_mac = RecordingTool::new();
    let host_env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
    let ce_mac = ComputerEnv {
        tool: &tool_mac,
        random: &SystemRandom,
        env: &host_env,
        cpuinfo_path: "/nonexistent/cpuinfo",
    };
    let (_, mac_argv) = ensure_slot_computer(
        &root_str,
        &JsValue::Object(mac_vm),
        &SlotComputerOpts::default(),
        &ce_mac,
    )
    .expect("按 macOS 自定义规格建计算机");
    assert_eq!(arg(&mac_argv, "--os"), Some("macos"), "{mac_argv:?}");
    assert_eq!(
        arg(&mac_argv, "--spec-file").map(PathBuf::from),
        Some(mac_pinned),
        "{mac_argv:?}"
    );

    let linux_spec = json!({
        "name": "合成 PC",
        "os": "linux",
        "hardware": {
            "manufacturer": "Synthetic Inc.",
            "product_name": "Model 1",
            "cpu_model": "Intel Core i5-13500",
            "ram_gb": 16
        },
        "preset": { "theme": "light", "locale": "ja_JP.UTF-8", "timezone": "Asia/Tokyo" },
        "mac_oui": "3c:22:fb"
    });
    let (doc, dropped) = store
        .create_spec(Some("u-synthetic"), &linux_spec, NOW)
        .expect("后端接受 Linux 自定义规格");
    assert!(
        dropped.stripped.is_empty() && dropped.ignored.is_empty(),
        "{dropped:?}"
    );
    assert_eq!(doc["os"], "linux");
    let id = doc["id"].as_str().unwrap().to_string();
    let saved = fs::read(store.root().join("specs").join(format!("{id}.json"))).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), doc);

    let snap = store
        .pin_for_slot("vm-a-07", ComputerSource::CustomSpec, &doc, "linux", NOW)
        .unwrap();
    let pinned_path = store.slot_dir("vm-a-07").unwrap().join("spec.json");
    let pinned: Value = serde_json::from_slice(&fs::read(&pinned_path).unwrap()).unwrap();
    assert_eq!(pinned, spec_kin_file(&doc));
    assert_eq!(pinned["system"]["Product Name"], "Model 1");
    assert_eq!(pinned["mac_oui"], "3c:22:fb");
    assert_eq!(pinned["timezone"], "Asia/Tokyo");

    let vm = JsObject::new()
        .with("id", "vm-a-07")
        .with("platform", "anthropic")
        .with("computer_os", "linux")
        .with("target_computer_os", "linux")
        .with("computer_source", "custom_spec")
        .with("computer_spec_id", id.as_str())
        .with("computer_spec_snapshot", from_serde(&snap))
        .with("runtime", JsObject::new().with("type", "docker"));
    let tool = RecordingTool::new();
    let ce = ComputerEnv {
        tool: &tool,
        random: &SystemRandom,
        env: &host_env,
        cpuinfo_path: "/nonexistent/cpuinfo",
    };
    let (_, argv) = ensure_slot_computer(
        &root_str,
        &JsValue::Object(vm),
        &SlotComputerOpts::default(),
        &ce,
    )
    .expect("按 Linux 自定义规格建计算机");
    assert_eq!(arg(&argv, "--os"), None, "{argv:?}");
    assert_eq!(
        arg(&argv, "--spec-file").map(PathBuf::from),
        Some(pinned_path),
        "{argv:?}"
    );
    assert_eq!(tool.runs.lock().unwrap().len(), 1);
}

#[test]
fn backend_accepts_3os_specs_and_rejects_unknown_os() {
    assert_eq!(sanitize_spec_input(&web_spec_body()).unwrap().os, "macos");
    for os in ["linux", "windows"] {
        let pc = json!({ "name": "合成 PC", "os": os, "hardware": {
            "manufacturer": "Synthetic Inc.", "product_name": "Model 1", "cpu_model": "i5-13500",
            "ram_gb": 16 } });
        assert_eq!(sanitize_spec_input(&pc).unwrap().os, os);
    }
    let mut bad = web_spec_body();
    bad["os"] = json!("solaris");
    let err = sanitize_spec_input(&bad).unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.path.as_deref(), Some("os"));
}

fn web_package(vm_extra: Value) -> JsValue {
    let mut vm = json!({ "platform": "anthropic" });
    for (k, v) in vm_extra.as_object().unwrap() {
        vm[k] = v.clone();
    }
    from_serde(&json!({ "type": "vm2api-vm-package", "version": 2, "vm": vm }))
}

#[test]
fn package_import_preserves_3os_and_rejects_unknown_os() {
    let named = |doc: &JsValue| {
        let spec = parse_vm_package(doc, false, true, 0).expect("后端接受导入包");
        (
            spec.vm
                .get("computer_os")
                .and_then(JsValue::as_str)
                .map(str::to_string),
            spec.vm
                .get("target_computer_os")
                .and_then(JsValue::as_str)
                .map(str::to_string),
        )
    };
    assert_eq!(
        named(&web_package(
            json!({ "computer_os": "macos", "target_computer_os": "macos" })
        )),
        (Some("macos".into()), Some("macos".into()))
    );
    assert_eq!(
        named(&web_package(
            json!({ "computer_os": "windows", "target_computer_os": "windows" })
        )),
        (Some("windows".into()), Some("windows".into()))
    );
    assert_eq!(
        named(&web_package(
            json!({ "computer_os": "linux", "target_computer_os": "linux" })
        )),
        (Some("linux".into()), Some("linux".into()))
    );
    assert_eq!(named(&web_package(json!({}))), (None, None));
    assert_eq!(
        named(&web_package(json!({ "computer_os": "auto" }))),
        (Some("linux".into()), None)
    );
    assert!(
        parse_vm_package(
            &web_package(json!({ "computer_os": "solaris" })),
            false,
            true,
            0
        )
        .is_err()
    );
}
