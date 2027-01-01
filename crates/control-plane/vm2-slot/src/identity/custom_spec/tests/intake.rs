use super::*;

#[test]
fn normalize_key_splits_camel_case() {
    for (k, want) in [
        ("apiKey", "api_key"),
        ("APIKey", "api_key"),
        ("accessToken", "access_token"),
        ("SerialNumber", "serial_number"),
        ("HardwareUUID", "hardware_uuid"),
        ("Serial Number", "serial_number"),
        ("serial-number", "serial_number"),
        ("MLB", "mlb"),
        ("en0_mac", "en0_mac"),
    ] {
        assert_eq!(normalize_key(k), want, "{k}");
    }
}

#[test]
fn camel_case_credential_keys_are_refused() {
    for key in [
        "apiKey",
        "accessToken",
        "refreshToken",
        "clientSecret",
        "APIKey",
    ] {
        let spec = json!({
            "name": "x", "os": "macos",
            "hardware": { "model_identifier": "Mac14,2", "dimm_parts": { key: "abcdef0123456789" } }
        });
        let e = sanitize_spec_input(&spec).unwrap_err();
        assert_eq!(e.code, "secret_detected", "{key}");
    }
}

#[test]
fn secret_shaped_key_is_not_echoed_in_path() {
    let key = "sk-ant-abcdef0123456789";
    let e = inspect(&json!({ "profiles": [{ key: 1 }] }), "").unwrap_err();
    assert_eq!(e.code, "secret_detected");
    let path = e.path.unwrap();
    assert_eq!(path, "profiles[0].<redacted>");
    assert!(!path.contains("sk-"));
    let e = inspect(&json!({ key: 1 }), "").unwrap_err();
    assert_eq!(e.path.as_deref(), Some("<redacted>"));
    let e = inspect(&json!({ "profiles": [{ "password": "x" }] }), "").unwrap_err();
    assert_eq!(e.path.as_deref(), Some("profiles[0].<redacted>"));
}

#[test]
fn computer_source_parses_the_four_choices_only() {
    for s in ["builtin", "user_db", "merged_prefer_user", "custom_spec"] {
        assert_eq!(ComputerSource::parse(s).unwrap().as_str(), s);
    }
    assert_eq!(
        ComputerSource::parse("shared_db"),
        Some(ComputerSource::UserDb)
    );
    assert_eq!(ComputerSource::parse("db"), None);
    assert_eq!(ComputerSource::UserDb.corpus_mode(), Some("replace"));
    assert_eq!(
        ComputerSource::MergedPreferUser.corpus_mode(),
        Some("merge_prefer_custom")
    );
    assert_eq!(ComputerSource::CustomSpec.corpus_mode(), None);
}

#[test]
fn secrets_in_keys_or_values_refuse_the_whole_batch() {
    let cases = [
        json!([{ "model_identifier": "Mac14,2", "api_key": "x" }]),
        json!([{ "model_identifier": "Mac14,2", "nested": { "Refresh-Token": "" } }]),
        json!([{ "model_identifier": "Mac14,2", "note": "sk-ant-api03-abcdefghijk" }]),
        json!([{ "model_identifier": "Mac14,2", "note": "use sk-proj-abcdefgh123" }]),
        json!([{ "model_identifier": "Mac14,2", "note": "ghp_abcdefghijklmnop" }]),
        json!([{ "model_identifier": "Mac14,2", "note": "Bearer eyJhbGciOiJIUzI1NiJ9" }]),
        json!([{ "model_identifier": "Mac14,2", "proxy": "socks5://u:p@1.2.3.4:1080" }]),
        json!([{ "model_identifier": "Mac14,2", "url": "https://user:pw@example.com/x" }]),
        json!([{ "model_identifier": "Mac14,2", "k": "-----BEGIN RSA PRIVATE KEY-----\nMII" }]),
        json!({ "profiles": [{ "model_identifier": "Mac14,2" }], "client_secret": "abc" }),
    ];
    for c in cases {
        let e = parse_database_input(&c).unwrap_err();
        assert_eq!(e.status, 400, "{c}");
        assert_eq!(e.code, "secret_detected", "{c}");
        assert!(!e.message.contains("sk-") && !e.message.contains("eyJ"));
    }
    let text = "{\"model_identifier\":\"Mac14,2\"}\n{\"system\":{\"Manufacturer\":\"x\"},\"password\":\"hunter2\"}\n";
    let e = parse_database_input(&Value::String(text.into())).unwrap_err();
    assert_eq!(e.code, "secret_detected");
    assert_eq!(e.path.as_deref(), Some("line 2.<redacted>"));
}

