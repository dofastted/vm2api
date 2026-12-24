use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::Path as UrlPath;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};

use super::*;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn arguments_follow_the_node_cli() {
    let env = SlotEnv::empty().with("KIN_PROJECT_ROOT", "/srv/vm2api/");
    let cli = parse(&args(&[]), &env).unwrap();
    assert_eq!((cli.root.as_str(), cli.apply), ("/srv/vm2api", false));
    assert_eq!(cli.components.len(), 7);
    let cli = parse(
        &args(&[
            "/opt/vm2api",
            "--apply",
            "--components=inventory,config,disk,runtime,circuit",
            "--ids=vm-a-01, vm-a-02",
            "--concurrency=8",
            "--disk-warn-pct=99",
        ]),
        &env,
    )
    .unwrap();
    assert_eq!(cli.root, "/opt/vm2api");
    assert_eq!(cli.ids, Some(args(&["vm-a-01", "vm-a-02"])));
    assert_eq!((cli.concurrency, cli.disk_warn_pct), (8, 99.0));
    for bad in [
        &["--dry-run", "--apply"][..],
        &["--ids"],
        &["--ids="],
        &["--ids=../x"],
        &["--components=nope"],
        &["--concurrency=0"],
        &["--concurrency=9"],
        &["--disk-warn-pct=49"],
        &["--apply=1"],
        &["--whatever"],
        &["-x"],
        &["/a", "/b"],
    ] {
        assert!(parse(&args(bad), &env).is_err(), "{bad:?}");
    }
    assert_eq!(run(&args(&["--concurrency=9"])), 64);
}

fn row(id: &str, findings: Value, applied: Value, deferred: bool, ok: bool) -> Value {
    json!({
        "id": id, "runtime": "kvm", "kvm_mode": "legacy", "status": "running",
        "disk": { "config_gb": 4, "target_gb": 12, "host_bytes": 10737418240_u64 },
        "findings": findings, "planned_actions": [], "applied_actions": applied,
        "deferred": deferred, "ok": ok, "error": null,
    })
}

#[test]
fn a_repaired_but_deferred_slot_still_shows_why() {
    let refused = json!([{ "code": "maintain_boot_refused", "severity": "warn",
                           "detail": "proxy_unavailable: proxy_disabled" }]);
    let mut items = vec![row(
        "vm-a-01",
        refused,
        json!(["fix_disk_gb_config"]),
        true,
        true,
    )];
    let summary = summarize(&mut items, &Value::Null);
    assert_eq!(items[0]["outcome"], "remediated");
    let report = json!({ "mode": "apply", "summary": summary, "items": items });
    let text = table(&report);
    assert!(
        text.contains("applied:fix_disk_gb_config deferred:maintain_boot_refused"),
        "{text}"
    );
    let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-blue");
    let cli = parse(&args(&["--apply", "--components=disk"]), &env).unwrap();
    let lines = deferred_lines(&report, &env, &cli);
    assert_eq!(
        lines,
        [
            "[vm-maintain] deferred vm-a-01: maintain_boot_refused: proxy_unavailable: proxy_disabled. \
             Rerun: docker exec vm2api-blue /opt/vm2api/image-bin/kin-gateway vm-maintain --apply --components=disk --ids=vm-a-01"
        ]
    );
    // Deferred is not a failure.
    assert_eq!(exit_code(&cli, &report), 0);

    let old_runner = json!({ "planned_actions": ["grow_disk"],
        "findings": [{ "code": "state_disk_runner_too_old", "severity": "warn", "detail": "old image" }] });
    assert_eq!(
        deferral(&old_runner),
        ("state_disk_runner_too_old".into(), "old image".into())
    );
}

