//! 导入 macOS 特征值 / 导入页选 macOS 的后端契约与实际生效（合成数据）。
//!
//! 输入取自 web 端 `specPayload` / `packageImportBody` 产出的请求体（`mac-spec-import*.test.ts`、
//! `vm-package-card-ui.test.tsx` 断言过的同一份），走后端真实的入库校验、落盘、固定副本、
//! 建计算机流程；`kin-computer` 换成只记录 argv 的替身（不执行真实二进制）。
//!
//! 临时目录：每个用例在系统临时目录下新建一个唯一目录（用例名 + 进程号 + 纳秒），
//! 只往里写，用例结束（含 panic）时由 [`TempRoot`] 的 `Drop` 整个删除；不碰其他夹具或共享目录。不联网。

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

/// 本用例独占的临时目录，`Drop` 时删除。
///
/// 末级目录用 `create_dir`（不是 `create_dir_all`）：同名目录已存在就直接失败，
/// 保证删除的只会是本用例自己刚建的目录。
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

/// web 端「导入 macOS 特征值 → 保存」发出的 POST /api/panel/computer-specs 请求体
/// （与 `mac-spec-import-ui.test.tsx` 断言的完全一致，board_id 为导入后手改的值）。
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

/// `kin-computer` 替身：声明支持自定义规格参数，记录 argv，写出最小可用的计算机目录。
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
fn imported_macos_spec_is_stored_pinned_and_drives_the_computer_build() {
    let tmp = TempRoot::new("spec-effect");
    let root_str = tmp.0.to_string_lossy().to_string();
    let env = SlotEnv::empty();
    let store = ComputerSpecStore::new(computer_specs_root(&root_str, &env));

    // 1) 入库：后端校验通过，白名单内的导入值全部保存，无任何字段被丢弃。
    let (doc, dropped) = store
        .create_spec(Some("u-synthetic"), &web_spec_body(), NOW)
        .expect("后端接受 web 端导入后保存的 macOS 规格");
    assert!(
        dropped.stripped.is_empty() && dropped.ignored.is_empty(),
        "{dropped:?}"
    );
    assert_eq!(doc["os"], "macos");
    let hw = &doc["hardware"];
    for (k, v) in [
        ("model_identifier", json!("Mac15,3")),
        ("chip_brand", json!("Apple M3")),
        ("cores_total", json!(8)),
        ("ram_gb", json!(24)),
        ("macos_version", json!("14.8.4")),
        ("macos_build", json!("23J319")),
        ("min_macos", json!("14.1")),
        ("board_id", json!("J514sAP")),
    ] {
        assert_eq!(hw[k], v, "hardware.{k}");
    }
    let id = doc["id"].as_str().unwrap().to_string();
    let saved = fs::read(store.root().join("specs").join(format!("{id}.json"))).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), doc);

    // 2) 建槽时固定副本（kin-computer --spec-file 文件）带上导入值。
    let snap = store
        .pin_for_slot("vm-a-07", ComputerSource::CustomSpec, &doc, "macos", NOW)
        .unwrap();
    let pinned_path = store.slot_dir("vm-a-07").unwrap().join("spec.json");
    let pinned: Value = serde_json::from_slice(&fs::read(&pinned_path).unwrap()).unwrap();
    assert_eq!(pinned, spec_kin_file(&doc));
    assert_eq!(pinned["model_identifier"], "Mac15,3");
    assert_eq!(pinned["cores"], json!({ "total": 8, "perf": 4, "eff": 4 }));
    assert_eq!(pinned["macos_product_version"], "14.8.4");
    assert_eq!(pinned["macos_build_version"], "23J319");
    assert_eq!(pinned["min_macos"], "14.1");
    assert_eq!(pinned["board_id"], "J514sAP");
    assert_eq!(pinned["mac_oui"], "3c:22:fb");
    assert_eq!(pinned["timezone"], "Asia/Tokyo");

    // 3) 生效：建计算机时以 macOS 构建，并把这份固定副本交给 kin-computer。
    let vm = JsObject::new()
        .with("id", "vm-a-07")
        .with("platform", "anthropic")
        .with("computer_os", "macos")
        .with("target_computer_os", "macos")
        .with("computer_source", "custom_spec")
        .with("computer_spec_id", id.as_str())
        .with("computer_spec_snapshot", from_serde(&snap))
        .with("runtime", JsObject::new().with("type", "docker"));
    let tool = RecordingTool::new();
    let host_env = SlotEnv::empty().with("KIN_KVM_HOST_CPU_VENDOR", "amd");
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
    .expect("按导入的 macOS 规格建计算机");
    assert_eq!(arg(&argv, "--os"), Some("macos"), "{argv:?}");
    assert_eq!(
        arg(&argv, "--spec-file").map(PathBuf::from),
        Some(pinned_path),
        "{argv:?}"
    );
    assert_eq!(tool.runs.lock().unwrap().len(), 1);
}