#[test]
fn ordinary_hardware_strings_are_not_mistaken_for_secrets() {
    let v = json!([{ "model_identifier": "Mac14,2", "note": "Desk-Mini Disk-1 https://www.ubuntu.com/" }]);
    assert!(parse_database_input(&v).is_ok());
    assert!(parse_database_input(&Value::String(MAC_SAMPLE.into())).is_ok());
    assert!(parse_database_input(&Value::String(PC_SAMPLE.into())).is_ok());
}

#[test]
fn forbidden_preset_env_keys_are_refused() {
    let spec = json!({ "name": "x", "os": "linux", "preset": { "env": { "ANTHROPIC_BASE_URL": "http://x" } } });
    let e = sanitize_spec_input(&spec).unwrap_err();
    assert_eq!(e.code, "forbidden_preset_env_key");
    assert_eq!(e.path.as_deref(), Some("preset.env.ANTHROPIC_BASE_URL"));
}

#[test]
fn size_count_and_depth_limits() {
    let big = Value::String("x".repeat(MAX_PAYLOAD_BYTES + 1));
    let e = parse_database_input(&big).unwrap_err();
    assert_eq!((e.status, e.code), (413, "payload_too_large"));

    let many: Vec<Value> = (0..=MAX_PROFILES_PER_DB)
        .map(|_| json!({ "model_identifier": "Mac14,2" }))
        .collect();
    let e = parse_database_input(&Value::Array(many.clone())).unwrap_err();
    assert_eq!(e.code, "too_many_profiles");
    let jsonl = many
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        parse_database_input(&Value::String(jsonl))
            .unwrap_err()
            .code,
        "too_many_profiles"
    );
    assert!(parse_database_input(&Value::Array(many[..MAX_PROFILES_PER_DB].to_vec())).is_ok());

    let deep = json!([{ "a": { "b": { "c": { "d": { "e": { "f": { "g": 1 } } } } } } }]);
    let e = parse_database_input(&deep).unwrap_err();
    assert_eq!(e.code, "too_deep");
    let ok = json!([{ "a": { "b": { "c": { "d": { "e": { "f": 1 } } } } } }]);
    assert!(parse_database_input(&ok).is_ok());
}

#[test]
fn json_array_profiles_object_and_jsonl_all_parse() {
    let arr = parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap();
    assert_eq!(arr.profiles.len(), 3);
    let obj = parse_database_input(&Value::String(MAC_SAMPLE.into())).unwrap();
    assert!(obj.root.contains_key("macos_versions"));
    let pcs: Vec<Value> = serde_json::from_str(PC_SAMPLE).unwrap();
    let ndjson = pcs
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        parse_database_input(&Value::String(ndjson))
            .unwrap()
            .profiles
            .len(),
        3
    );
    let e = parse_database_input(&Value::String("{\"a\":1}\nnot json".into())).unwrap_err();
    assert_eq!(e.code, "invalid_json");
}

#[test]
fn the_real_corpus_survives_the_whitelist_unchanged() {
    let mac = parse_database_input(&Value::String(MAC_SAMPLE.into())).unwrap();
    let r = sanitize_database(&mac);
    assert!(r.valid(), "{:?}", r.errors);
    assert!(r.macos_corpus.is_some());
    assert_eq!(r.kinds(), vec!["macos"]);

    let pc = parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap();
    let r = sanitize_database(&pc);
    assert!(r.valid(), "{:?}", r.errors);
    assert!(r.dropped.ignored.is_empty(), "{:?}", r.dropped.ignored);
    assert_eq!(
        r.pc_corpus.clone().unwrap(),
        serde_json::from_str::<Value>(PC_SAMPLE).unwrap()
    );
    assert_eq!(r.kinds(), vec!["linux"]);
}