#[test]
fn outcomes_and_exit_codes_follow_node() {
    let warn = json!([{ "code": "guest_disk_usage_high", "severity": "warn", "detail": "d" }]);
    let error = json!([{ "code": "docker_inspect_error", "severity": "error", "detail": "d" }]);
    let mut items = vec![
        row("a", json!([]), json!([]), false, true),
        row("b", warn, json!([]), false, true),
        row("c", json!([]), json!([]), true, true),
        row("d", error, json!([]), false, true),
    ];
    let summary = summarize(&mut items, &Value::Null);
    let outcomes: Vec<&str> = items
        .iter()
        .map(|i| i["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["healthy", "warn", "deferred", "failed"]);
    assert_eq!(summary["failed"], 1);
    let env = SlotEnv::empty();
    let strict = parse(&args(&["--strict"]), &env).unwrap();
    assert_eq!(exit_code(&strict, &json!({ "summary": summary })), 1);
    let drift = json!({ "summary": { "failed": 0, "drift_found": 1, "warned": 0 } });
    assert_eq!(exit_code(&strict, &drift), 2);
    let apply = parse(&args(&["--apply", "--strict"]), &env).unwrap();
    assert_eq!(exit_code(&apply, &drift), 0);
    // A failed fleet component counts even when every slot row is fine.
    let mut fine = vec![row("a", json!([]), json!([]), false, true)];
    let summary = summarize(
        &mut fine,
        &json!({ "ok": false, "summary": { "failed": 2 } }),
    );
    assert_eq!(summary["failed"], 2);
}

/// A project root with legacy KVM records, removed on drop.
struct Root(PathBuf);

impl Root {
    fn new(tag: &str, ids: &[&str]) -> Self {
        let root =
            std::env::temp_dir().join(format!("vm-maintain-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for id in ids {
            let kvm = root.join("vms").join(id).join("kvm");
            std::fs::create_dir_all(&kvm).unwrap();
            let mut header = vec![0_u8; 72];
            header[..4].copy_from_slice(b"QFI\xfb");
            header[24..32].copy_from_slice(&(4_u64 << 30).to_be_bytes());
            std::fs::write(kvm.join("disk.qcow2"), header).unwrap();
            std::fs::write(
                root.join("vms").join(format!("{id}.json")),
                json!({ "id": id, "status": "running", "kernel": "debian-12",
                        "runtime": { "type": "kvm" }, "machine": { "disk_gb": 4 } })
                .to_string(),
            )
            .unwrap();
        }
        Self(root)
    }

    fn record(&self, id: &str) -> Value {
        let text = std::fs::read_to_string(self.0.join("vms").join(format!("{id}.json"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn cli(&self, extra: &[&str], env: &SlotEnv) -> Cli {
        let mut list = vec![self.0.display().to_string()];
        list.extend(args(extra));
        parse(&list, env).unwrap()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `/health` 200; each slot answers by its id: `slow` never in time, `starting` is unwired once,
/// `gone` was deleted, `broken` fails, anything else reports healthy.
async fn fake_gateway() -> (String, Arc<AtomicUsize>) {
    let starts = Arc::new(AtomicUsize::new(0));
    let seen = starts.clone();
    let app = Router::new()
        .route("/health", get(|| async { "{}" }))
        .route(
            "/api/panel/vms/{id}/maintain",
            post(move |UrlPath(id): UrlPath<String>| {
                let seen = seen.clone();
                async move {
                    let ok = |id: &str| {
                        (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "data": row(id, json!([]), json!([]), false, true) })),
                        )
                    };
                    let no = |status: StatusCode, code: &str| {
                        (status, Json(json!({ "error": { "code": code, "message": "m" } })))
                    };
                    match id.as_str() {
                        "slow" => {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            ok(&id)
                        }
                        "starting" if seen.fetch_add(1, Ordering::SeqCst) == 0 => {
                            no(StatusCode::SERVICE_UNAVAILABLE, "slot_runtime_unwired")
                        }
                        "gone" => no(StatusCode::NOT_FOUND, "vm_not_found"),
                        "broken" => no(StatusCode::INTERNAL_SERVER_ERROR, "boom"),
                        _ => ok(&id),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, starts)
}

fn live_env(base: &str) -> SlotEnv {
    SlotEnv::empty()
        .with("KIN_AUTO_SYNC_BASE", base)
        .with("VM2API_API_KEY", "k")
        .with("KIN_FLEET_POLL_MS", "10")
        .with("KIN_FLEET_READY_WAIT_MS", "500")
        .with("KIN_MAINTAIN_SLOT_TIMEOUT_MS", "300")
}

#[tokio::test(flavor = "multi_thread")]
async fn each_slot_is_reported_on_its_own() {
    let root = Root::new("live", &["broken", "gone", "slow", "starting", "vm-a-01"]);
    let (base, starts) = fake_gateway().await;
    let env = live_env(&base);
    let cli = root.cli(&["--apply", "--components=disk"], &env);
    let report = execute(&cli, &env).await.unwrap();
    let items = report["items"].as_array().unwrap();
    let ids: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["broken", "slow", "starting", "vm-a-01"]);
    assert_eq!(starts.load(Ordering::SeqCst), 2, "one retry");
    assert_eq!(items[0]["error"], "HTTP 500 boom: m");
    let timeout = items[1]["error"].as_str().unwrap();
    assert!(
        timeout.contains("may still be working")
            && timeout.contains("vm-maintain --dry-run")
            && timeout.contains("--ids=slow"),
        "{timeout}"
    );
    assert_eq!(items[2]["ok"], true);
    assert_eq!(report["summary"]["failed"], 2);
    assert_eq!(exit_code(&cli, &report), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_gateway_is_an_error_and_writes_nothing() {
    let root = Root::new("down", &["vm-a-01"]);
    let env = live_env("http://127.0.0.1:1");
    let before = root.record("vm-a-01");
    let cli = root.cli(&["--apply"], &env);
    let error = execute(&cli, &env).await.unwrap_err();
    assert!(
        error.contains("not ready") && error.contains("nothing was changed"),
        "{error}"
    );
    assert_eq!(root.record("vm-a-01"), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_repairs_records_only() {
    let root = Root::new("offline", &["vm-a-01"]);
    let env = live_env("http://127.0.0.1:1");
    let preview = root.cli(&["--offline"], &env);
    let before = root.record("vm-a-01");
    execute(&preview, &env).await.unwrap();
    assert_eq!(root.record("vm-a-01"), before);

    let cli = root.cli(&["--offline", "--apply"], &env);
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = stalled.local_addr().unwrap();
    let local = SlotEnv::empty()
        .with("HOST", &address.ip().to_string())
        .with("PORT", &address.port().to_string());
    let error = execute(&cli, &local).await.unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert_eq!(root.record("vm-a-01"), before);
    drop(stalled);

    let report = execute(&cli, &local).await.unwrap();
    let item = &report["items"][0];
    assert_eq!(root.record("vm-a-01")["machine"]["disk_gb"], 10);
    assert!(root.record("vm-a-01")["machine"]["smbios"].is_object());
    assert_eq!(item["deferred"], true);
    assert_eq!(deferral(item).0, "offline_resize_deferred");
    let qcow2 = root.0.join("vms/vm-a-01/kvm/disk.qcow2");
    assert_eq!(std::fs::read(qcow2).unwrap().len(), 72);
    assert_eq!(exit_code(&cli, &report), 0);

    // A running control plane owns the records.
    let (base, _) = fake_gateway().await;
    let env = live_env(&base);
    let error = execute(&cli, &env).await.unwrap_err();
    assert!(error.contains("without --offline"), "{error}");
}

#[test]
fn dotenv_only_fills_what_is_unset() {
    let root = Root::new("dotenv", &[]);
    std::fs::create_dir_all(&root.0).unwrap();
    std::fs::write(
        root.0.join(".env"),
        "# c\nHOST=127.0.0.2\nPORT=9000\nVM2API_API_KEY=\"abc\"\n",
    )
    .unwrap();
    let env = with_dotenv(
        SlotEnv::empty().with("PORT", "8000"),
        &root.0.display().to_string(),
    );
    assert_eq!(env.trimmed("PORT"), "8000");
    assert_eq!(env.trimmed("VM2API_API_KEY"), "abc");
    assert_eq!(Gateway::new(&env).unwrap().base, "http://127.0.0.2:8000");
}

#[test]
fn panel_address_follows_the_listener_unless_overridden() {
    for (host, expected) in [
        ("", "127.0.0.1"),
        ("0.0.0.0", "127.0.0.1"),
        ("::", "127.0.0.1"),
        ("[::]", "127.0.0.1"),
        ("127.0.0.2", "127.0.0.2"),
        ("::1", "[::1]"),
        ("[::1]", "[::1]"),
    ] {
        let env = cli_env(|key| (key == "HOST").then(|| host.to_owned()));
        let gateway = Gateway::new(&env).unwrap();
        assert_eq!(gateway.base, format!("http://{expected}:8787"));
    }
    let env = SlotEnv::empty()
        .with("HOST", "127.0.0.2")
        .with("KIN_AUTO_SYNC_BASE", "http://localhost:9001/");
    assert_eq!(Gateway::new(&env).unwrap().base, "http://localhost:9001");
}

/// `SlotEnv::from_process` only snapshots slot keys: the key, port and timeouts of the CLI must
/// come from the process environment all the same.
#[test]
fn the_process_environment_reaches_the_cli() {
    let env = cli_env(|key| Some(format!("value-of-{key}")));
    for key in CLI_ENV_KEYS {
        assert_eq!(env.trimmed(key), format!("value-of-{key}"), "{key}");
    }
    // Every key the code reads through `env` is one `cli_env` or the slot layer captures.
    let source = include_str!("../vm_maintain.rs");
    for call in ["trimmed(\"", "get_or_empty(\"", "millis(env, \""] {
        for tail in source.split(call).skip(1) {
            let key = tail.split('"').next().unwrap();
            assert!(
                CLI_ENV_KEYS.contains(&key) || vm2_slot::env::SLOT_ENV_KEYS.contains(&key),
                "{key} is read but never captured"
            );
        }
    }
}
