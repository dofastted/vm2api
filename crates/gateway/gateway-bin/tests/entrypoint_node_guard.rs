//! The container entrypoint refuses a Node setting with the same judgment as the upgrade preflight:
//! it runs the image's own `kin-gateway` before anything in the data directory is replaced.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

fn guard(envs: &[(&str, &str)]) -> Output {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/docker-entrypoint.sh");
    let script = std::fs::read_to_string(script).expect("read entrypoint");
    let start = script
        .find(r#"if [ "$MODE" = run ] && [ -x "$IMAGE_BIN/kin-gateway" ]; then"#)
        .expect("guard block");
    let end = start + script[start..].find("\nfi\n").expect("end of guard") + 4;
    assert!(
        end < script.find(r#"mkdir -p "$ROOT/vms""#).expect("first write"),
        "the guard must run before the entrypoint writes into the data directory"
    );
    let binary = Path::new(env!("CARGO_BIN_EXE_kin-gateway"));
    Command::new("sh")
        .arg("-c")
        .arg(format!("set -eu\n{}echo reached\n", &script[start..end]))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("MODE", "run")
        .env("IMAGE_BIN", binary.parent().expect("binary dir"))
        .envs(envs.iter().copied())
        .output()
        .expect("run guard")
}

#[test]
fn entrypoint_refuses_a_node_setting_with_the_way_back() {
    let out = guard(&[("KIN_CONTROL_PLANE", "node")]);
    assert_eq!(out.status.code(), Some(78));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    for expected in [
        "KIN_CONTROL_PLANE=node",
        "bg-deploy.sh --restart",
        "v2.0.253",
    ] {
        assert!(stderr.contains(expected), "missing {expected}: {stderr}");
    }
}

#[test]
fn entrypoint_boots_on_settings_that_mean_the_rust_default() {
    for envs in [
        vec![],
        vec![(
            "KIN_RUST_DATAPLANE_PLATFORMS",
            "anthropic,codex,gemini,api",
        )],
        vec![("KIN_RUST_DATAPLANE_MODE", "all"), ("KIN_LEGACY_NODE", "0")],
    ] {
        let out = guard(&envs);
        assert!(out.status.success(), "{envs:?}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "reached\n");
    }
}