#[test]
fn personal_identifiers_are_stripped_and_counted() {
    let mut pcs: Vec<Value> = serde_json::from_str(PC_SAMPLE).unwrap();
    pcs[0]["system"]["Serial Number"] = json!("5CD123ABC");
    pcs[0]["system"]["UUID"] = json!("4C4C4544-0035-3010-8052-B4C04F4E3732");
    pcs[0]["baseboard_serial"] = json!("/ABCDEF/");
    pcs[0]["hostname"] = json!("alices-pc");
    pcs[0]["username"] = json!("alice");
    pcs[0]["full_name"] = json!("Alice Doe");
    pcs[0]["en0_mac"] = json!("a4:83:e7:12:34:56");
    let input = ParsedInput {
        root: Map::new(),
        profiles: pcs,
    };
    let r = sanitize_database(&input);
    assert!(r.valid(), "{:?}", r.errors);
    for k in [
        "serial_number",
        "uuid",
        "baseboard_serial",
        "hostname",
        "username",
        "full_name",
        "en0_mac",
    ] {
        assert!(r.dropped.stripped.contains_key(k), "{k} not reported");
    }
    let stored = r.pc_corpus.clone().unwrap().to_string();
    for needle in [
        "5CD123ABC",
        "4C4C4544",
        "ABCDEF",
        "alices-pc",
        "Alice",
        "12:34:56",
    ] {
        assert!(
            !stored.contains(needle),
            "{needle} reached the stored corpus"
        );
    }
    assert_eq!(
        r.to_json()["distribution"],
        json!({ "linux": 3, "windows": 0, "macos": 0, "pc": 3 })
    );
}

#[test]
fn bad_entries_are_reported_with_their_index() {
    let input = parse_database_input(&json!([
        { "model_identifier": "Mac14,2", "arch": "ppc" },
        { "something": 1 },
        { "system": { "Manufacturer": "Dell" } }
    ]))
    .unwrap();
    let r = sanitize_database(&input);
    assert!(!r.valid());
    assert_eq!(r.errors.len(), 3);
    assert_eq!(r.errors[1]["index"], json!(1));
    assert_eq!(r.entries(), 0);
}

#[test]
fn spec_input_is_validated_and_rebuilt() {
    let mac = sanitize_spec_input(&mac_spec("Air")).unwrap();
    assert_eq!(mac.os, "macos");
    assert_eq!(mac.hardware["model_identifier"], json!("Mac14,2"));
    let win = json!({ "name": "Workstation", "os": "windows", "hardware": {
        "manufacturer": "Example Systems Inc.", "product_name": "Workstation W10",
        "cpu_model": "Intel(R) Core(TM) i5-13500", "ram_gb": 16 } });
    let win_b = sanitize_spec_input(&win).unwrap();
    assert_eq!(win_b.os, "windows");
    let solaris = json!({ "name": "Bad", "os": "solaris", "hardware": {} });
    assert_eq!(
        sanitize_spec_input(&solaris).unwrap_err().path.as_deref(),
        Some("os")
    );

    let b = sanitize_spec_input(&pc_spec("OptiPlex")).unwrap();
    assert_eq!(b.os, "linux");
    assert_eq!(b.mac_oui.as_deref(), Some("3c:22:fb"));
    assert_eq!(b.preset["timezone"], json!("America/Los_Angeles"));
    assert!(!b.hardware.contains_key("serial_number"));
    assert_eq!(b.dropped.stripped.get("hardware_uuid"), Some(&1));

    let mut bad = pc_spec("OptiPlex");
    bad["mac_oui"] = json!("01:00:5e");
    assert_eq!(
        sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
        Some("mac_oui")
    );
    let mut bad = pc_spec("OptiPlex");
    bad["hardware"]["cpuid_vendor"] = json!("CyrixInstead");
    assert_eq!(
        sanitize_spec_input(&bad).unwrap_err().path.as_deref(),
        Some("hardware.cpuid_vendor")
    );
    let mut no_cpu = pc_spec("OptiPlex");
    no_cpu["hardware"]
        .as_object_mut()
        .unwrap()
        .remove("cpu_model");
    assert_eq!(
        sanitize_spec_input(&no_cpu).unwrap_err().path.as_deref(),
        Some("hardware.cpu_model")
    );
}

