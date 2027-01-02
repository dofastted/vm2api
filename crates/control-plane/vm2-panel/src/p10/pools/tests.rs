use serde_json::json;

#[test]
fn an_existing_zero_inject_pool_only_checks_the_members_it_gains() {
    let member = |id: &str| json!({"node_type": "claude_vm", "node_id": id, "enabled": true});
    let pool = |mode: &str, ids: &[&str]| {
        let members: Vec<_> = ids.iter().map(|id| member(id)).collect();
        json!({"system_prompt_mode": mode, "enabled": true, "members": members})
    };
    let entering = |existing: Option<&serde_json::Value>, target: &serde_json::Value| {
        let members = target["members"].as_array().unwrap();
        super::slots_entering_zero_inject(existing, target, members)
    };
    let zero = pool("zero_inject", &["vm-a", "vm-b"]);
    let mut disabled = zero.clone();
    disabled["enabled"] = json!(false);
    assert!(entering(Some(&zero), &disabled).is_empty());
    assert!(entering(Some(&disabled), &zero).is_empty());
    assert!(entering(Some(&zero), &pool("zero_inject", &["vm-b"])).is_empty());
    let grown = pool("zero_inject", &["vm-a", "vm-b", "vm-c"]);
    assert_eq!(entering(Some(&zero), &grown), ["vm-c"]);

    let passthrough = pool("passthrough", &["vm-a", "vm-b"]);
    assert_eq!(entering(Some(&passthrough), &zero), ["vm-a", "vm-b"]);
    assert_eq!(entering(None, &zero), ["vm-a", "vm-b"]);
    assert!(entering(Some(&zero), &passthrough).is_empty());
}

#[test]
fn pool_proxy_risk_warns_by_default_and_blocks_only_when_enforced() {
    use serde_json::{Map, Value};
    let rows: Vec<Map<String, Value>> = vec![
        json!({
            "id": "px-1",
            "host": "192.0.2.10",
            "geo_ip": "192.0.2.10",
            "geo_isp": "Cogent Communications",
            "bound_vm_id": "vm-a"
        })
        .as_object()
        .unwrap()
        .clone(),
        json!({
            "id": "px-2",
            "host": "192.0.2.20",
            "geo_ip": "192.0.2.20",
            "geo_isp": "AT&T Enterprises, LLC",
            "bound_vm_id": "vm-b"
        })
        .as_object()
        .unwrap()
        .clone(),
    ];
    let members = vec!["vm-a".to_owned(), "vm-b".to_owned()];

    let warnings =
        super::evaluate_pool_proxy_risk("pool-zero", "零注入池", true, &members, &rows, false)
            .expect("default warn-only mode must allow /24 conflict and DC ISP with warnings");
    assert_eq!(warnings.len(), 2);
    assert_eq!(warnings[0]["code"], json!("proxy_subnet_conflict"));
    assert_eq!(warnings[0]["severity"], json!("danger"));
    assert_eq!(warnings[1]["code"], json!("proxy_datacenter_isp_risk"));
    assert_eq!(warnings[1]["severity"], json!("danger"));

    let err_subnet =
        super::evaluate_pool_proxy_risk("pool-zero", "零注入池", true, &members, &rows, true)
            .expect_err("enforce=true must reject /24 conflict with 409");
    assert_eq!(err_subnet.status, Some(http::StatusCode::CONFLICT.as_u16()));
    assert_eq!(err_subnet.code, "proxy_subnet_conflict");

    let dc_only_members = vec!["vm-a".to_owned()];
    let err_dc = super::evaluate_pool_proxy_risk(
        "pool-zero",
        "零注入池",
        true,
        &dc_only_members,
        &rows,
        true,
    )
    .expect_err("enforce=true must reject DC ISP in zero_inject pool with 409");
    assert_eq!(err_dc.status, Some(http::StatusCode::CONFLICT.as_u16()));
    assert_eq!(err_dc.code, "proxy_datacenter_isp_forbidden");
}