#[test]
fn backend_rejects_what_the_web_form_rejects_and_more() {
    let body = |patch: Value| {
        let mut b = web_spec_body();
        for (k, v) in patch.as_object().unwrap() {
            b["hardware"][k] = v.clone();
        }
        b
    };
    // 与前端表单同口径的字段错误（路径一致）。
    for (patch, path) in [
        (json!({ "cores_perf": 6 }), "hardware.cores_perf"),
        (json!({ "min_macos": "twelve" }), "hardware.min_macos"),
        (
            json!({ "chip_brand": "Intel Core i7" }),
            "hardware.chip_brand",
        ),
    ] {
        let err = sanitize_spec_input(&body(patch.clone())).unwrap_err();
        assert_eq!(err.path.as_deref(), Some(path), "{patch}");
    }
    // 前端只查格式的：最低版本高于所填版本，由后端拦下（保存返回 400）。
    let err = sanitize_spec_input(&body(json!({ "min_macos": "15.0" }))).unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.path.as_deref(), Some("hardware.macos_version"));
    // 非 macOS 规格不受影响：PC 规格照常通过（非 macOS 回归）。
    let pc = json!({ "name": "合成 PC", "os": "linux", "hardware": {
        "manufacturer": "Synthetic Inc.", "product_name": "Model 1", "cpu_model": "i5-13500",
        "ram_gb": 16 } });
    assert_eq!(sanitize_spec_input(&pc).unwrap().os, "linux");
}

/// 导入页选 macOS 后 web 端发出的包体（`vm-package-card-ui.test.tsx` 断言过的形状）。
fn web_package(vm_extra: Value) -> JsValue {
    let mut vm = json!({ "platform": "anthropic" });
    for (k, v) in vm_extra.as_object().unwrap() {
        vm[k] = v.clone();
    }
    from_serde(&json!({ "type": "vm2api-vm-package", "version": 2, "vm": vm }))
}

#[test]
fn package_import_takes_the_os_the_import_page_writes() {
    let named = |doc: &JsValue| {
        let spec = parse_vm_package(doc, false, true, 0).expect("后端接受导入页发出的包");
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
    // 选 macOS：两个字段都进入解析结果（commit 时 target 优先，按 macOS 建计算机）。
    assert_eq!(
        named(&web_package(
            json!({ "computer_os": "macos", "target_computer_os": "macos" })
        )),
        (Some("macos".into()), Some("macos".into()))
    );
    // 选 Linux / 不选：非 macOS 回归。
    assert_eq!(
        named(&web_package(
            json!({ "computer_os": "linux", "target_computer_os": "linux" })
        )),
        (Some("linux".into()), Some("linux".into()))
    );
    assert_eq!(named(&web_package(json!({}))), (None, None));
    // 选自动：只带 computer_os=auto 被接受；若残留 target=auto 后端拒收（所以前端要删掉 target）。
    assert_eq!(
        named(&web_package(json!({ "computer_os": "auto" }))),
        (Some("auto".into()), None)
    );
    let err = parse_vm_package(
        &web_package(json!({ "computer_os": "auto", "target_computer_os": "auto" })),
        false,
        true,
        0,
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_package");
    // 无效系统名：校验失败。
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