#[test]
fn spec_file_is_one_flat_kin_computer_template() {
    let store = ComputerSpecStore::new(scratch("specfile"));
    let pc = json!({ "name": "Dell", "os": "linux", "hardware": {
        "manufacturer": "Dell Inc.", "product_name": "Latitude 7440", "cpu_model": "i7-1365U",
        "cpuid_vendor": "GenuineIntel", "cores": 10, "threads": 12, "ram_gb": 32,
        "bios_vendor": "Dell Inc.", "chassis_type": "Notebook", "disk_model": "PM9A1",
        "serial_number": "C02XXXXXXX", "hardware_uuid": "501725B8-5020-445C-B5A1-7ABC85CA2107" },
        "preset": { "theme": "dark", "locale": "en_US.UTF-8", "timezone": "america/los_angeles" },
        "mac_oui": "3C-22-FB" });
    let (doc, _) = store
        .create_spec(Some("u-a"), &pc, "2026-01-01T00:00:00.000Z")
        .unwrap();
    let f = spec_kin_file(&doc);
    assert_eq!(
        f["system"],
        json!({ "Manufacturer": "Dell Inc.", "Product Name": "Latitude 7440" })
    );
    assert_eq!(
        f["processor"],
        json!({ "Version": "i7-1365U", "cpuid_vendor": "GenuineIntel", "cores": 10, "threads": 12 })
    );
    assert_eq!(f["ram_gb"], 32);
    assert_eq!(f["chassis"], json!({ "Type": "Notebook" }));
    assert_eq!(f["disk_hint"], json!({ "model": "PM9A1" }));
    assert_eq!(f["mac_oui"], "3c:22:fb");
    assert_eq!(f["timezone"], "America/Los_Angeles");
    assert!(f.get("profile").is_none() && f.get("kind").is_none());
    let s = f.to_string();
    assert!(!s.contains("C02XXXXXXX") && !s.contains("501725B8"));
}

#[test]
fn database_entries_follow_kin_computer_rules() {
    let (mut bad_mac, _) = first_mac();
    bad_mac["arch"] = json!("ppc");
    refused(json!([bad_mac]));
    let pc = first_pc();
    let dimm = pc["mem_devices"][0].clone();
    let mut p = pc.clone();
    p["mem_devices"] = Value::Array(vec![dimm.clone(); 17]);
    refused(json!([p]));
    for size in [None, Some("lots")] {
        let mut d = dimm.clone();
        match size {
            None => {
                d.as_object_mut().unwrap().remove("Size");
            }
            Some(s) => d["Size"] = json!(s),
        }
        let mut p = pc.clone();
        p["mem_devices"] = json!([d]);
        refused(json!([p]));
    }
    let mut p = pc.clone();
    p["processor"]
        .as_object_mut()
        .unwrap()
        .remove("core_count_num");
    p["processor"]["thread_count_num"] = json!(4);
    refused(json!([p]));
    let mut p = pc.clone();
    p["processor"]["core_count_num"] = json!(65);
    refused(json!([p]));
    let mut p = pc.clone();
    p["system"]["Product Name"] = json!("VMware Virtual Platform");
    refused(json!([p]));
    let r = sanitize_database(&parse_database_input(&Value::String(PC_SAMPLE.into())).unwrap());
    assert!(r.valid(), "{:?}", r.errors);
}

