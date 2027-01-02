use super::*;

#[test]
fn strict_pool_scope_drops_legacy_vm_pins() {
    let body = json!({"allowed_vms":["vm-foreign"]});
    assert_eq!(legacy_scope_allowed_vms(&body, true), Some(json!([])));
    assert_eq!(
        legacy_scope_allowed_vms(&body, false),
        Some(json!(["vm-foreign"]))
    );
}

#[test]
fn member_pool_restore_drops_unvalidated_vm_pins() {
    let mut scope = Scope {
        group_type: "all".into(),
        allowed_vms: vec!["vm-foreign".into()],
        vm_pool_id: None,
    };
    restore_member_pool_binding(&mut scope, &json!({"vm_pool_id":"pool_a1b2c3d4"}));
    assert_eq!(scope.vm_pool_id.as_deref(), Some("pool_a1b2c3d4"));
    assert!(scope.allowed_vms.is_empty());
}

#[test]
fn resource_scope_replaces_legacy_vm_pins() {
    let current = json!({"group_type":"openai","allowed_vms":["vm-openai-1"]});
    for mut body in [
        json!({"access_mode":"all"}),
        json!({"access_mode":"scoped","platforms":["openai"]}),
    ] {
        resources::normalize(&mut body, true, &current, &[], &[], false).unwrap();
        assert_eq!(body["allowed_vms"], json!([]));
        assert_eq!(body["group_type"], "all");
    }
    for preview in [false, true] {
        let mut mixed = json!({"access_mode":"all","allowed_vms":["vm-openai-1"]});
        let result = resources::normalize(&mut mixed, true, &current, &[], &[], preview);
        assert_eq!(result.unwrap_err().status, Some(400));
    }
}

#[test]
fn legacy_scope_is_equivalent_only_when_proven() {
    let snapshot = |trusted: Value| -> scheduler_proto::ConfigSnapshot {
        let vm = json!({"node_key":"codex_vm:a","node_id":"a","node_type":"codex_vm","provider":"openai"});
        let api = json!({"node_key":"api_endpoint:p","node_id":"p","node_type":"api_endpoint","provider":"openai"});
        serde_json::from_value(json!({"nodes":[vm,api],"trusted_downgrade_pool_ids":trusted,"pools":[
                {"id":"__virtual_codex__","members":[vm]},{"id":"p1","members":[vm,api]},{"id":"p2","members":[vm]}
            ]}))
            .unwrap()
    };
    let (plain, risky) = (snapshot(json!([])), snapshot(json!(["p1"])));
    let conversion = |raw: Value, ids: &[&str], role: Option<&str>, snap| {
        let ids: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
        resources::summary(&raw, &ids, role, Some(snap))["conversion"].clone()
    };
    let all = json!({"group_type":"all","category":"oauth"});
    for (raw, ids, role) in [
        (all.clone(), &[][..], None),
        (json!({"group_type":"gemini"}), &[][..], None),
        (
            json!({"group_type":"all","pool_binding_mode":"strict_pool"}),
            &["p1"][..],
            None,
        ),
    ] {
        let got = conversion(raw.clone(), ids, role, &plain);
        assert_eq!(got["equivalent"], true, "{raw} {got}");
        assert!(got["reason"].is_null());
    }
    for (raw, ids, role, snap, reason) in [
        (
            json!({"group_type":"openai","allowed_vms":["a"]}),
            &[][..],
            None,
            &plain,
            "pinned_resources",
        ),
        (
            json!({"group_type":"all","permission_tier":"resource"}),
            &[][..],
            None,
            &plain,
            "pinned_resources",
        ),
        (
            json!({"group_type":"all","category":"api"}),
            &[][..],
            None,
            &plain,
            "channel_only",
        ),
        (
            json!({"group_type":"all","user_id":"u"}),
            &[][..],
            Some("user"),
            &plain,
            "google_included",
        ),
        (
            json!({"group_type":"all","default_pool_id":"p1"}),
            &["p1", "p2"][..],
            None,
            &plain,
            "multiple_pools",
        ),
        (
            json!({"group_type":"all","pool_binding_mode":"strict_pool"}),
            &[][..],
            None,
            &plain,
            "no_resources",
        ),
        (
            json!({"group_type":"all"}),
            &["gone"][..],
            None,
            &plain,
            "pool_missing",
        ),
        (all.clone(), &[][..], None, &risky, "downgrade_channels"),
        (
            json!({"group_type":"all","permission_tier":"tenant"}),
            &[][..],
            None,
            &plain,
            "no_resources",
        ),
        (
            json!({"group_type":"all","permission_tier":"tenant","user_id":"u"}),
            &[][..],
            Some("admin"),
            &plain,
            "no_resources",
        ),
        (
            json!({"group_type":"openai","permission_tier":"tenant","user_id":"u"}),
            &[][..],
            Some("admin"),
            &plain,
            "no_resources",
        ),
    ] {
        let got = conversion(raw.clone(), ids, role, snap);
        assert_eq!(got["equivalent"], false, "{raw} {got}");
        assert_eq!(got["reason"], reason, "{raw} {got}");
        if raw["permission_tier"] == "tenant" {
            assert_eq!(got["accounts_added"], 1, "{raw} {got}");
        }
    }
    assert!(resources::summary(&all, &[], None, None)["conversion"].is_null());
}
