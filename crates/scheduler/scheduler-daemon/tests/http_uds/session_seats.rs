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
        let _ = std::fs::remove_file(self.socket.with_extension("cap"));
    }
}

impl Scheduler {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let socket = std::env::temp_dir().join(format!("seats-{}-{id}.sock", std::process::id()));
        let capability = socket.with_extension("cap");
        let process = Command::new(env!("CARGO_BIN_EXE_kin-scheduler"))
            .arg("--socket")
            .arg(&socket)
            .arg("--cap-file")
            .arg(&capability)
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
            // bind creates the socket path before listen. The daemon publishes
            // its capability file only after the listener is ready.
            while !capability.try_exists().unwrap() {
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
            .method(match path {
                "live" | "health" => Method::GET,
                "sticky" => Method::DELETE,
                _ => Method::POST,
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
        self.commit(acquire(codex, pool, false)).await
    }

    async fn commit(&self, req: AcquireRequest) -> Value {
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

    async fn wait_for_empty_seat(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let actual = counts(&self.live().await.nodes[0]);
            if actual == [0; 4] {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "seat still occupied: {actual:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn idle_parent(&self, codex: bool, snapshot: &ConfigSnapshot) -> Value {
        self.bootstrap(snapshot, json!([])).await;
        self.release(self.parent(codex, "p").await).await;
        assert_eq!(counts(&self.live().await.nodes[0]), [0, 1, 0, 0]);
        self.drain_binding().await
    }

    async fn drain_binding(&self) -> Value {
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
async fn intermediate_renewal_follows_commit_across_sticky_changes() {
    let mut cases = Vec::new();
    for codex in [false, true] {
        for (initial, final_sticky) in [(false, true), (true, true), (false, false), (true, false)]
        {
            for limit in [0, 2] {
                let daemon = Scheduler::start().await;
                let mut snap = snapshot(codex, 1);
                snap.pools[0].session_sticky_enabled = initial;
                snap.nodes[0].capacity.max_subagents_per_session = Some(2);
                daemon.bootstrap(&snap, json!([])).await;
                let parent = daemon.parent(codex, "p").await;
                let child = daemon.commit(acquire(codex, "p", true)).await;
                cases.push((daemon, codex, initial, final_sticky, limit, parent, child));
            }
        }
    }
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(15_250)).await;
        for (daemon, .., parent, child) in &cases {
            let response = daemon
                .call(
                    "schedule/heartbeat",
                    json!({
                        "controller_epoch":"ep-1", "lease_ids":[parent, child]
                    }),
                )
                .await;
            assert_eq!(response["renewed"], 2);
        }
    }
    let mut failures = Vec::new();
    for (daemon, codex, initial, final_sticky, limit, _, child) in cases {
        let mut snap = snapshot(codex, 1);
        snap.config_version = 2;
        snap.pools[0].session_sticky_enabled = final_sticky;
        snap.nodes[0].capacity.max_subagents_per_session = Some(limit);
        daemon.sync(&snap).await;
        assert_eq!(counts(&daemon.live().await.nodes[0]), [1, 0, 1, 0]);
        daemon.release(child).await;
        assert_eq!(counts(&daemon.live().await.nodes[0]), [1, 0, 0, 0]);
        let mut grandchild = acquire(codex, "p", true);
        grandchild.request_id = "grandchild".into();
        grandchild.parent_session_id = Some(
            grandchild
                .raw_session_id
                .take()
                .unwrap_or(grandchild.session_id),
        );
        grandchild.session_id = if codex {
            "G"
        } else {
            "beeb8f8e-dfc8-4517-924d-5bb195b8a6dc"
        }
        .into();
        if !codex {
            grandchild.raw_session_id = Some("cccccccc-cccc-4ccc-8ccc-cccccccccccc".into());
        }
        let (status, _) = daemon.request("schedule/acquire", json!(grandchild)).await;
        let after = counts(&daemon.live().await.nodes[0]);
        let expected = if limit == 0 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        if (status, after) != (expected, [1, 0, u32::from(limit > 0), 0]) {
            failures.push((codex, initial, final_sticky, limit, status, after));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn joint_wait_survives_removal_of_either_pool() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for sticky in [false, true] {
            for (entry, fallback) in [("q", "p"), ("p", "q")] {
                let daemon = Scheduler::start().await;
                let mut snap = snapshot(codex, 2);
                for node in &mut snap.nodes {
                    node.capacity.max_concurrency = 1;
                    node.capacity.max_subagents_per_session = Some(3);
                }
                let p = &mut snap.pools[0];
                p.session_sticky_enabled = sticky;
                p.queue_max = 8;
                p.queue_wait_ms = 3000;
                let mut q = p.clone();
                q.id = "q".into();
                q.members.remove(0);
                p.members.pop();
                snap.pools.push(q);
                let origin = snap.pools.iter_mut().find(|pool| pool.id == entry).unwrap();
                origin.fallback_pool_id = Some(fallback.into());
                daemon.bootstrap(&snap, json!([])).await;
                let first = daemon.parent(codex, entry).await;
                let second = daemon.parent(codex, fallback).await;
                let b = if entry == "q" { first } else { second };
                let mut child = acquire(codex, entry, true);
                child.no_queue = false;
                let mut pending = std::pin::pin!(daemon.call("schedule/acquire", json!(child)));
                for removed in [false, true] {
                    if removed {
                        snap.config_version = 2;
                        snap.pools.remove(0);
                        snap.nodes.remove(0);
                        snap.pools[0].fallback_pool_id = None;
                        daemon.sync(&snap).await;
                    }
                    tokio::select! {
                        result = &mut pending => panic!("early admission: {result:?}"),
                        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                    }
                    let live = daemon.live().await;
                    assert_eq!(live.pools.len(), snap.pools.len());
                    assert!(live.pools.iter().all(|pool| pool.queue_depth == 1));
                    let actual: Vec<_> = live.nodes.iter().map(counts).collect();
                    if !removed {
                        assert_eq!(actual, [[1, 0, 0, 1], [1, 0, 0, 0]]);
                    } else if actual != [[1, 0, 0, 1]] {
                        failures.push((codex, sticky, entry, actual));
                    }
                }
                daemon.release(b).await;
                let lease = pending.await;
                assert_eq!(lease["selected_node"]["node_id"], "B");
                let live = daemon.live().await;
                assert_eq!(live.pools[0].queue_depth, 0);
                assert_eq!(live.nodes[0].in_flight, 1);
                assert_eq!(counts(&live.nodes[0]), [1, 0, u32::from(sticky), 0]);
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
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
async fn membership_and_repin_match_cold_start_and_sync() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for (remove_a, repin) in [(false, false), (true, false), (false, true)] {
            let repeated = Scheduler::start().await;
            let hot = Scheduler::start().await;
            let cold = Scheduler::start().await;
            let first = snapshot(codex, 1);
            repeated.idle_parent(codex, &first).await;
            let mut snap = snapshot(codex, 2);
            let rows = if repin {
                // config/sync has no bindings. Seed the control daemon on B
                // before widening its membership to A+B.
                let mut b = snap.clone();
                b.pools[0].members.remove(0);
                b.nodes.remove(0);
                hot.idle_parent(codex, &b).await
            } else {
                hot.idle_parent(codex, &first).await;
                snap.pools[0].members.remove(0);
                if remove_a {
                    snap.nodes.remove(0);
                }
                json!([])
            };
            snap.config_version = 2;
            repeated.bootstrap(&snap, rows.clone()).await;
            cold.bootstrap(&snap, rows).await;
            hot.sync(&snap).await;
            for (path, daemon) in [("cold", &cold), ("sync", &hot), ("repeated", &repeated)] {
                let mut child = acquire(codex, "p", true);
                if path != "sync" {
                    child.controller_epoch = "ep-2".into();
                }
                let before: Vec<_> = daemon.live().await.nodes.iter().map(counts).collect();
                let (status, _) = daemon.request("schedule/acquire", json!(child)).await;
                let after: Vec<_> = daemon.live().await.nodes.iter().map(counts).collect();
                let mut idle = vec![[0; 4]; snap.nodes.len()];
                let mut admitted = idle.clone();
                let b = snap.nodes.len() - 1;
                let expected = if repin {
                    idle[b] = [0, 1, 0, 0];
                    admitted[b] = idle[b];
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    admitted[b] = [1, 0, 0, 0];
                    StatusCode::OK
                };
                if before != idle || status != expected || after != admitted {
                    failures.push((path, codex, remove_a, repin, before, status, after));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn corrected_binding_bounds_repeated_bootstrap_like_cold_start_and_sync() {
    let mut failures = Vec::new();
    let mut revived = Vec::new();
    for codex in [false, true] {
        for window in [0, 1] {
            let repeated = Scheduler::start().await;
            let hot = Scheduler::start().await;
            let cold = Scheduler::start().await;
            let mut snap = snapshot(codex, 1);
            let rows = repeated.idle_parent(codex, &snap).await;
            hot.bootstrap(&snap, rows.clone()).await;
            snap.config_version = 2;
            snap.pools[0].unbound_idle_first_window_seconds = window;
            hot.sync(&snap).await;
            let correction = hot.drain_binding().await;
            let row: StickyBindingDto = serde_json::from_value(correction[0].clone()).unwrap();
            if window == 0 {
                assert_eq!((row.idle_since_ms, row.held_until_ms), (Some(0), None));
            } else {
                assert_eq!(row.held_until_ms, Some(row.idle_since_ms.unwrap() + 1000));
            }
            snap.pools[0].unbound_idle_first_window_seconds = 30;
            repeated.bootstrap(&snap, correction.clone()).await;
            cold.bootstrap(&snap, correction).await;
            snap.config_version = 3;
            hot.sync(&snap).await;
            for (path, daemon) in [("cold", &cold), ("sync", &hot), ("repeated", &repeated)] {
                daemon.wait_for_empty_seat().await;
                let before = counts(&daemon.live().await.nodes[0]);
                let mut child = acquire(codex, "p", true);
                if path != "sync" {
                    child.controller_epoch = "ep-2".into();
                }
                let (status, _) = daemon.request("schedule/acquire", json!(child)).await;
                let after = counts(&daemon.live().await.nodes[0]);
                if (before, status, after) != ([0; 4], StatusCode::OK, [1, 0, 0, 0]) {
                    failures.push((path, codex, window, before, status, after));
                }
            }
            // A later controller may still have the original, longer row.
            snap.config_version = 4;
            repeated.bootstrap(&snap, rows).await;
            let after = counts(&repeated.live().await.nodes[0]);
            if after != [0; 4] {
                revived.push((codex, window, after));
            }
        }
    }
    assert!(
        failures.is_empty() && revived.is_empty(),
        "{failures:?} {revived:?}"
    );
}

fn direct_request(codex: bool, id: &str, parent: bool) -> AcquireRequest {
    let mut req = acquire(codex, "p", false);
    req.request_id = id.into();
    req.session_id = if parent { "P" } else { "C" }.into();
    req.parent_session_id = (!parent).then(|| "P".into());
    req
}

fn on_vm(codex: bool, id: &str, caller: &str, excluded: &str) -> AcquireRequest {
    let mut req = direct_request(codex, id, true);
    req.api_key_scope.api_key_id = caller.into();
    let kind = if codex { "codex_vm" } else { "claude_vm" };
    req.exclude_nodes = vec![format!("{kind}:{excluded}").into()];
    req
}

async fn restored_on_b(codex: bool, caller: &str, rows: Value, resets: Value) -> bool {
    let cold = Scheduler::start().await;
    let snap = snapshot(codex, 2);
    cold.call(
        "bootstrap",
        json!({
            "controller_epoch":"ep-1","role":"leader","config_version":1,"config_snapshot":snap,
            "active_sticky_bindings":rows,"sticky_reset_watermarks":resets
        }),
    )
    .await;
    let mut child = on_vm(codex, "child", caller, "A");
    child.session_id = "C".into();
    child.parent_session_id = Some("P".into());
    let before = cold.live().await;
    let (status, _) = cold.request("schedule/acquire", json!(child)).await;
    let after = cold.live().await;
    status == StatusCode::SERVICE_UNAVAILABLE
        && [&before, &after]
            .iter()
            .all(|live| counts(&live.nodes[0]) == [0; 4] && counts(&live.nodes[1]) == [0, 1, 0, 0])
}

#[tokio::test]
async fn expired_repin_advances_after_daemon_reap() {
    let mut engines = Vec::new();
    for codex in [false, true] {
        let daemon = Scheduler::start().await;
        daemon.bootstrap(&snapshot(codex, 2), json!([])).await;
        for (exclude, generation) in [("B", 1), ("A", 2)] {
            let id = daemon.commit(on_vm(codex, exclude, "A", exclude)).await;
            daemon.release(id).await;
            assert_eq!(daemon.drain_binding().await[0]["generation"], generation);
        }
        engines.push((daemon, codex));
    }
    // Both upserts were ACKed. The next dirty delta is the TTL reaper's deletion.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(70);
    for (daemon, codex) in engines {
        loop {
            let health = daemon.call("health", Value::Null).await;
            if health["dirty_deltas"].as_u64().unwrap() > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "reap timeout: {health}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let id = daemon.commit(on_vm(codex, "third", "A", "A")).await;
        daemon.release(id).await;
        let rows = daemon.drain_binding().await;
        assert_eq!(rows[0]["generation"], 3);
        assert!(restored_on_b(codex, "A", rows, json!([])).await);
    }
}

async fn child_admission(
    daemon: &Scheduler,
    codex: bool,
    epoch: &str,
) -> ([u32; 4], StatusCode, [u32; 4]) {
    let before = counts(&daemon.live().await.nodes[0]);
    let mut child = direct_request(codex, "child", false);
    child.controller_epoch = epoch.into();
    let (status, _) = daemon.request("schedule/acquire", json!(child)).await;
    (before, status, counts(&daemon.live().await.nodes[0]))
}

#[tokio::test]
async fn peer_survives_scoped_reset_on_daemon_restore() {
    for codex in [false, true] {
        for fault in [false, true] {
            let daemon = Scheduler::start().await;
            let snap = snapshot(codex, 2);
            daemon.bootstrap(&snap, json!([])).await;
            for (caller, exclude) in [("A", "B"), ("B", "A")] {
                let id = daemon.commit(on_vm(codex, caller, caller, exclude)).await;
                daemon.release(id).await;
            }
            let batch = daemon.call("persistence/drain", json!({})).await;
            let peer = batch["sticky_upserts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["api_key_id"] == "B")
                .unwrap();
            daemon
                .call(
                    "persistence/drain",
                    json!({"ack_only":true,"ack_batch_id":batch["batch_id"]}),
                )
                .await;
            if fault {
                let lease = daemon
                    .call("schedule/acquire", json!(on_vm(codex, "fault", "A", "B")))
                    .await;
                daemon.call("schedule/release",json!({"lease_id":lease["lease_id"],"outcome":"error","http_status":529,"error_class":ErrorClass::Overloaded529})).await;
            } else {
                daemon
                    .call(
                        "sticky",
                        json!({"node_key":snap.nodes[0].node_key,"record_reset":true}),
                    )
                    .await;
            }
            let batch = daemon.call("persistence/drain", json!({})).await;
            assert_eq!(batch["sticky_deletes"][0]["api_key_id"], "A");
            assert!(
                restored_on_b(
                    codex,
                    "B",
                    json!([peer]),
                    batch["sticky_reset_watermarks"].clone()
                )
                .await
            );
        }
    }
}

#[tokio::test]
async fn recreated_parent_beats_a_future_dated_revocation_on_bootstrap() {
    for codex in [false, true] {
        for moving in [true, false] {
            let daemon = Scheduler::start().await;
            let mut snap = snapshot(codex, 1);
            daemon.bootstrap(&snap, json!([])).await;
            for id in ["first", "second"] {
                let lease = daemon.commit(direct_request(codex, id, true)).await;
                daemon.release(lease).await;
                if id == "first" {
                    daemon.drain_binding().await;
                }
            }
            snap.config_version = 2;
            snap.pools[0].unbound_idle_first_window_seconds = 0;
            daemon.sync(&snap).await;
            let mut revoked = daemon.drain_binding().await;
            assert_eq!(revoked[0]["idle_since_ms"], 0);
            // The daemon uses SystemClock. Replay the same skew as ManualClock
            // by dating the old controller's activity relative to the new row.
            let size = if moving { 2 } else { 1 };
            let mut next = snapshot(codex, size);
            next.config_version = 3;
            if moving {
                next.pools[0].members.remove(0);
            } else {
                daemon.call("sticky", json!({"session_id":"P"})).await;
            }
            daemon.bootstrap(&next, json!([])).await;
            let mut parent = direct_request(codex, "third", true);
            parent.controller_epoch = "ep-3".into();
            let lease = daemon.commit(parent).await;
            daemon.release(lease).await;
            let fresh = daemon.drain_binding().await;
            assert_eq!(fresh[0]["generation"], 2);
            revoked[0]["last_seen_ms"] = json!(fresh[0]["last_seen_ms"].as_u64().unwrap() + 5002);
            let mut restored = snapshot(codex, size);
            restored.config_version = 4;
            daemon.bootstrap(&restored, revoked).await;
            let mut child = direct_request(codex, "child", false);
            child.controller_epoch = "ep-4".into();
            let (status, _) = daemon.request("schedule/acquire", json!(child)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            let live = daemon.live().await;
            assert_eq!(counts(&live.nodes[size - 1]), [0, 1, 0, 0]);
            if moving {
                assert_eq!(counts(&live.nodes[0]), [0; 4]);
            }
        }
    }
}

#[tokio::test]
async fn daemon_commit_after_empty_node_reset_is_restorable() {
    for codex in [false, true] {
        let daemon = Scheduler::start().await;
        let snap = snapshot(codex, 2);
        daemon.bootstrap(&snap, json!([])).await;
        let lease = daemon
            .call("schedule/acquire", json!(on_vm(codex, "first", "B", "A")))
            .await;
        let result = daemon
            .call(
                "sticky",
                json!({"node_key":snap.nodes[1].node_key,"record_reset":true}),
            )
            .await;
        assert_eq!(result["deleted"], 0);
        daemon
            .call("schedule/commit", json!({"lease_id":lease["lease_id"]}))
            .await;
        daemon.release(lease["lease_id"].clone()).await;
        let batch = daemon.call("persistence/drain", json!({})).await;
        assert!(
            restored_on_b(
                codex,
                "B",
                batch["sticky_upserts"].clone(),
                batch["sticky_reset_watermarks"].clone()
            )
            .await
        );
    }
}

#[tokio::test]
async fn cold_bootstrap_applies_reset_before_the_first_binding() {
    for codex in [false, true] {
        let source = Scheduler::start().await;
        let snap = snapshot(codex, 1);
        source.bootstrap(&snap, json!([])).await;
        let id = source.commit(direct_request(codex, "first", true)).await;
        source.release(id).await;
        let old = source.drain_binding().await;
        source
            .call("sticky", json!({"session_id":"P","record_reset":true}))
            .await;
        let batch = source.call("persistence/drain", json!({})).await;
        let cold = Scheduler::start().await;
        cold.call(
            "bootstrap",
            json!({
                "controller_epoch":"ep-1", "role":"leader", "config_version":1,
                "config_snapshot":snap, "active_sticky_bindings":old,
                "sticky_reset_watermarks":batch["sticky_reset_watermarks"]
            }),
        )
        .await;
        assert_eq!(
            child_admission(&cold, codex, "ep-1").await,
            ([0; 4], StatusCode::OK, [1, 0, 0, 0])
        );
    }
}

#[tokio::test]
async fn deleted_parent_cannot_be_restored_by_a_late_bootstrap() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for case in ["pending", "acked", "evicted", "repinned"] {
            let daemon = Scheduler::start().await;
            daemon.bootstrap(&snapshot(codex, 1), json!([])).await;
            let id = daemon.commit(direct_request(codex, "first", true)).await;
            daemon.release(id).await;
            let old = daemon.drain_binding().await;
            assert_eq!(counts(&daemon.live().await.nodes[0]), [0, 1, 0, 0]);
            let delete = matches!(case, "pending" | "acked");
            if delete {
                let result = daemon
                    .call("sticky", json!({"session_id":"P","record_reset":true}))
                    .await;
                assert_eq!(result["deleted"], 1);
            } else {
                let mut snap = snapshot(codex, 2);
                snap.config_version = 2;
                snap.pools[0].members.remove(0);
                daemon.sync(&snap).await;
            }
            assert!(
                daemon
                    .live()
                    .await
                    .nodes
                    .iter()
                    .all(|node| counts(node) == [0; 4])
            );
            let batch = daemon.call("persistence/drain", json!({})).await;
            assert_eq!(batch["sticky_deletes"].as_array().unwrap().len(), 1);
            if delete {
                assert!(
                    batch["sticky_reset_watermarks"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|wm| {
                            let family = if codex { "openai" } else { "claude" };
                            wm["scope_key"]
                                == format!("seat:{}", json!(["session", "p", family, "P", "A"]))
                                && wm["reset_generation"] == 1
                        })
                );
            }
            if case != "pending" {
                daemon
                    .call(
                        "persistence/drain",
                        json!({"ack_batch_id":batch["batch_id"],"ack_only":true}),
                    )
                    .await;
            }
            let repinned = case == "repinned";
            if repinned {
                let id = daemon.commit(direct_request(codex, "second", true)).await;
                daemon.release(id).await;
                let new = daemon.drain_binding().await;
                assert_eq!(new[0]["generation"], 2);
                assert_eq!(new[0]["node_id"], "B");
            }
            let mut restored = snapshot(codex, if repinned { 2 } else { 1 });
            restored.config_version = 3;
            daemon.bootstrap(&restored, old).await;
            let result = child_admission(&daemon, codex, "ep-3").await;
            let expected = if repinned {
                assert_eq!(counts(&daemon.live().await.nodes[1]), [0, 1, 0, 0]);
                ([0; 4], StatusCode::SERVICE_UNAVAILABLE, [0; 4])
            } else {
                ([0; 4], StatusCode::OK, [1, 0, 0, 0])
            };
            if result != expected {
                failures.push((codex, case, result));
            }
            if case == "pending" {
                let resend = daemon.call("persistence/drain", json!({})).await;
                assert_eq!(resend["sticky_deletes"], batch["sticky_deletes"]);
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn repeated_bootstrap_rejects_an_earlier_success_after_window_reopens() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for window in [0, 1] {
            let daemon = Scheduler::start().await;
            let mut snap = snapshot(codex, 1);
            daemon.bootstrap(&snap, json!([])).await;
            let first = daemon.commit(direct_request(codex, "first", true)).await;
            daemon.release(first).await;
            let old = daemon.drain_binding().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let second = daemon.commit(direct_request(codex, "second", true)).await;
            daemon.release(second).await;
            let current = daemon.drain_binding().await;
            assert!(
                current[0]["last_seen_ms"].as_u64().unwrap()
                    > old[0]["last_seen_ms"].as_u64().unwrap()
            );
            snap.config_version = 2;
            snap.pools[0].unbound_idle_first_window_seconds = window;
            daemon.sync(&snap).await;
            let corrected = daemon.drain_binding().await;
            assert_eq!(current[0]["last_seen_ms"], corrected[0]["last_seen_ms"]);
            snap.config_version = 3;
            snap.pools[0].unbound_idle_first_window_seconds = 30;
            daemon.sync(&snap).await;
            daemon.wait_for_empty_seat().await;
            assert_eq!(counts(&daemon.live().await.nodes[0]), [0; 4]);
            snap.config_version = 4;
            daemon.bootstrap(&snap, old).await;
            let outcome = child_admission(&daemon, codex, "ep-4").await;
            if outcome != ([0; 4], StatusCode::OK, [1, 0, 0, 0]) {
                failures.push((codex, window, outcome));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn bootstrap_correction_supersedes_unacked_hold_on_redrain() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for window in [0, 1] {
            let source = Scheduler::start().await;
            let editor = Scheduler::start().await;
            let mut snap = snapshot(codex, 1);
            source.bootstrap(&snap, json!([])).await;
            let parent = source.commit(direct_request(codex, "first", true)).await;
            source.release(parent).await;
            let pending = source.call("persistence/drain", json!({})).await;
            assert_eq!(pending["batch_id"], 1);
            editor
                .bootstrap(&snap, pending["sticky_upserts"].clone())
                .await;
            snap.config_version = 2;
            snap.pools[0].unbound_idle_first_window_seconds = window;
            editor.sync(&snap).await;
            let correction = editor.drain_binding().await;
            snap.config_version = 3;
            snap.pools[0].unbound_idle_first_window_seconds = 30;
            source.bootstrap(&snap, correction.clone()).await;
            source.wait_for_empty_seat().await;
            assert_eq!(counts(&source.live().await.nodes[0]), [0; 4]);
            let resend = source.call("persistence/drain", json!({})).await;
            let cold = Scheduler::start().await;
            cold.bootstrap(&snap, resend["sticky_upserts"].clone())
                .await;
            let outcome = child_admission(&cold, codex, "ep-3").await;
            // ACKing batch 1 after the correction must leave the new revision dirty.
            let late = source
                .call("persistence/drain", json!({"ack_batch_id":1}))
                .await;
            let preserved =
                late["sticky_upserts"] == correction && resend["sticky_upserts"] == correction;
            if !preserved || outcome != ([0; 4], StatusCode::OK, [1, 0, 0, 0]) {
                failures.push((codex, window, preserved, outcome));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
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
            for (path, daemon) in [("cold", &cold), ("sync", &hot), ("repeated", &repeated)] {
                daemon.wait_for_empty_seat().await;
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