#[test]
fn credential_patterns_match_kin_computer_and_paths_are_redacted() {
    let values = [
        "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
        "ghs_abcdefghijklmnop1234",
        "ghu_abcdefghijklmnop1234",
        "ghr_abcdefghijklmnop1234",
        "socks4://u:p@host:1080",
        "socks4a://u:p@host:1080",
        "socks5h://u:p@host:1080",
        "socks5://u:pa/ss@host:1080",
    ];
    for v in values {
        let c = json!([{ "model_identifier": "Mac14,2", "note": v }]);
        let e = parse_database_input(&c).unwrap_err();
        assert_eq!((e.status, e.code), (400, "secret_detected"), "{v}");
        assert!(!format!("{e:?}").contains(v), "{v} echoed");
    }
    for k in [
        "apikey",
        "api-key",
        "X-Api-Key",
        "x_api_key",
        "Proxy-Authorization",
        "id_token",
    ] {
        let mut o = Map::new();
        o.insert("model_identifier".into(), json!("Mac14,2"));
        o.insert(k.into(), json!("v4lue-zzz"));
        let e = parse_database_input(&Value::Array(vec![Value::Object(o)])).unwrap_err();
        assert_eq!((e.status, e.code), (400, "secret_detected"), "{k}");
        let shown = format!("{:?} {}", e.path, e.message);
        assert!(
            !shown.contains(k) && !shown.contains("v4lue"),
            "{k}: {shown}"
        );
        assert!(shown.contains("<redacted>"), "{k}: {shown}");
    }
    let c = json!([{ "model_identifier": "Mac14,2", "ghp_abcdefghijklmnop": 1 }]);
    let e = parse_database_input(&c).unwrap_err();
    assert!(!format!("{e:?}").contains("ghp_"));
    for c in [
        json!([{ "model_identifier": "Mac14,2", "anthropic_base_url": "x" }]),
        json!([{ "model_identifier": "Mac14,2", "note": "ANTHROPIC_BASE_URL=http://x" }]),
    ] {
        assert_eq!(
            parse_database_input(&c).unwrap_err().code,
            "forbidden_preset_env_key",
            "{c}"
        );
    }
}

#[test]
fn fixed_identifiers_are_refused_and_aliases_stripped() {
    let mut p = first_pc();
    p["system"]["Product Name"] = json!("OptiPlex a4:83:e7:12:34:56");
    let msg = refused(json!([p]));
    assert!(!msg.contains("12:34:56"), "{msg}");
    let mut p = first_pc();
    p["system"]["Version"] = json!("4C4C4544-0035-3010-8052-B4C04F4E3732");
    refused(json!([p]));
    let mut top = first_pc().as_object().unwrap().clone();
    top.insert("IOPlatformSerialNumber".into(), json!("C02X"));
    top.insert("wifi_mac".into(), json!("a4:83:e7:00:00:02"));
    top.insert("board_serial".into(), json!("B1"));
    let r = sanitize_database(&parse_database_input(&json!([top])).unwrap());
    assert!(r.valid(), "{:?}", r.errors);
    for k in ["io_platform_serial_number", "wifi_mac", "board_serial"] {
        assert!(
            r.dropped.stripped.contains_key(k),
            "{k}: {:?}",
            r.dropped.stripped
        );
    }
    let kept = r.pc_corpus.unwrap().to_string();
    for needle in ["00:00:0", "C02X", "B1\""] {
        assert!(!kept.contains(needle), "{needle} kept");
    }
    let mut s = pc_spec("OptiPlex");
    s["hardware"]["product_name"] = json!("OptiPlex-501725B8-5020-445C-B5A1-7ABC85CA2107");
    assert_eq!(sanitize_spec_input(&s).unwrap_err().status, 400);
}

#[test]
fn short_tokens_and_forbidden_credential_keys_are_refused_without_echo() {
    for v in [
        "Bearer abcdef",
        "sk-abcdef",
        "ghp_abcdef",
        "gho_abcdef",
        "ghs_abcdef",
        "github_pat_abcdef",
    ] {
        let e = inspect(&json!({ "note": v }), "").unwrap_err();
        assert_eq!(e.code, "secret_detected", "{v}");
    }
    for key in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "OPENAI_API_KEY",
    ] {
        let body = json!({ "name": "x", "os": "linux", "preset_env": { key: "abc" } });
        let e = sanitize_spec_input(&body).unwrap_err();
        assert_eq!(e.code, "secret_detected", "{key}");
        let shown = format!("{} {:?} {}", e.message, e.path, e.code);
        assert!(!shown.contains(key), "{key} echoed: {shown}");
        assert!(!shown.contains("abc"), "value echoed: {shown}");
    }
}

