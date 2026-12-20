use super::*;
use serde_json::{Value, json};
use std::process::{Child, Command, Stdio};

struct Scheduler {
    process: Child,
    socket: std::path::PathBuf,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        let _ = self.process.kill();
        self.process.wait().unwrap();
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Scheduler {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let socket = std::env::temp_dir().join(format!("seats-{}-{id}.sock", std::process::id()));
        let process = Command::new(env!("CARGO_BIN_EXE_kin-scheduler"))
            .arg("--socket")
            .arg(&socket)
            .args([
                "--token",
                TEST_TOKEN,
                "--lease-ttl-ms",
                "24000",
                "--reap-interval-ms",
                "100",
            ])
            .env("TOKIO_WORKER_THREADS", "2")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Self { process, socket };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !daemon.socket.exists() {
                assert!(daemon.process.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scheduler socket readiness");
        daemon
    }

    async fn request(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let stream = tokio::net::UnixStream::connect(&self.socket).await.unwrap();
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
        let driver = tokio::spawn(connection);
        let request = Request::builder()
            .method(if path == "live" {
                Method::GET
            } else {
                Method::POST
            })
            .uri(format!("/internal/v1/{path}"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(INTERNAL_TOKEN_HEADER, TEST_TOKEN)
            .body(http_body_util::Full::new(bytes::Bytes::from(
                body.to_string(),
            )))
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        drop(sender);
        driver.await.unwrap().unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn call(&self, path: &str, body: Value) -> Value {
        let (status, result) = self.request(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {result}");
        result
    }

    async fn bootstrap(&self, snapshot: &ConfigSnapshot, bindings: Value) {
        let version = snapshot.config_version;
        let result = self
            .call(
                "bootstrap",
                json!({
                    "controller_epoch": format!("ep-{version}"), "role": "leader",
                    "config_version": version, "config_snapshot": snapshot,
                    "active_sticky_bindings": bindings,
                }),
            )
            .await;
        assert_eq!(result["bootstrapped"], true);
    }

    async fn sync(&self, snapshot: &ConfigSnapshot) {
        let result = self
            .call(
                "config/sync",
                json!({
                    "config_version": snapshot.config_version, "config_snapshot": snapshot,
                }),
            )
            .await;
        assert_eq!(result["applied"], true);
    }

    async fn parent(&self, codex: bool, pool: &str) -> Value {
        let req = acquire(codex, pool, false);
        let lease = self.call("schedule/acquire", json!(req)).await;
        let id = &lease["lease_id"];
        let result = self.call("schedule/commit", json!({"lease_id":id})).await;
        assert_eq!(result["committed"], true);
        id.clone()
    }

    async fn release(&self, id: Value) {
        let result = self
            .call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
            .await;
        assert_eq!(result["released"], true);
    }

    async fn live(&self) -> LiveSnapshotResponse {
        serde_json::from_value(self.call("live", Value::Null).await).unwrap()
    }

    async fn idle_parent(&self, codex: bool, snapshot: &ConfigSnapshot) -> Value {
        self.bootstrap(snapshot, json!([])).await;
        self.release(self.parent(codex, "p").await).await;
        assert_eq!(counts(&self.live().await.nodes[0]), [0, 1, 0, 0]);
        let batch = self.call("persistence/drain", json!({})).await;
        self.call(
            "persistence/drain",
            json!({"ack_batch_id":batch["batch_id"], "ack_only":true}),
        )
        .await;
        assert_eq!(batch["sticky_upserts"].as_array().unwrap().len(), 1);
        batch["sticky_upserts"].clone()
    }
}

fn counts(node: &LiveNodeSnapshot) -> [u32; 4] {
    [
        node.online_sessions.unwrap(),
        node.held_sessions.unwrap(),
        node.sessions.iter().map(|s| s.subagents_running).sum(),
        node.sessions.iter().map(|s| s.subagents_queued).sum(),
    ]
}

fn snapshot(codex: bool, size: usize) -> ConfigSnapshot {
    let mut snap = sample_snapshot(size, 8);
    let pool = &mut snap.pools[0];
    pool.id = "p".into();
    pool.session_sticky_enabled = true;
    pool.session_ttl_seconds = 60;
    pool.unbound_idle_first_window_seconds = 30;
    for (index, (node, member)) in snap.nodes.iter_mut().zip(&mut pool.members).enumerate() {
        node.capacity.max_sessions = 3;
        node.capacity.max_primary_sessions = Some(3);
        node.capacity.max_subagents_per_session = Some(0);
        if codex {
            node.node_type = NodeType::CodexVm;
            node.provider = Provider::Openai;
            node.protocol = Some("openai".into());
            pool.provider_scope = ProviderScope::Openai;
        }
        let kind = if codex { "codex_vm" } else { "claude_vm" };
        node.node_id = ["A", "B"][index].into();
        node.node_key = format!("{kind}:{}", node.node_id).into();
        member.node_id = node.node_id.clone();
        member.node_key = node.node_key.clone();
        member.node_type = node.node_type;
    }
    snap
}

fn acquire(codex: bool, pool: &str, child: bool) -> AcquireRequest {
    let parent = if codex {
        "P"
    } else {
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
    };
    let mut req = make_acquire(&format!("{pool}-{child}"), parent, None);
    req.controller_epoch = "ep-1".into();
    req.origin_pool_id = pool.into();
    req.api_key_scope.api_key_id = "A".into();
    req.api_key_scope.allowed_pool_ids = vec!["p".into(), "q".into()];
    req.api_key_scope.default_pool_id = Some(pool.into());
    req.no_queue = true;
    req.model = "claude-sonnet-4-6".into();
    req.session_id_source = Some("explicit".into());
    if codex {
        req.model = "gpt-5.4".into();
        req.model_family = ModelFamily::Openai;
        req.protocol = "openai".into();
    }
    if child {
        req.parent_session_id = Some(parent.into());
        req.session_id = "C".into();
        if !codex {
            req.session_id = "b1927721-6a8d-4f8c-aab6-dde718785598".into();
            req.raw_session_id = Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into());
            req.session_id_source = Some("subagent".into());
        }
    }
    req
}

#[tokio::test]
async fn zero_window_drain_revokes_idle_start_on_cold_start_and_sync() {
    let mut corrections = Vec::new();
    for codex in [false, true] {
        let mut snap = snapshot(codex, 1);
        let hot = Scheduler::start().await;
        let rows = hot.idle_parent(codex, &snap).await;
        let cold = Scheduler::start().await;
        snap.config_version = 2;
        snap.pools[0].unbound_idle_first_window_seconds = 0;
        cold.bootstrap(&snap, rows).await;
        hot.sync(&snap).await;
        snap.config_version = 3;
        snap.pools[0].unbound_idle_first_window_seconds = 30;
        for daemon in [&cold, &hot] {
            assert_eq!(counts(&daemon.live().await.nodes[0]), [0; 4]);
            let batch = daemon.call("persistence/drain", json!({})).await;
            assert_eq!(batch["sticky_upserts"].as_array().unwrap().len(), 1);
            let row: StickyBindingDto =
                serde_json::from_value(batch["sticky_upserts"][0].clone()).unwrap();
            corrections.push((row.idle_since_ms, row.held_until_ms));
            daemon.sync(&snap).await;
            assert_eq!(counts(&daemon.live().await.nodes[0]), [0; 4]);
        }
    }
    assert_eq!(corrections, [(Some(0), None); 4]);
}

#[tokio::test]
async fn repeated_bootstrap_matches_cold_start_and_sync() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for (window, restore) in [(0, true), (0, false), (1, true)] {
            let mut snap = snapshot(codex, 1);
            let repeated = Scheduler::start().await;
            let cold = Scheduler::start().await;
            let hot = Scheduler::start().await;
            let bindings = repeated.idle_parent(codex, &snap).await;
            hot.idle_parent(codex, &snap).await;
            snap.config_version = 2;
            snap.pools[0].unbound_idle_first_window_seconds = window;
            let rows = if restore { bindings } else { json!([]) };
            repeated.bootstrap(&snap, rows.clone()).await;
            cold.bootstrap(&snap, rows).await;
            hot.sync(&snap).await;
            tokio::time::sleep(Duration::from_millis(if window == 0 { 300 } else { 1350 })).await;
            for (path, daemon) in [("cold", &cold), ("sync", &hot), ("repeated", &repeated)] {
                let before = counts(&daemon.live().await.nodes[0]);
                let mut child = acquire(codex, "p", true);
                if path != "sync" {
                    child.controller_epoch = "ep-2".into();
                }
                let (status, _) = daemon.request("schedule/acquire", json!(child)).await;
                let after = counts(&daemon.live().await.nodes[0]);
                if (before, status, after) != ([0; 4], StatusCode::OK, [1, 0, 0, 0]) {
                    failures.push((path, codex, window, restore, before, status, after));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}
