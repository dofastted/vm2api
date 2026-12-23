use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;

use super::*;
use crate::cli_ops::seed_crag::tests::seed_signed_crag_pkg;

const TAG: &str = "payload-2026.12.07-crag-5.0.3";
const CORE: &str = "a0048eab957e905de426e9af3a412075c0579a9bc711dd92242d0b57a1ccde83";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fixture {
    /// The pinned 5.0.3 package on disk; `vms` hold no copy until `install` gives them one.
    fn new(vms: &[Value]) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "vm2-update-crag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in ["config", "vms", "deploy"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("config/routing.json"),
            r#"{"inference":{"dataplane":"wrap"}}"#,
        )
        .unwrap();
        let fixture = Self(root);
        seed_signed_crag_pkg(&fixture.package());
        let sha = sha256_hex(&fs::read(fixture.package().join("manifest.json")).unwrap());
        fs::write(
            fixture.0.join("deploy/payload.json"),
            json!({ "crag_release": TAG, "files": [{ "path": "share/crag/kernels/v2/amd64/manifest.json", "sha256": sha }] })
                .to_string(),
        )
        .unwrap();
        for vm in vms {
            fixture.record(vm);
        }
        fixture
    }

    fn record(&self, vm: &Value) {
        let id = vm["id"].as_str().unwrap();
        fs::write(self.0.join(format!("vms/{id}.json")), vm.to_string()).unwrap();
    }

    fn package(&self) -> PathBuf {
        self.0.join("share/crag/kernels/v2/amd64")
    }

    fn installed(&self, id: &str) -> PathBuf {
        self.0.join("vms").join(id).join("cli-home/.kin/crag-v2")
    }

    /// A slot copy at `version`.
    fn install(&self, id: &str, version: &str) {
        let dir = self.installed(id);
        let _ = fs::remove_dir_all(&dir);
        seed_signed_crag_pkg(&dir);
        set_version(&dir, version);
    }

    fn version(&self, id: &str) -> String {
        let text = fs::read(self.installed(id).join("manifest.json")).unwrap();
        serde_json::from_slice::<Value>(&text).unwrap()["software_version"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn locked(&self) -> bool {
        self.0.join("share/crag/kernels/v2/.update-lock").exists()
    }
}

/// The signatures do not cover `software_version`.
fn set_version(dir: &Path, version: &str) {
    let file = dir.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["software_version"] = json!(version);
    fs::write(file, manifest.to_string()).unwrap();
}

fn crag(id: &str, status: &str) -> Value {
    json!({ "id": id, "dataplane": "crag", "crag_kernel_version": "v2", "status": status })
}

fn wrap(id: &str) -> Value {
    json!({ "id": id, "dataplane": "wrap", "status": "running" })
}

struct Panel {
    root: PathBuf,
    /// Per slot: what the job reports instead of installing.
    replies: Mutex<BTreeMap<String, Value>>,
    calls: Mutex<Vec<(String, Value)>>,
    items: Mutex<Vec<Value>>,
}

/// Like the server: the job copies the package into each slot it accepts.
async fn serve(fixture: &Fixture) -> (Arc<Panel>, SlotEnv) {
    let panel = Arc::new(Panel {
        root: fixture.0.clone(),
        replies: Mutex::default(),
        calls: Mutex::default(),
        items: Mutex::default(),
    });
    let app = Router::new()
        .route(
            "/api/panel/kernels/pull",
            post(|State(p): State<Arc<Panel>>, Json(body): Json<Value>| async move {
                p.calls.lock().push(("pull".into(), body));
                Json(json!({ "data": { "kernel": "crag", "release": { "tag": "v5.0.3", "payload_tag": TAG } } }))
            }),
        )
        .route(
            "/api/panel/kernels/crag-update",
            post(|State(p): State<Arc<Panel>>, Json(body): Json<Value>| async move {
                p.calls.lock().push(("crag-update".into(), body.clone()));
                let items = body["targets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|target| {
                        let id = target["id"].as_str().unwrap();
                        if let Some(reply) = p.replies.lock().get(id) {
                            return reply.clone();
                        }
                        let dir = p.root.join("vms").join(id).join("cli-home/.kin/crag-v2");
                        let _ = fs::remove_dir_all(&dir);
                        seed_signed_crag_pkg(&dir);
                        json!({ "id": id, "ok": true, "payload_tag": target["payload_tag"] })
                    })
                    .collect();
                *p.items.lock() = items;
                // The server answers 202 for a background job.
                (StatusCode::ACCEPTED, Json(json!({ "data": { "job_id": "job-1" } })))
            }),
        )
        .route(
            "/api/panel/kernels/install",
            get(|State(p): State<Arc<Panel>>| async move {
                let items = p.items.lock().clone();
                let ok = items.iter().all(|i| i["ok"] == true);
                Json(json!({ "data": { "state": "completed", "report": { "ok": ok, "items": items } } }))
            }),
        )
        .with_state(panel.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let env = SlotEnv::empty()
        .with(
            "KIN_AUTO_SYNC_BASE",
            &format!("http://{}", listener.local_addr().unwrap()),
        )
        .with("VM2API_API_KEY", "sk-test")
        .with("KIN_UPDATE_CRAG_POLL_MS", "5")
        .with("KIN_UPDATE_CRAG_CORE_WAIT_MS", "0");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (panel, env)
}

/// Every slot runs `cores` and answers a healthy, authenticated probe.
struct Fake {
    cores: Vec<String>,
    pulled: Mutex<Vec<String>>,
}

fn running(cores: &[&str]) -> Fake {
    Fake {
        cores: cores.iter().map(|c| (*c).to_owned()).collect(),
        pulled: Mutex::default(),
    }
}

#[async_trait::async_trait]
impl Slots for Fake {
    async fn core_hashes(&self, _vm: &Value) -> Result<Vec<String>, String> {
        Ok(self.cores.clone())
    }

    async fn health(&self, _vm: &Value) -> Value {
        json!({ "status": 200, "ok": true, "healthy": true, "internalTokenAuthenticated": true,
            "runtime_variant": "crag-v2", "license_valid": true })
    }
}

#[async_trait::async_trait]
impl ArchPull for Fake {
    async fn pull(&self, arch: &str, _tag: &str, _latest: bool) -> Value {
        self.pulled.lock().push(arch.to_owned());
        json!({ "ok": false, "code": "crag_v2_asset_missing" })
    }
}

fn cli(fixture: &Fixture, words: &[&str]) -> Cli {
    let mut args = vec![fixture.0.to_string_lossy().into_owned()];
    args.extend(words.iter().map(|w| (*w).to_owned()));
    parse(&args, &SlotEnv::empty())
}

async fn run_update(
    fixture: &Fixture,
    env: &SlotEnv,
    words: &[&str],
    fake: &Fake,
) -> Result<Value, String> {
    update(&cli(fixture, words), env, fake, fake).await
}

fn targets(panel: &Panel) -> Vec<String> {
    panel
        .calls
        .lock()
        .iter()
        .filter(|(path, _)| path == "crag-update")
        .flat_map(|(_, body)| body["targets"].as_array().unwrap().clone())
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

fn item<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .unwrap()
}

#[test]
fn the_arguments_of_the_old_scripts_are_accepted() {
    let env = SlotEnv::empty();
    let words = |list: &[&str]| {
        let cli = parse(
            &list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            &env,
        );
        (cli.root.to_string_lossy().into_owned(), cli.tag, cli.latest)
    };
    let owned = |root: &str, tag: &str, latest| (root.to_owned(), tag.to_owned(), latest);
    assert_eq!(words(&[]), owned("/opt/vm2api", "", false));
    // install.sh passes an empty word when no version was asked for.
    assert_eq!(words(&["/opt/vm2api", ""]), owned("/opt/vm2api", "", false));
    assert_eq!(
        words(&["--latest", "/srv/x", "v5.0.0"]),
        owned("/srv/x", "v5.0.0", true)
    );
}

#[test]
fn every_environment_key_the_command_reads_is_captured() {
    let source = include_str!("../update_crag.rs");
    let captured: Vec<&str> = ENV_KEYS
        .iter()
        .chain(vm2_slot::env::SLOT_ENV_KEYS)
        .copied()
        .collect();
    for reader in ["env.trimmed(\"", "millis(env, \"", "get_or_empty(\""] {
        for tail in source.split(reader).skip(1) {
            let key = tail.split('"').next().unwrap();
            assert!(captured.contains(&key), "{key} is read but not captured");
        }
    }
}

#[tokio::test]
async fn crag_slots_install_and_dormant_copies_follow() {
    let fixture = Fixture::new(&[
        crag("vm-live", "running"),
        crag("vm-stop", "stopped"),
        wrap("vm-cache"),
        wrap("vm-bare"),
        json!({ "id": "vm-codex", "platform": "openai", "status": "running" }),
    ]);
    for id in ["vm-live", "vm-stop", "vm-cache"] {
        fixture.install(id, "5.0.2");
    }
    let (panel, env) = serve(&fixture).await;
    let report = run_update(&fixture, &env, &[], &running(&[CORE]))
        .await
        .unwrap();

    assert_eq!(report["ok"], true);
    assert_eq!(report["cached"], true);
    assert_eq!(report["release"]["payload_tag"], TAG);
    assert_eq!(targets(&panel), ["vm-live", "vm-stop"]);
    let body = panel.calls.lock()[0].1.clone();
    assert_eq!(body["background"], true);
    assert_eq!(body["targets"][0]["payload_tag"], TAG);
    assert_eq!(item(&report, "vm-cache")["action"], "cache");
    assert_eq!(fixture.version("vm-cache"), "5.0.3");
    assert_eq!(item(&report, "vm-bare")["action"], "skip");
    assert_eq!(item(&report, "vm-codex")["action"], "skip");
    assert_eq!(item(&report, "vm-live")["running_core_sha256"], CORE);
    assert!(!fixture.installed("vm-bare").exists());
    assert!(!fixture.locked());

    // Everything current: nothing is submitted again.
    panel.calls.lock().clear();
    run_update(&fixture, &env, &[], &running(&[CORE]))
        .await
        .unwrap();
    assert!(panel.calls.lock().is_empty());
}

#[tokio::test]
async fn newer_slots_are_kept_unless_a_version_is_asked_for() {
    let fixture = Fixture::new(&[crag("vm-new", "running"), wrap("vm-cache")]);
    fixture.install("vm-new", "5.0.10");
    fixture.install("vm-cache", "5.0.10");
    let (panel, env) = serve(&fixture).await;
    let report = run_update(&fixture, &env, &[], &running(&[]))
        .await
        .unwrap();
    assert!(panel.calls.lock().is_empty());
    for id in ["vm-new", "vm-cache"] {
        assert_eq!(item(&report, id)["reason"], "newer_version");
        assert_eq!(fixture.version(id), "5.0.10");
    }

    run_update(&fixture, &env, &["v5.0.3"], &running(&[]))
        .await
        .unwrap();
    assert_eq!(targets(&panel), ["vm-new"]);
    assert_eq!(fixture.version("vm-cache"), "5.0.3");
}

#[tokio::test]
async fn a_busy_slot_is_deferred_and_a_refused_one_fails_the_update() {
    let fixture = Fixture::new(&[crag("vm-busy", "running"), crag("vm-idle", "stopped")]);
    let (panel, env) = serve(&fixture).await;
    panel.replies.lock().insert(
        "vm-busy".into(),
        json!({ "id": "vm-busy", "ok": false, "code": "crag_slot_not_idle" }),
    );
    let report = run_update(&fixture, &env, &[], &running(&[CORE]))
        .await
        .unwrap();
    assert_eq!(report["partial"], true);
    assert_eq!(report["deferred"], json!(["vm-busy"]));
    assert_eq!(item(&report, "vm-busy")["deferred"], true);
    assert_eq!(item(&report, "vm-idle")["ok"], true);

    panel.replies.lock().insert(
        "vm-busy".into(),
        json!({ "id": "vm-busy", "ok": false, "code": "node_not_ready" }),
    );
    let error = run_update(&fixture, &env, &[], &running(&[CORE]))
        .await
        .unwrap_err();
    assert_eq!(error, "crag_install_failed:vm-busy:node_not_ready");
    assert!(!fixture.locked());
}

#[tokio::test]
async fn an_error_slot_is_deferred_until_it_recovers() {
    let fixture = Fixture::new(&[crag("vm-error", "error"), crag("vm-live", "running")]);
    fixture.install("vm-error", "5.0.2");
    let (panel, env) = serve(&fixture).await;
    panel.replies.lock().insert(
        "vm-error".into(),
        json!({ "id": "vm-error", "ok": true, "skipped": true, "code": "slot_stopped_preserved" }),
    );
    let fake = running(&[CORE]);
    let report = run_update(&fixture, &env, &[], &fake).await.unwrap();
    assert_eq!(targets(&panel), ["vm-live"]);
    assert_eq!(fixture.version("vm-live"), "5.0.3");
    assert_eq!(fixture.version("vm-error"), "5.0.2");
    assert_eq!(report["ok"], true);
    assert_eq!(report["partial"], true);
    assert_eq!(report["deferred"], json!(["vm-error"]));
    let row = item(&report, "vm-error");
    assert_eq!(row["status"], "error");
    assert_eq!(row["ok"], false);
    assert_eq!(row["deferred"], true);
    assert_eq!(row["reason"], "slot_status_unsupported");

    fixture.record(&crag("vm-error", "stopped"));
    panel.replies.lock().clear();
    panel.calls.lock().clear();
    run_update(&fixture, &env, &[], &fake).await.unwrap();
    assert_eq!(targets(&panel), ["vm-error"]);
    assert_eq!(fixture.version("vm-error"), "5.0.3");
}

#[tokio::test]
async fn a_wrong_payload_tag_still_fails_with_a_paused_slot() {
    let mut paused = crag("vm-paused", "paused");
    paused["runtime"] = json!({ "arch": "arm64" });
    paused["node_id"] = json!("node-one");
    let fixture = Fixture::new(&[paused, crag("vm-live", "running")]);
    let (panel, env) = serve(&fixture).await;
    panel.replies.lock().insert(
        "vm-live".into(),
        json!({ "id": "vm-live", "ok": true, "payload_tag": "payload-2026.12.01-crag-5.0.0" }),
    );
    let fake = running(&[CORE]);
    let error = run_update(&fixture, &env, &[], &fake).await.unwrap_err();
    assert_eq!(error, "crag_install_failed:vm-live:crag_payload_changed");
    assert!(fake.pulled.lock().is_empty());
    assert_eq!(targets(&panel), ["vm-live"]);
}

#[tokio::test]
async fn running_cores_are_compared_with_the_installed_tree() {
    let fixture = Fixture::new(&[crag("vm-live", "running")]);
    fixture.install("vm-live", "5.0.3");
    let (panel, env) = serve(&fixture).await;
    let stale = "0".repeat(64);
    // A matching tree cannot hide an old core: it is installed again and then fails.
    let error = run_update(&fixture, &env, &[], &running(&[&stale]))
        .await
        .unwrap_err();
    assert_eq!(error, "crag_running_core_mismatch:vm-live");
    assert_eq!(targets(&panel), ["vm-live"]);

    // Cores spawn lazily: none yet is pending.
    let report = run_update(&fixture, &env, &[], &running(&[]))
        .await
        .unwrap();
    assert_eq!(item(&report, "vm-live")["core_pending"], true);
}

#[tokio::test]
async fn a_slot_of_another_architecture_needs_its_own_package() {
    let mut arm = crag("vm-arm", "stopped");
    arm["runtime"] = json!({ "arch": "arm64" });
    let fixture = Fixture::new(&[arm]);
    let (panel, env) = serve(&fixture).await;
    let fake = running(&[]);
    let error = run_update(&fixture, &env, &[], &fake).await.unwrap_err();
    assert_eq!(error, "crag_v2_asset_missing");
    assert_eq!(*fake.pulled.lock(), ["arm64"]);
    assert!(panel.calls.lock().is_empty());
}

#[tokio::test]
async fn a_cluster_slot_is_attested_by_the_install_and_never_probed() {
    let mut remote = crag("vm-node", "running");
    remote["node_id"] = json!("node-one");
    let fixture = Fixture::new(&[remote]);
    let (panel, env) = serve(&fixture).await;
    // A probe would report a foreign core and fail the update.
    let report = run_update(&fixture, &env, &[], &running(&[&"0".repeat(64)]))
        .await
        .unwrap();
    assert_eq!(targets(&panel), ["vm-node"]);
    let node = item(&report, "vm-node");
    assert_eq!(node["verified_by"], "panel_install");
    assert_eq!(node["node_id"], "node-one");
    assert!(node.get("running_core_sha256").is_none());
}

#[tokio::test]
async fn an_unpinned_or_latest_request_downloads_through_the_panel() {
    let fixture = Fixture::new(&[]);
    let (panel, env) = serve(&fixture).await;
    let report = run_update(&fixture, &env, &["--latest"], &running(&[]))
        .await
        .unwrap();
    assert!(report.get("cached").is_none());
    assert_eq!(
        panel.calls.lock()[0].1,
        json!({ "kernel": "crag", "tag": "", "latest": true })
    );
}

#[tokio::test]
async fn another_update_keeps_its_lock_and_a_missing_key_changes_nothing() {
    let fixture = Fixture::new(&[crag("vm-stop", "stopped")]);
    let (panel, env) = serve(&fixture).await;
    let lock = fixture.0.join("share/crag/kernels/v2/.update-lock");
    fs::create_dir_all(&lock).unwrap();
    let error = run_update(&fixture, &env, &[], &running(&[]))
        .await
        .unwrap_err();
    assert!(error.contains(".update-lock"), "{error}");
    assert!(fixture.locked());

    let keyless = SlotEnv::empty();
    let error = run_update(&fixture, &keyless, &[], &running(&[]))
        .await
        .unwrap_err();
    assert!(error.starts_with("panel_api_key_missing"), "{error}");
    assert!(panel.calls.lock().is_empty());
}

#[test]
fn core_probe_output_must_be_hash_lines() {
    let line = format!("{CORE}  /proc/42/exe\n");
    assert_eq!(core_hash_lines(&line).unwrap(), [CORE]);
    assert_eq!(core_hash_lines("").unwrap(), Vec::<String>::new());
    assert!(core_hash_lines("sha256sum: /proc/42/exe: Permission denied").is_err());
}