#[test]
fn profile_ids_and_spec_names_hold_no_fixed_identifiers() {
    for bad in [
        "Desktop/Dell/12345678-1234-4234-8234-123456789abc",
        "Desktop/Dell/a4:83:e7:00:00:01",
    ] {
        let mut pc = first_pc();
        pc["profile_id"] = json!(bad);
        let m = refused(json!([pc]));
        assert!(!m.contains(bad), "{m}");
    }
    for bad in [
        "PC 12345678-1234-4234-8234-123456789abc",
        "PC a4:83:e7:00:00:01",
    ] {
        let mut spec = pc_spec("x");
        spec["name"] = json!(bad);
        let e = sanitize_spec_input(&spec).unwrap_err();
        assert!(!e.message.contains(bad), "{e:?}");
        assert_eq!(e.status, 400);
    }
}

#[test]
fn spec_form_follows_kin_computer_rules() {
    let pc = |hw: Value| json!({ "name": "Dell", "os": "linux", "hardware": hw });
    let base = json!({ "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
        "cpu_model": "i5-13500", "ram_gb": 16 });
    let mut h = base.clone();
    h["threads"] = json!(4);
    assert_eq!(
        sanitize_spec_input(&pc(h)).unwrap_err().path.as_deref(),
        Some("hardware.threads")
    );
    let mut h = base.clone();
    h["threads"] = json!(6);
    assert!(sanitize_spec_input(&pc(h)).is_ok());
}

#[test]
fn r3_secret_key_and_credential_assignments_are_refused_without_echo() {
    let (mac, _) = first_mac();
    let mut dimm = mac.clone();
    dimm["dimm_parts"] = json!({ "secretKey": "x" });
    let mut client = mac.clone();
    client["marketing_name"] = json!("clientSecret=placeholder");
    let mut openai = mac.clone();
    openai["marketing_name"] = json!("OPENAI_API_KEY=placeholder");
    let mut anthropic = mac.clone();
    anthropic["marketing_name"] = json!("ANTHROPIC_API_KEY=placeholder");
    for (case, p, secret) in [
        ("dimm_parts.secretKey", dimm, "secretKey"),
        ("clientSecret=", client, "clientSecret"),
        ("OPENAI_API_KEY=", openai, "OPENAI_API_KEY"),
        ("ANTHROPIC_API_KEY=", anthropic, "ANTHROPIC_API_KEY"),
    ] {
        let e = parse_database_input(&json!({ "profiles": [p] }).to_string().into()).unwrap_err();
        assert_eq!((e.status, e.code), (400, "secret_detected"), "{case}");
        let shown = format!("{} {:?}", e.message, e.path);
        assert!(
            !shown.contains(secret) && !shown.contains("placeholder"),
            "{case}: {shown}"
        );
    }
    let mut s = pc_spec("x");
    s["name"] = json!("apiKey=placeholder");
    let e = sanitize_spec_input(&s).unwrap_err();
    assert_eq!(e.code, "secret_detected");
    let shown = format!("{} {:?}", e.message, e.path);
    assert!(
        !shown.contains("apiKey") && !shown.contains("placeholder"),
        "{shown}"
    );
    assert!(inspect(&json!({ "note": "Version=1.2" }), "").is_ok());
    assert_eq!(
        inspect(&json!({ "note": "ANTHROPIC_BASE_URL=http://x" }), "")
            .unwrap_err()
            .code,
        "forbidden_preset_env_key"
    );
}

