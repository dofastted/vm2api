use super::*;
use crate::route_manifest::{OwnerConfig, RouteManifest, RouteOwnership};

fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn settings_that_ask_for_node_are_listed() {
    for (key, value) in [
        ("KIN_LEGACY_NODE", "1"),
        ("KIN_LEGACY_NODE", " TRUE "),
        ("KIN_LEGACY_NODE", "yes"),
        ("KIN_GATEWAY_ENABLED", "0"),
        ("KIN_GATEWAY_ENABLED", "False"),
        ("KIN_GATEWAY_ENABLED", "no"),
        ("KIN_CONTROL_PLANE", "Node"),
        ("KIN_SCHEDULER_TOPOLOGY_OWNER", "node"),
        ("KIN_ROUTE_OWNER_INFERENCE", "node"),
        ("KIN_ROUTE_OWNER_PANEL", " NODE"),
        ("KIN_RUST_DATAPLANE_MODE", "off"),
        ("KIN_RUST_DATAPLANE_MODE", "shadow"),
        ("KIN_RUST_DATAPLANE_MODE", "anthropic"),
        ("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic,codex"),
        ("KIN_RUST_DATAPLANE_PLATFORMS", "off"),
    ] {
        assert_eq!(
            node_settings(vars(&[(key, value)])),
            [format!("{key}={}", value.trim())],
            "{key}={value}"
        );
    }
}

const RUST_DEFAULTS: [(&str, &str); 14] = [
    ("KIN_LEGACY_NODE", "0"),
    ("KIN_LEGACY_NODE", ""),
    ("KIN_GATEWAY_ENABLED", "1"),
    ("KIN_GATEWAY_ENABLED", ""),
    ("KIN_CONTROL_PLANE", "rust"),
    ("KIN_CONTROL_PLANE", ""),
    ("KIN_SCHEDULER_TOPOLOGY_OWNER", "rust"),
    ("KIN_ROUTE_OWNER_PANEL", "rust"),
    ("KIN_RUST_DATAPLANE_MODE", "all"),
    ("KIN_RUST_DATAPLANE_MODE", "*"),
    ("KIN_RUST_DATAPLANE_MODE", " "),
    ("KIN_RUST_DATAPLANE_PLATFORMS", "all"),
    ("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic,codex,gemini,api"),
    ("KIN_NODE_INTERNAL_PORT", "8788"),
];

#[test]
fn values_that_mean_the_rust_default_pass() {
    for (key, value) in RUST_DEFAULTS {
        assert!(
            node_settings(vars(&[(key, value)])).is_empty(),
            "{key}={value}"
        );
    }
    // An explicit platform list wins over the mode.
    assert!(
        node_settings(vars(&[
            ("KIN_RUST_DATAPLANE_MODE", "off"),
            ("KIN_RUST_DATAPLANE_PLATFORMS", "all"),
        ]))
        .is_empty()
    );
}

#[test]
fn every_environment_that_hosts_node_today_is_listed() {
    let mut cases = vec![
        vars(&[("KIN_CONTROL_PLANE", "node")]),
        vars(&[("KIN_RUST_DATAPLANE_MODE", "off")]),
        vars(&[("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic")]),
    ];
    for group in RouteManifest::embedded().groups() {
        let key = format!("KIN_ROUTE_OWNER_{}", group.to_ascii_uppercase());
        cases.push(vars(&[(&key, "node")]));
    }
    for env in cases {
        let manifest = RouteManifest::embedded();
        let owners = OwnerConfig::from_vars(&manifest, env.clone()).unwrap();
        assert!(
            RouteOwnership::new(manifest, owners).needs_node(),
            "{env:?}"
        );
        assert!(!node_settings(env.clone()).is_empty(), "{env:?}");
    }
}

/// The other direction: what passes never needs Node, so nothing is left to forward to it.
#[test]
fn nothing_that_passes_needs_node() {
    for (key, value) in RUST_DEFAULTS {
        let manifest = RouteManifest::embedded();
        let owners = OwnerConfig::from_vars(&manifest, vars(&[(key, value)])).unwrap();
        assert!(
            !RouteOwnership::new(manifest, owners).needs_node(),
            "{key}={value}"
        );
    }
}

#[test]
fn startup_refuses_with_the_settings_and_both_ways_out() {
    assert!(startup_refusal(vars(&[("KIN_CONTROL_PLANE", "rust")])).is_none());
    let message = startup_refusal(vars(&[("KIN_CONTROL_PLANE", "node")])).unwrap();
    for needed in [
        "KIN_CONTROL_PLANE=node",
        "up -d --no-deps --force-recreate vm2api",
        "bg-deploy.sh --restart",
        LAST_NODE_RELEASE,
    ] {
        assert!(message.contains(needed), "{needed}: {message}");
    }
}
