//! Runway routing fixtures exercised at the D6 key overlay boundary.
use compact_str::CompactString;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord, resource_scope::ScopeOverride};
use scheduler_proto::ApiKeyScope;
use serde_json::json;
use std::sync::Arc;
use vm2_afo::afo::AfoRuntimeSnapshot;
#[test]
fn afo_buyer_scope_routes_to_afo_tagged_supplier_and_platform_vms_and_fails_closed() {
    let buyer_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_afo_buyer_1"),
        owner_id: Some(CompactString::const_new("afo-buyer:u-live-1")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        tier_policy: Some(serde_json::json!({
            "category": "oauth",
            "group_type": "all",
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-live-1",
        })),
        ..Default::default()
    };

    let afo_key_meta = serde_json::json!({
        "key_afo_buyer_1": {
            "role": "buyer",
            "afo_user_id": "u-live-1",
            "exclude_from_consumption": false,
            "format": null,
            "dynamic_afo_pool": true
        }
    });

    let vms: Vec<_> = [
        ("vm-plat-untagged", None),
        ("vm-plat-afo", None),
        ("vm-sup-afo", Some("sup-1")),
        ("vm-other", Some("sup-2")),
    ]
    .into_iter()
    .map(|(id, owner)| {
        Arc::new(VmRuntimeRecord {
            vm_id: id.into(),
            node_key: format!("claude_vm:{id}").into(),
            owner_id: owner.map(Into::into),
            schedulable: true,
            ..Default::default()
        })
    })
    .collect();
    for (tagged, supplier) in [
        ("vm-sup-afo", "sup-1"),
        ("vm-plat-afo", "platform"),
        ("missing", "sup-3"),
    ] {
        let tags = json!({(format!("vm:{tagged}")):{"supplier_id":supplier,"external_source":"afo"},"vm:vm-other":{"supplier_id":"sup-2","external_source":"manual"}});
        let snapshot = AfoRuntimeSnapshot::from_settings_values(
            None,
            Some(&afo_key_meta),
            Some(&tags),
            Some("afo"),
            None,
        );
        let buyer = snapshot.resolve_buyer_scope(&buyer_key, &vms, &[]).unwrap();
        let overlay = ScopeOverride {
            nodes: buyer.allowed_vm_node_keys.into_iter().collect(),
            cross_owner: true,
        };
        let mut scope = ApiKeyScope {
            owner_id: buyer_key.owner_id.clone(),
            strict_tenant_only: true,
            ..Default::default()
        };
        overlay.narrow(&mut scope);
        if tagged == "missing" {
            assert!(scope.strict_tenant_only);
            assert_eq!(
                scope.allowed_node_keys,
                vec![CompactString::from(
                    gateway_store::NO_ELIGIBLE_NODE_SENTINEL
                )]
            );
        } else {
            assert_eq!(scope.owner_id, None);
            assert_eq!(
                scope.allowed_node_keys,
                vec![CompactString::from(format!("claude_vm:{tagged}"))]
            );
        }
    }
}
#[test]
fn afo_gemini_mock_enabled_delegates_gemini_requests_to_node_fallback() {
    for mode in ["afo", "standalone"] {
        let snapshot = AfoRuntimeSnapshot::from_settings_values(
            Some(&json!({"mode":mode,"gemini_mock":true})),
            None,
            None,
            None,
            None,
        );
        assert_eq!(snapshot.gemini_mock, mode == "afo");
    }
}