#[test]
fn r3_prefixed_and_mixed_separator_macs_are_refused() {
    let bad = [
        "lab-02:00:00:00:00:01",
        "PC-02-00-00-00-00-01",
        "ab-02-00-00-00-00-01-cd",
        "02:00-00:00-00:01",
    ];
    for b in bad {
        let mut s = pc_spec("x");
        s["name"] = json!(b);
        let e = sanitize_spec_input(&s).unwrap_err();
        assert_eq!((e.status, e.path.as_deref()), (400, Some("name")), "{b}");
        let mut pc = first_pc();
        pc["profile_id"] = json!(format!("Desktop/{b}"));
        let m = refused(json!([pc]));
        assert!(!m.contains(b), "{m}");
    }
    for ok in [
        "A4:83:E7",
        "A4-83-E7",
        "PC A4:83:E7",
        "DDR4-3200 2x8GB",
        "Intel(R) Core(TM) i7-8700B CPU @ 3.20GHz",
        "OptiPlex 7010",
    ] {
        let mut s = pc_spec("x");
        s["name"] = json!(ok);
        assert!(sanitize_spec_input(&s).is_ok(), "{ok}");
    }
}

#[test]
fn r4_effective_min_macos_follows_the_bundled_models() {
    let f = |m: &str, arch: &str, explicit: Option<&'static str>| {
        effective_min_macos(m, arch, None, None, explicit)
    };
    assert_eq!(f("Mac16,1", "arm64", None), "15.1");
    assert_eq!(f("Mac15,12", "arm64", None), "14.3");
    assert_eq!(f("iMac20,1", "x64", None), "10.15.6");
    assert_eq!(f("Mac16,1", "arm64", Some("14.0")), "14.0");
}

#[test]
fn r5_effective_min_macos_follows_base_mac_template() {
    let f = effective_min_macos;
    assert_eq!(
        f("Mac99,9", "arm64", Some("Apple M4"), None, Some("14.0")),
        "14.0"
    );
    assert_eq!(f("Mac16,1", "arm64", Some("Apple M2"), None, None), "15.1");
    assert_eq!(f("iMac20,1", "x64", None, None, None), "10.15.6");
    assert_eq!(f("Mac99,9", "arm64", Some("Apple M4"), None, None), "15.1");
    assert_eq!(
        f("Mac99,9", "arm64", Some("Apple M3 Max"), None, None),
        "14.1"
    );
    assert_eq!(
        f(
            "Mac99,9",
            "arm64",
            Some("Apple M4"),
            Some("MacBook Air"),
            None
        ),
        "15.1"
    );
    assert_eq!(
        f(
            "Macmini99,1",
            "x64",
            Some("Intel(R) Core(TM) i5-10500 CPU @ 3.10GHz"),
            None,
            None
        ),
        "10.15.6"
    );
    assert_eq!(
        f("Mac99,8", "arm64", Some("Apple M4 Ultra"), None, None),
        "15.1"
    );
    assert_eq!(
        f("Mac99,8", "arm64", Some("Apple  M2   Ultra"), None, None),
        "12.4"
    );
    assert_eq!(
        f(
            "MacPro99,1",
            "x64",
            Some("Intel(R) Xeon(R) W-9999"),
            None,
            None
        ),
        "10.15.1"
    );
    assert_eq!(
        f(
            "Mac99,7",
            "arm64",
            Some("Apple M9"),
            Some("Mac Studio"),
            None
        ),
        "13.4"
    );
    assert_eq!(
        f("Mac99,7", "arm64", Some("Apple M9"), Some("Mac mini"), None),
        "13.2"
    );
    assert_eq!(
        f(
            "iMac99,1",
            "x64",
            Some("Intel(R) Core(TM) i9-9999 CPU"),
            Some("iMac"),
            None
        ),
        "10.15.6"
    );
    assert_eq!(
        f(
            "Macmini99,1",
            "x64",
            Some("Intel(R) Core(TM) i9-9999 CPU"),
            Some("Mac mini"),
            None
        ),
        "10.14"
    );
    assert_eq!(f("Mac99,7", "arm64", Some("Apple M9"), None, None), "14.1");
    assert_eq!(
        f("Mac99,7", "arm64", Some("Apple M9"), Some("Laptop"), None),
        "14.1"
    );
    assert_eq!(
        f(
            "MacBookPro99,1",
            "x64",
            Some("Intel(R) Core(TM) i9-9999 CPU"),
            None,
            None
        ),
        "10.15.1"
    );
    assert_eq!(
        f("Mac99,9", "arm64", Some("Apple M4"), None, Some("")),
        "15.1"
    );
}

