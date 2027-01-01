use std::os::unix::fs::PermissionsExt as _;

use super::*;

#[test]
fn orphan_pin_sweep_keeps_live_and_trashed_slots() {
    let root = scratch("sweep");
    let store = ComputerSpecStore::new(&root);
    for id in ["vm-live", "vm-trashed", "vm-gone", "vm-gone-2"] {
        let dir = store.slot_dir(id).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("spec.json"), "{}").unwrap();
    }
    fs::create_dir_all(root.join("slots").join("not.an.id")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let keep = |id: &str| matches!(id, "vm-live" | "vm-trashed");
    assert!(store.sweep_orphan_pins(&keep, now, 60_000).is_empty());
    let removed = store.sweep_orphan_pins(&keep, now + 120_000, 60_000);
    assert_eq!(removed, ["vm-gone", "vm-gone-2"]);
    assert!(store.slot_dir("vm-live").unwrap().exists());
    assert!(store.slot_dir("vm-trashed").unwrap().exists());
    assert!(!store.slot_dir("vm-gone").unwrap().exists());
    assert!(root.join("slots").join("not.an.id").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn one_shared_store_every_member_reads_and_changes_and_files_are_0600() {
    let root = scratch("shared");
    let store = ComputerSpecStore::new(&root);
    let now = "2026-01-01T00:00:00.000Z";
    let (a_spec, _) = store.create_spec(Some("u-a"), &pc_spec("A"), now).unwrap();
    let a_id = a_spec["id"].as_str().unwrap().to_string();
    assert_eq!(a_spec["created_by"], "u-a");
    assert!(a_spec.get("owner_user_id").is_none() && a_spec.get("shared").is_none());
    let out = store
        .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    assert_eq!((out.added, out.duplicates), (3, 0));
    let out_mac = store
        .import_database(Some("u-b"), &json!({ "content": MAC_SAMPLE }), now)
        .unwrap();
    assert_eq!((out_mac.added, out_mac.duplicates), (2, 0));

    assert_eq!(store.list_specs().unwrap().len(), 1);
    let sum = store.database_summary().unwrap();
    assert_eq!(sum["id"], "shared");
    assert_eq!(
        sum["distribution"],
        json!({ "linux": 3, "windows": 0, "macos": 2, "pc": 3 })
    );
    assert_eq!(sum["kinds"], json!(["linux", "macos"]));
    assert_eq!(sum["updated_by"], "u-b");
    assert_eq!(sum["items"].as_array().unwrap().len(), 5);
    assert!(
        !sum.to_string().contains("\"profile\""),
        "the summary carries no profile content"
    );
    let (upd, _) = store
        .update_spec(Some("u-b"), &a_id, &pc_spec("A by B"), now)
        .unwrap();
    assert_eq!(
        (
            upd["name"].as_str(),
            upd["created_by"].as_str(),
            upd["updated_by"].as_str()
        ),
        (Some("A by B"), Some("u-a"), Some("u-b"))
    );
    let req = SourceRequest {
        source: ComputerSource::CustomSpec,
        db_id: None,
        spec_id: Some(a_id.clone()),
    };
    assert_eq!(store.resolve(&req).unwrap()["name"], "A by B");
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: None,
        spec_id: None,
    };
    let db_doc = store.resolve(&req).unwrap();
    assert!(database_supports(&db_doc, "linux"));
    assert!(database_supports(&db_doc, "macos"));
    assert!(!database_supports(&db_doc, "windows"));
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: Some("shared".into()),
        spec_id: None,
    };
    assert!(store.resolve(&req).is_ok());
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: Some("cdb_0123456789abcdef".into()),
        spec_id: None,
    };
    assert_eq!(store.resolve(&req).unwrap_err().status, 404);

    let out = store
        .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    assert_eq!((out.added, out.duplicates), (0, 3));
    let one_pc: Vec<Value> = serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[..1].to_vec();
    let out = store
        .import_database(
            Some("u-a"),
            &json!({ "mode": "replace", "content": Value::Array(one_pc) }),
            now,
        )
        .unwrap();
    assert_eq!((out.added, out.replaced), (1, 3));
    assert_eq!(
        store.database_summary().unwrap()["distribution"],
        json!({ "linux": 1, "windows": 0, "macos": 2, "pc": 1 })
    );
    assert_eq!(
        store
            .import_database(None, &json!({ "mode": "wipe", "content": PC_SAMPLE }), now)
            .unwrap_err()
            .path
            .as_deref(),
        Some("mode")
    );

    let first_id = store.database_summary().unwrap()["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    store
        .delete_database_entry(Some("u-b"), &first_id, now)
        .unwrap();
    assert_eq!(
        store
            .delete_database_entry(None, &first_id, now)
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(store.database_summary().unwrap()["entries"], 2);
    store
        .import_database(Some("u-a"), &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    assert_eq!(store.clear_database(None, "pc", now).unwrap(), 3);
    assert_eq!(
        store.clear_database(None, "bogus", now).unwrap_err().code,
        "invalid_kind"
    );
    assert_eq!(store.clear_database(None, "all", now).unwrap(), 2);
    store.delete_spec(&a_id).unwrap();
    assert_eq!(store.delete_spec(&a_id).unwrap_err().status, 404);

    let f = root.join("database.json");
    assert_eq!(
        fs::metadata(&f).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(root.join("specs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(!root.join("users").exists() && !root.join("global").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn traversal_ids_never_reach_the_filesystem() {
    let root = scratch("trav");
    let store = ComputerSpecStore::new(root.join("computer-specs"));
    fs::write(root.join("secret.json"), "{\"id\":\"x\"}").unwrap();
    let now = "2026-01-01T00:00:00.000Z";
    for id in [
        "../../secret",
        "..%2F..%2Fsecret",
        "cs_../../x",
        "cs_0123456789abcdeg",
        "/etc/passwd",
        "ce_../x",
    ] {
        assert!(store.get_spec(id).unwrap().is_none(), "{id}");
        assert_eq!(store.delete_spec(id).unwrap_err().status, 404);
        assert_eq!(
            store
                .update_spec(None, id, &pc_spec("x"), now)
                .unwrap_err()
                .status,
            404
        );
        assert_eq!(
            store
                .delete_database_entry(None, id, now)
                .unwrap_err()
                .status,
            404
        );
    }
    assert!(store.slot_dir("../vm").is_none());
    assert!(root.join("secret.json").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn shared_capacity_limits() {
    let store = ComputerSpecStore::new(scratch("limits"));
    let now = "2026-01-01T00:00:00.000Z";
    let pcs = |tag: &str| -> Value {
        let base: Value = serde_json::from_str::<Vec<Value>>(PC_SAMPLE).unwrap()[0].clone();
        Value::Array(
            (0..MAX_PROFILES_PER_DB)
                .map(|i| {
                    let mut p = base.clone();
                    p["system"]["Version"] = json!(format!("{tag}-{i}"));
                    p
                })
                .collect(),
        )
    };
    store
        .import_database(None, &json!({ "content": pcs("a") }), now)
        .unwrap();
    let e = store
        .import_database(None, &json!({ "content": pcs("b") }), now)
        .unwrap_err();
    assert_eq!((e.status, e.code), (409, "limit_reached"));
    assert_eq!(
        store.database_summary().unwrap()["entries"],
        MAX_PROFILES_PER_DB,
        "a refused import writes nothing"
    );
    store
        .import_database(
            None,
            &json!({ "mode": "replace", "content": pcs("b") }),
            now,
        )
        .unwrap();
    for i in 0..MAX_SHARED_SPECS {
        store
            .create_spec(Some("u-a"), &pc_spec(&format!("s{i}")), now)
            .unwrap();
    }
    let e = store
        .create_spec(Some("u-b"), &pc_spec("x"), now)
        .unwrap_err();
    assert_eq!((e.status, e.code), (409, "limit_reached"));
}

#[test]
fn import_refuses_secrets_and_bad_entries_without_writing() {
    let root = scratch("refuse");
    let store = ComputerSpecStore::new(&root);
    let now = "2026-01-01T00:00:00.000Z";
    let e = store
        .import_database(
            Some("u-a"),
            &json!({ "content": "[{\"model_identifier\":\"Mac14,2\",\"token\":\"abc\"}]" }),
            now,
        )
        .unwrap_err();
    assert_eq!((e.status, e.code), (400, "secret_detected"));
    let e = store
        .import_database(
            Some("u-a"),
            &json!({ "token": "t", "content": PC_SAMPLE }),
            now,
        )
        .unwrap_err();
    assert_eq!(e.code, "secret_detected");
    let e = store
        .import_database(Some("u-a"), &json!({ "content": "[{\"system\":{}}]" }), now)
        .unwrap_err();
    assert_eq!(e.code, "invalid_database");
    assert!(
        !root.join("database.json").exists(),
        "nothing may be written on refusal"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn pinned_copy_survives_template_deletion_and_detects_tampering() {
    let project = scratch("pin");
    let root = computer_specs_root(&project.to_string_lossy(), &SlotEnv::empty());
    let store = ComputerSpecStore::new(&root);
    let now = "2026-01-01T00:00:00.000Z";
    store
        .import_database(Some("u-b"), &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    let doc = store.database().unwrap();
    assert!(database_supports(&doc, "linux") && !database_supports(&doc, "macos"));
    let snap = store
        .pin_for_slot(
            "vm-07",
            ComputerSource::MergedPreferUser,
            &doc,
            "linux",
            now,
        )
        .unwrap();
    assert_eq!(snap["file"], "linux-corpus.json");
    assert_eq!(snap["entries"], 3);
    assert_eq!(snap["corpus_mode"], "merge_prefer_custom");
    assert!(!snap.to_string().contains(&*root.to_string_lossy()));
    store.clear_database(Some("u-a"), "all", now).unwrap();

    let vm = |id: &str, source: &str, snap: &Value| {
        JsValue::Object(
            crate::jscompat_local::json::JsObject::new()
                .with("id", id)
                .with("computer_source", source)
                .with(
                    "computer_spec_snapshot",
                    crate::json_bridge::from_serde(snap),
                ),
        )
    };
    let v7 = vm("vm-07", "merged_prefer_user", &snap);
    let ci = slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v7)
        .unwrap()
        .unwrap();
    assert_eq!(ci.flag, "--linux-corpus");
    assert_eq!(ci.corpus_mode, Some("merge_prefer_custom"));
    assert_eq!(ci.required_flags(), vec!["--linux-corpus", "--corpus-mode"]);
    let pinned = PathBuf::from(&ci.path);
    assert_eq!(
        fs::metadata(&pinned).unwrap().permissions().mode() & 0o777,
        0o600
    );

    fs::write(&pinned, "[]").unwrap();
    let e = slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v7).unwrap_err();
    assert_eq!(e.code, "computer_spec_snapshot_missing");
    let builtin = JsValue::Object(crate::jscompat_local::json::JsObject::new().with("id", "vm-08"));
    assert_eq!(
        slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &builtin),
        Ok(None)
    );

    let empty = store.database().unwrap();
    assert_eq!(
        store
            .pin_for_slot("vm-09", ComputerSource::UserDb, &empty, "linux", now)
            .unwrap_err()
            .code,
        "computer_db_empty"
    );
    let snap = store
        .pin_for_slot(
            "vm-09",
            ComputerSource::MergedPreferUser,
            &empty,
            "linux",
            now,
        )
        .unwrap();
    assert_eq!(
        (snap["file"].clone(), snap["entries"].clone()),
        (Value::Null, json!(0))
    );
    assert!(!root.join("slots/vm-09/pc-corpus.json").exists());
    let v9 = vm("vm-09", "merged_prefer_user", &snap);
    assert_eq!(
        slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v9),
        Ok(None)
    );
    let v9u = vm("vm-09", "user_db", &snap);
    assert_eq!(
        slot_computer_input(&project.to_string_lossy(), &SlotEnv::empty(), &v9u)
            .unwrap_err()
            .code,
        "computer_spec_snapshot_missing"
    );
    let _ = fs::remove_dir_all(project);
}

#[test]
fn downloaded_templates_import_and_pin_cleanly() {
    assert!(database_template("solaris").is_none());
    let project = scratch("tmpl");
    let p = project.to_string_lossy().to_string();
    let store = ComputerSpecStore::new(computer_specs_root(&p, &SlotEnv::empty()));
    let now = "2026-01-01T00:00:00.000Z";
    for (kind, os, want_file) in [
        ("linux", "linux", "linux-corpus.json"),
        ("macos", "macos", "macos-corpus.json"),
        ("windows", "windows", "windows-corpus.json"),
    ] {
        let t = database_template(kind).unwrap();
        let out = store
            .import_database(None, &json!({ "content": t.to_string() }), now)
            .unwrap_or_else(|e| panic!("{kind}: {e:?}"));
        assert!(out.added >= 1 && out.report.errors.is_empty(), "{kind}");
        let req = SourceRequest {
            source: ComputerSource::UserDb,
            db_id: None,
            spec_id: None,
        };
        let doc = store.resolve(&req).unwrap();
        let snap = store
            .pin_for_slot(&format!("vm-{os}"), ComputerSource::UserDb, &doc, os, now)
            .unwrap();
        assert_eq!(snap["file"], want_file);
        let vm = JsValue::Object(
            crate::jscompat_local::json::JsObject::new()
                .with("id", format!("vm-{os}"))
                .with("computer_os", os)
                .with("computer_source", "user_db")
                .with(
                    "computer_spec_snapshot",
                    crate::json_bridge::from_serde(&snap),
                ),
        );
        assert!(
            slot_computer_input(&p, &SlotEnv::empty(), &vm)
                .unwrap()
                .is_some()
        );
    }
    let _ = fs::remove_dir_all(project);
}

#[test]
fn corpus_files_are_compact_and_capped_at_two_mib() {
    let project = scratch("compact");
    let p = project.to_string_lossy().to_string();
    let root = computer_specs_root(&p, &SlotEnv::empty());
    let store = ComputerSpecStore::new(&root);
    let now = "2026-01-01T00:00:00.000Z";
    store
        .import_database(None, &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: None,
        spec_id: None,
    };
    let doc = store.resolve(&req).unwrap();
    store
        .pin_for_slot("vm-01", ComputerSource::UserDb, &doc, "linux", now)
        .unwrap();
    let bytes = fs::read(root.join("slots/vm-01/linux-corpus.json")).unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        bytes,
        serde_json::to_vec(&v).unwrap(),
        "pinned corpus is compact"
    );

    let wide = |s: usize| "中".repeat(s);
    let big: Vec<Value> = (0..MAX_PROFILES_PER_DB)
        .map(|i| {
            let mut p = first_pc();
            p["system"]["Version"] = json!(format!("v{i}"));
            let d = json!({ "Size": "2 GB", "Locator": wide(32), "Bank Locator": wide(32),
                "Type": wide(16), "Speed": wide(32), "Manufacturer": wide(64),
                "Part Number": wide(64) });
            p["mem_devices"] = Value::Array(vec![d; 16]);
            p
        })
        .collect();
    let before = fs::read(root.join("database.json")).unwrap();
    let e = store
        .import_database(None, &json!({ "content": Value::Array(big) }), now)
        .unwrap_err();
    assert_eq!((e.status, e.code), (400, "corpus_too_large"));
    assert_eq!(fs::read(root.join("database.json")).unwrap(), before);
    let _ = fs::remove_dir_all(project);
}

#[test]
fn corrupt_database_and_symlinks_are_refused() {
    let project = scratch("io");
    let p = project.to_string_lossy().to_string();
    let root = computer_specs_root(&p, &SlotEnv::empty());
    let store = ComputerSpecStore::new(&root);
    let now = "2026-01-01T00:00:00.000Z";
    let req = SourceRequest {
        source: ComputerSource::MergedPreferUser,
        db_id: None,
        spec_id: None,
    };
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("database.json"), "{broken").unwrap();
    let e = store
        .import_database(None, &json!({ "content": PC_SAMPLE }), now)
        .unwrap_err();
    assert_eq!(e.status, 500, "{e:?}");
    assert_eq!(
        fs::read_to_string(root.join("database.json")).unwrap(),
        "{broken"
    );
    assert_eq!(store.resolve(&req).unwrap_err().status, 500);
    assert!(store.clear_database(None, "all", now).is_err());
    assert_eq!(
        fs::read_to_string(root.join("database.json")).unwrap(),
        "{broken"
    );

    let outside = project.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let other = ComputerSpecStore::new(&outside);
    other
        .import_database(None, &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    fs::remove_file(root.join("database.json")).unwrap();
    std::os::unix::fs::symlink(outside.join("database.json"), root.join("database.json")).unwrap();
    assert!(
        store.resolve(&req).is_err(),
        "a symlinked database is never read"
    );

    fs::remove_file(root.join("database.json")).unwrap();
    store
        .import_database(None, &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    let doc = store.resolve(&req).unwrap();
    let elsewhere = project.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(root.join("slots")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, root.join("slots/vm-02")).unwrap();
    assert!(
        store
            .pin_for_slot("vm-02", ComputerSource::UserDb, &doc, "linux", now)
            .is_err()
    );
    assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());

    let snap = store
        .pin_for_slot("vm-03", ComputerSource::UserDb, &doc, "linux", now)
        .unwrap();
    let pinned = root.join("slots/vm-03/linux-corpus.json");
    let copy = project.join("copy.json");
    fs::copy(&pinned, &copy).unwrap();
    fs::remove_file(&pinned).unwrap();
    std::os::unix::fs::symlink(&copy, &pinned).unwrap();
    let vm = JsValue::Object(
        crate::jscompat_local::json::JsObject::new()
            .with("id", "vm-03")
            .with("computer_source", "user_db")
            .with(
                "computer_spec_snapshot",
                crate::json_bridge::from_serde(&snap),
            ),
    );
    assert_eq!(
        slot_computer_input(&p, &SlotEnv::empty(), &vm)
            .unwrap_err()
            .code,
        "computer_spec_snapshot_missing"
    );
    let _ = fs::remove_dir_all(project);
}

#[test]
fn symlinked_store_directories_are_never_followed() {
    let base = scratch("chain");
    let now = "2026-01-01T00:00:00.000Z";
    let outside = base.join("outside");
    fs::create_dir_all(outside.join("slots/vm-gone")).unwrap();
    fs::write(outside.join("slots/vm-gone/spec.json"), "{}").unwrap();
    fs::write(outside.join("database.json"), "{}").unwrap();
    let spec_body = pc_spec("OptiPlex");

    let root = base.join("root");
    std::os::unix::fs::symlink(&outside, &root).unwrap();
    let store = ComputerSpecStore::new(&root);
    assert!(store.database().is_err(), "read through a symlinked root");
    assert!(store.create_spec(None, &spec_body, now).is_err());
    assert!(
        store
            .import_database(None, &json!({ "content": PC_SAMPLE }), now)
            .is_err()
    );
    assert!(
        store
            .sweep_orphan_pins(&|_| false, i64::MAX / 2, 0)
            .is_empty()
    );
    assert!(outside.join("slots/vm-gone/spec.json").exists());
    assert_eq!(
        fs::read_to_string(outside.join("database.json")).unwrap(),
        "{}"
    );

    let root2 = base.join("root2");
    fs::create_dir_all(&root2).unwrap();
    std::os::unix::fs::symlink(outside.join("slots"), root2.join("slots")).unwrap();
    let store2 = ComputerSpecStore::new(&root2);
    store2.forget_slot_pin("vm-gone");
    store2.unpin_slot("vm-gone");
    assert!(
        store2
            .sweep_orphan_pins(&|_| false, i64::MAX / 2, 0)
            .is_empty()
    );
    assert!(outside.join("slots/vm-gone/spec.json").exists());
    let (spec, _) = ComputerSpecStore::new(base.join("real"))
        .create_spec(None, &spec_body, now)
        .unwrap();
    assert!(
        store2
            .pin_for_slot("vm-new", ComputerSource::CustomSpec, &spec, "linux", now)
            .is_err()
    );
    assert!(!outside.join("slots/vm-new").exists());

    let root3 = base.join("root3");
    fs::create_dir_all(&root3).unwrap();
    std::os::unix::fs::symlink(&outside, root3.join("specs")).unwrap();
    let store3 = ComputerSpecStore::new(&root3);
    assert!(store3.create_spec(None, &spec_body, now).is_err());
    assert!(store3.list_specs().is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 2);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn structurally_broken_documents_are_never_treated_as_empty() {
    let now = "2026-01-01T00:00:00.000Z";
    for broken in [
        json!({ "pc": { "entries": "corrupt" } }),
        json!({ "macos": { "entries": 123 } }),
        json!({ "macos": "x", "pc": { "entries": [] } }),
        json!({ "pc": { "entries": [ "not an entry" ] } }),
        json!({ "unexpected": true }),
    ] {
        let root = scratch("broken");
        let text = broken.to_string();
        fs::write(root.join("database.json"), &text).unwrap();
        let store = ComputerSpecStore::new(&root);
        assert!(store.database().is_err(), "{text}");
        assert!(store.database_summary().is_err(), "{text}");
        assert!(
            store
                .import_database(None, &json!({ "content": PC_SAMPLE }), now)
                .is_err(),
            "{text}"
        );
        assert_eq!(
            fs::read_to_string(root.join("database.json")).unwrap(),
            text
        );
        let _ = fs::remove_dir_all(root);
    }
    let root = scratch("broken-spec");
    fs::create_dir_all(root.join("specs")).unwrap();
    let path = root.join("specs/cs_0123456789abcdef.json");
    fs::write(&path, r#"{"id":"cs_0123456789abcdef","hardware":"x"}"#).unwrap();
    let store = ComputerSpecStore::new(&root);
    assert!(store.get_spec("cs_0123456789abcdef").is_err());
    assert!(store.list_specs().is_err());
    assert!(store.create_spec(None, &pc_spec("OptiPlex"), now).is_err());
    assert_eq!(fs::read_dir(root.join("specs")).unwrap().count(), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn valid_specs_and_sample_corpora_pass_the_pinned_structure_check() {
    let project = scratch("pin-roundtrip");
    let env = SlotEnv::empty();
    let store = ComputerSpecStore::new(computer_specs_root(project.to_str().unwrap(), &env));
    let now = "2026-01-01T00:00:00.000Z";
    let pc = json!({ "name": "Dell", "os": "linux", "hardware": { "manufacturer": "Dell Inc.",
        "product_name": "OptiPlex 7010", "cpu_model": "i5-13500", "ram_gb": 16 } });
    let input = |vm: &str, source: ComputerSource, snap: &Value| {
        let rec = crate::jscompat_local::json::JsObject::new()
            .with("id", vm)
            .with("computer_source", source.as_str())
            .with(
                "computer_spec_snapshot",
                crate::json_bridge::from_serde(snap),
            );
        slot_computer_input(project.to_str().unwrap(), &env, &JsValue::Object(rec))
    };
    let (doc, _) = store.create_spec(None, &pc, now).unwrap();
    let snap = store
        .pin_for_slot("vm-s0", ComputerSource::CustomSpec, &doc, "linux", now)
        .unwrap();
    assert!(
        input("vm-s0", ComputerSource::CustomSpec, &snap)
            .unwrap()
            .is_some()
    );
    store
        .import_database(None, &json!({ "content": PC_SAMPLE }), now)
        .unwrap();
    let db = store.database().unwrap();
    for source in [ComputerSource::UserDb, ComputerSource::MergedPreferUser] {
        let vm = format!("vm-d0{}", source.as_str().len());
        let snap = store.pin_for_slot(&vm, source, &db, "linux", now).unwrap();
        assert!(input(&vm, source, &snap).unwrap().is_some());
    }
    // Synthetic slots carry no pinned spec/corpus snapshot: export must omit computer_spec
    // (matching builtin) and packaged synthetic specs must be rejected rather than corrupting import.
    let synth_vm = crate::jscompat_local::json::JsObject::new()
        .with("id", "vm-synth-exp")
        .with("computer_source", "synthetic");
    assert_eq!(
        export_slot_source(project.to_str().unwrap(), &env, &JsValue::Object(synth_vm)).unwrap(),
        None
    );
    let err = parse_packaged_source(&json!({
        "source": "synthetic",
        "os": "linux",
        "content": null
    }))
    .unwrap_err();
    assert_eq!(err.code, "invalid_package");
    let _ = fs::remove_dir_all(project);
}

#[test]
fn r3_damaged_stripped_fields_and_mac_extras_are_storage_errors() {
    let base = || json!({ "macos": { "entries": [] }, "pc": { "entries": [] } });
    let mut docs = Vec::new();
    for bad in [
        json!("corrupt"),
        json!([1]),
        json!({ "serial": -1 }),
        json!({ "serial": "x" }),
        json!(null),
    ] {
        let mut d = base();
        d["stripped_fields"] = bad;
        docs.push(d);
    }
    for (k, bad) in [
        ("macos_versions", json!("x")),
        ("macos_versions", json!([1])),
        ("macos_versions", json!([{ "build_version": "24G419" }])),
        ("macos_versions", json!([{ "product_version": 15 }])),
        ("apple_ouis", json!("a4:83:e7")),
        ("apple_ouis", json!([1])),
        ("arch_weights", json!([100])),
        ("arch_weights", json!({ "arm64": "x" })),
    ] {
        let mut d = base();
        d["macos"][k] = bad;
        docs.push(d);
    }
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: None,
        spec_id: None,
    };
    for doc in docs {
        let root = scratch("r3-damaged");
        let text = doc.to_string();
        fs::write(root.join("database.json"), &text).unwrap();
        let store = ComputerSpecStore::new(&root);
        assert!(store.database().is_err(), "{text}");
        assert!(store.database_summary().is_err(), "{text}");
        assert!(store.resolve(&req).is_err(), "{text}");
        let e = store
            .import_database(None, &json!({ "content": PC_SAMPLE }), NOW)
            .unwrap_err();
        assert_eq!(e.status, 500, "{text}: {e:?}");
        assert_eq!(
            fs::read_to_string(root.join("database.json")).unwrap(),
            text
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn r4_invalid_mac_extras_are_storage_corrupt() {
    let (mac, ver) = first_mac();
    let mut bad_build = ver.clone();
    bad_build["build_version"] = json!(3);
    let mut bad_weight = ver.clone();
    bad_weight["weight"] = json!(0);
    let mut bad_ibridge = ver.clone();
    bad_ibridge["ibridge"] = json!(7);
    let mut bad_date = ver.clone();
    bad_date["kernel_date"] = json!("yesterday");
    let cases = [
        ("apple_ouis", json!(["bad"])),
        ("apple_ouis", json!([])),
        ("apple_ouis", json!(["01:00:5e"])),
        ("arch_weights", json!({ "arm64": 1, "x64": -1 })),
        ("arch_weights", json!({ "arm64": 0, "x64": 0 })),
        ("arch_weights", json!({ "arm64": 1001 })),
        ("arch_weights", json!({ "arm64": 1, "ppc": 1 })),
        ("arch_weights", json!({ "arm64": 1.5 })),
        (
            "macos_versions",
            json!([{ "product_version": "15.8.2", "build_version": 3 }]),
        ),
        ("macos_versions", json!([])),
        ("macos_versions", json!([bad_build])),
        ("macos_versions", json!([bad_weight])),
        ("macos_versions", json!([bad_ibridge])),
        ("macos_versions", json!([bad_date])),
    ];
    let req = SourceRequest {
        source: ComputerSource::UserDb,
        db_id: None,
        spec_id: None,
    };
    for (k, bad) in cases {
        let mut doc = json!({ "macos": { "entries": [] }, "pc": { "entries": [] } });
        doc["macos"][k] = bad;
        let root = scratch("r4-extras");
        let text = doc.to_string();
        fs::write(root.join("database.json"), &text).unwrap();
        let store = ComputerSpecStore::new(&root);
        let corrupt = |r: Result<(), SpecError>| {
            let e = r.unwrap_err();
            assert_eq!((e.status, e.code), (500, "storage_corrupt"), "{text}");
        };
        corrupt(store.database().map(drop));
        corrupt(store.database_summary().map(drop));
        corrupt(store.resolve(&req).map(drop));
        for mode in [None, Some("append"), Some("replace")] {
            let mut body = json!({ "content": PC_SAMPLE });
            if let Some(m) = mode {
                body["mode"] = json!(m);
            }
            corrupt(store.preview_database(&body).map(drop));
            corrupt(store.import_database(None, &body, NOW).map(drop));
        }
        assert_eq!(
            fs::read_to_string(root.join("database.json")).unwrap(),
            text
        );
        let _ = fs::remove_dir_all(root);
    }
    let root = scratch("r4-extras-ok");
    let legacy_doc = json!({
        "id": "shared",
        "name": "共享真机数据库",
        "macos": {
            "entries": [{ "id": "ce_0123456789abcdef", "profile": mac }],
            "macos_versions": [ver],
            "apple_ouis": ["a4:83:e7"],
            "arch_weights": { "arm64": 70, "x64": 30 }
        },
        "pc": { "entries": [] }
    });
    fs::write(root.join("database.json"), legacy_doc.to_string()).unwrap();
    let store = ComputerSpecStore::new(&root);
    let db = store.database().unwrap();
    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
        assert!(db["macos"].get(k).is_some(), "{k}");
    }
    assert_eq!(store.clear_database(None, "macos", NOW).unwrap(), 1);
    let _ = fs::remove_dir_all(root);
}
