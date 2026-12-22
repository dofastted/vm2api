//! Buyer routing tests at the plugin boundary used by the action acquisition hook.
use compact_str::CompactString;
use gateway_store::{
    ApiKeyAuthRecord, NO_ELIGIBLE_NODE_SENTINEL, UNOWNED_DENY_SENTINEL, VmRuntimeRecord,
};
use scheduler_proto::ModelFamily;
use serde_json::json;
use std::sync::Arc;
use vm2_afo::afo::AfoRuntimeSnapshot;

#[test]
fn p2_action_acquire_applies_afo_buyer_scope_for_codex_and_gemini_and_fails_closed() {
    let afo_snap = Arc::new(AfoRuntimeSnapshot::from_settings_values(
        Some(&json!({ "mode": "afo" })),
        Some(&json!({
            "key_p2_buyer": { "role": "buyer", "afo_user_id": "u-p2", "format": "all" }
        })),
        Some(&json!({
            "vm:cx-sup": { "supplier_id": "sup-1", "external_source": "afo" },
            "gemini:gem-sup": { "supplier_id": "sup-2", "external_source": "afo" }
        })),
        None,
        None,
    ));
    let vms = vec![
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cx-sup"),
            node_key: CompactString::const_new("codex_vm:cx-sup"),
            owner_id: Some(CompactString::const_new("sup-1")),
            schedulable: true,
            ..Default::default()
        }),
        Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("cx-untagged"),
            node_key: CompactString::const_new("codex_vm:cx-untagged"),
            owner_id: None,
            schedulable: true,
            ..Default::default()
        }),
    ];
    let buyer_key = ApiKeyAuthRecord {
        id: CompactString::const_new("key_p2_buyer"),
        owner_id: Some(CompactString::const_new("afo-buyer:u-p2")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({
            "category": "oauth",
            "group_type": "all",
            "permission_tier": "tenant",
            "owner_id": "afo-buyer:u-p2"
        })),
        ..Default::default()
    };

    let scope = afo_snap.resolve_buyer_scope(&buyer_key, &vms, &[]).unwrap();
    for (family, node) in [
        (ModelFamily::Openai, "codex_vm:cx-sup"),
        (ModelFamily::Gemini, "gemini_env:gem-sup"),
    ] {
        assert_eq!(scope.resolve_scheduler_owner_scope(family), (None, false));
        assert_eq!(
            scope.resolve_allowed_node_keys(family),
            vec![CompactString::from(node)]
        );
    }
    let mut empty = (*afo_snap).clone();
    empty.vm_tags.clear();
    empty.gemini_tags.clear();
    let denied = empty.resolve_buyer_scope(&buyer_key, &vms, &[]).unwrap();
    assert_eq!(
        denied.resolve_scheduler_owner_scope(ModelFamily::Openai),
        (Some(UNOWNED_DENY_SENTINEL.into()), true)
    );
    assert_eq!(
        denied.resolve_allowed_node_keys(ModelFamily::Openai),
        vec![CompactString::from(NO_ELIGIBLE_NODE_SENTINEL)]
    );
}