#[test]
fn r5_refused_dimm_part_keys_are_never_echoed() {
    let with_key = |k: &str| {
        let mut p = x64_profile();
        p["dimm_parts"] = json!({ k: "DDR4 2666 SO-DIMM" });
        json!({ "profiles": [p] })
    };
    for (k, shown) in [
        ("Virtual Corp", "Virtual Corp"),
        ("vbox-ram", "vbox-ram"),
        ("Unknown", ".Unknown"),
        ("N/A", "N/A"),
        ("Sam\u{1}sung", "Sam"),
        ("Kingston\nQEMU", "Kingston"),
    ] {
        let content = with_key(k);
        let m = refused(content.clone());
        assert!(!m.contains(shown), "{k:?}: {m}");
        let root = scratch("r5-dimm-key");
        let store = ComputerSpecStore::new(&root);
        let body = import_body(&content, None);
        let r = store.preview_database(&body).unwrap();
        assert!(!r.valid(), "{k:?}");
        assert!(!r.to_json().to_string().contains(shown), "{k:?}");
        let e = store.import_database(None, &body, NOW).unwrap_err();
        assert_eq!(e.status, 400, "{k:?}");
        assert!(
            !format!("{} {:?}", e.message, e.path).contains(shown),
            "{k:?}"
        );
        assert!(!root.join("database.json").exists());
        let _ = fs::remove_dir_all(root);
    }
    assert_eq!(key_label("Sam\u{1}sung"), "<key>");
    assert_eq!(key_label("N/A"), "<key>");
}

#[test]
fn r6_key_label_masks_refused_key_names() {
    for k in [
        "clientSecret=placeholder",
        "OPENAI_API_KEY=placeholder",
        "api_key = x",
        "api_key",
        "sk-1234567890",
    ] {
        assert_eq!(key_label(k), REDACTED, "{k:?}");
    }
    for k in [
        "lab-02:00:00:00:00:01",
        "PC-02-00-00-00-00-01",
        "550e8400-e29b-41d4-a716-446655440000",
        "QEMU",
        "VMware",
        "Unknown",
        "Micron\tA",
    ] {
        assert_eq!(key_label(k), "<key>", "{k:?}");
    }
    for k in [
        "model_identifier",
        "arch",
        "dimm_parts",
        "macos_versions",
        "Micron",
        "SK Hynix",
        "Samsung",
        "Hynix",
    ] {
        assert_eq!(key_label(k), k);
    }
}

#[test]
fn r6_secret_under_a_refused_dimm_key_names_no_key() {
    for (k, v) in [
        ("Unknown", "api_key=placeholder"),
        ("QEMU", "sk-123456"),
        ("VMware", "Bearer abc123"),
    ] {
        let leaks = |path: &str| {
            [k, v, "api_key", "placeholder", "sk-", "Bearer", "abc123"]
                .iter()
                .any(|x| path.contains(x))
        };
        let check = |e: SpecError| {
            assert_eq!((e.status, e.code), (400, "secret_detected"), "{k}: {e:?}");
            let path = e.path.unwrap_or_default();
            assert!(path.contains(".<key>"), "{k}: {path}");
            assert!(!leaks(&path) && !leaks(&e.message), "{k}: {path}");
        };
        let mut p = x64_profile();
        p["dimm_parts"] = json!({ k: v });
        let content = json!({ "profiles": [p] });
        check(inspect(&content, "").unwrap_err());
        let root = scratch("r6-dimm-secret");
        let store = ComputerSpecStore::new(&root);
        for body in [json!({ "content": content }), import_body(&content, None)] {
            check(store.preview_database(&body).unwrap_err());
            check(store.import_database(None, &body, NOW).unwrap_err());
        }
        assert!(!root.join("database.json").exists());
        let mut s = pc_spec("OptiPlex");
        s["hardware"]["dimm_parts"] = json!({ k: v });
        check(sanitize_spec_input(&s).unwrap_err());
        assert!(store.create_spec(None, &s, NOW).is_err());
        let _ = fs::remove_dir_all(root);
    }
}
