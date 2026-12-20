use super::fixtures::{TempDir, pg::TestPg};
use gateway_store::{SchedulerPersistenceStore, StoreDatabase};
use reqwest::{Client, StatusCode};
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::{AcquireRequest, CommitRequest, DrainRequest, StickyBindingDto, StickyQuery};
use serde_json::{Value, json};
use std::sync::Arc;
use std::{fs, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

fn bootstrap_seats(
    engine: &SchedulerEngine,
    codex: bool,
    version: u64,
    moving: bool,
    rows: &[StickyBindingDto],
) {
    let req = seat_topology(codex, version, moving, rows);
    assert!(
        engine
            .bootstrap(serde_json::from_value(req).unwrap())
            .bootstrapped
    );
}

fn seat_topology(codex: bool, version: u64, moving: bool, rows: &[StickyBindingDto]) -> Value {
    let kind = if codex { "codex_vm" } else { "claude_vm" };
    let provider = if codex { "openai" } else { "anthropic" };
    let mut nodes = Vec::new();
    let mut members = Vec::new();
    for id in ["A", "B"] {
        if id == "B" && (!moving || version < 3) {
            continue;
        }
        let mut node = json!({"node_key":format!("{kind}:{id}"),"node_id":id,"node_type":kind});
        if !(moving && version == 3 && id == "A") {
            members.push(node.clone());
        }
        node["provider"] = json!(provider);
        node["capacity"] = json!({"max_concurrency":8,"max_sessions":3,
            "max_primary_sessions":3,"max_subagents_per_session":0});
        nodes.push(node);
    }
    let window = if version == 2 { 0 } else { 30 };
    json!({
        "controller_epoch":"ep-1","role":"leader","config_version":version,
        "config_snapshot":{"config_version":version,"nodes":nodes,"pools":[{
            "id":"p","provider_scope":provider,"members":members,"session_sticky_enabled":true,
            "session_ttl_seconds":60,"unbound_idle_first_window_seconds":window
        }]},"active_sticky_bindings":rows
    })
}

fn seat_request(codex: bool, id: &str) -> AcquireRequest {
    let (model, family, protocol) = if codex {
        ("gpt-5.4", "openai", "openai")
    } else {
        ("claude-sonnet-4-6", "claude", "anthropic")
    };
    serde_json::from_value(json!({
        "request_id":id,"session_id":"P","session_id_source":"explicit","controller_epoch":"ep-1",
        "origin_pool_id":"p","model":model,"model_family":family,"protocol":protocol,
        "api_key_scope":{"api_key_id":"A","allowed_pool_ids":["p"]},"no_queue":true
    }))
    .unwrap()
}

async fn successful_parent(engine: &SchedulerEngine, codex: bool, id: &str) {
    let lease = engine.acquire(seat_request(codex, id)).await.unwrap();
    finish_parent(engine, lease.lease_id);
}

fn finish_parent(engine: &SchedulerEngine, lease_id: scheduler_proto::LeaseId) {
    assert!(
        engine
            .commit(CommitRequest {
                lease_id: lease_id.clone()
            })
            .committed
    );
    assert!(
        engine
            .release(
                serde_json::from_value(json!({
                    "lease_id":lease_id,"outcome":"ok"
                }))
                .unwrap()
            )
            .released
    );
}

async fn holds_parent(engine: &SchedulerEngine, codex: bool, moving: bool, id: &str) -> bool {
    probe_parent(engine, seat_request(codex, id), moving).await
}

fn seat_counts(engine: &SchedulerEngine) -> Vec<[u32; 4]> {
    engine
        .live_snapshot()
        .nodes
        .iter()
        .map(|node| {
            [
                node.online_sessions.unwrap(),
                node.held_sessions.unwrap(),
                node.sessions.iter().map(|s| s.subagents_running).sum(),
                node.sessions.iter().map(|s| s.subagents_queued).sum(),
            ]
        })
        .collect::<Vec<_>>()
}

async fn probe_parent(engine: &SchedulerEngine, mut child: AcquireRequest, moving: bool) -> bool {
    let counts = || seat_counts(engine);
    let mut expected = vec![[0; 4]; if moving { 2 } else { 1 }];
    expected[usize::from(moving)] = [0, 1, 0, 0];
    let before = counts();
    child.session_id = "C".into();
    child.parent_session_id = Some("P".into());
    let denied = engine.acquire(child).await.is_err();
    before == expected && denied && counts() == expected
}

fn pinned(codex: bool, id: &str, caller: &str, exclude: &str) -> AcquireRequest {
    let mut req = seat_request(codex, id);
    req.api_key_scope.api_key_id = caller.into();
    let kind = if codex { "codex_vm" } else { "claude_vm" };
    req.exclude_nodes.push(format!("{kind}:{exclude}").into());
    req
}

async fn restore_seats(
    store: &SchedulerPersistenceStore,
    clock: Arc<ManualClock>,
    codex: bool,
) -> SchedulerEngine {
    let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
    bootstrap_seats(&engine, codex, 4, true, &[]);
    gateway_bin::hydrate_scheduler_state_from_store(&engine, store, "seat-test")
        .await
        .unwrap();
    engine
}

async fn flush(engine: &SchedulerEngine, store: &SchedulerPersistenceStore) -> usize {
    gateway_bin::drain_and_persist_scheduler_state(engine, Some(store), "seat-test").await
}

const HELD: [u32; 4] = [0, 1, 0, 0];
const DENIED: ([u32; 4], u16, [u32; 4]) = (HELD, 503, HELD);

mod equivalence;
mod legacy_hints;
mod panel;
mod reset_filters;
mod stand_in;

fn child_of_p(mut req: AcquireRequest) -> AcquireRequest {
    req.session_id = "C".into();
    req.parent_session_id = Some("P".into());
    req
}

async fn admission_on_a(
    engine: &SchedulerEngine,
    req: AcquireRequest,
) -> ([u32; 4], u16, [u32; 4]) {
    let counts = || {
        let nodes = seat_counts(engine);
        assert!(nodes[1..].iter().all(|node| *node == [0; 4]));
        nodes[0]
    };
    let before = counts();
    let status = match engine.acquire(child_of_p(req)).await {
        Ok(_) => 200,
        Err(err) => err.http_status_code(),
    };
    (before, status, counts())
}

fn uncommitted_529(id: scheduler_proto::LeaseId) -> scheduler_proto::ReleaseRequest {
    scheduler_proto::ReleaseRequest {
        lease_id: id,
        outcome: scheduler_proto::ReleaseOutcome::Error,
        http_status: Some(529),
        error_class: Some(scheduler_proto::ErrorClass::Overloaded529),
        ..Default::default()
    }
}

#[tokio::test]
async fn switch_529_retires_only_the_faulting_pin_before_recommit() {
    for codex in [false, true] {
        for fault_on_a in [false, true] {
            let Some(pg) = TestPg::open("seat_switch").await else {
                return;
            };
            super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
            let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
            bootstrap_seats(&engine, codex, 4, true, &[]);
            let first = engine
                .acquire(pinned(codex, "first", "A", "B"))
                .await
                .unwrap();
            finish_parent(&engine, first.lease_id);
            assert_eq!(flush(&engine, &store).await, 1);
            let (fault, target) = if fault_on_a { ("A", "B") } else { ("B", "A") };
            let failed = engine
                .acquire(pinned(codex, "fault", "A", target))
                .await
                .unwrap();
            let mut next_attempt = pinned(codex, "fault", "A", fault);
            next_attempt.attempt_no = 2;
            let next = engine
                .switch(scheduler_proto::SwitchRequest {
                    release_lease_id: failed.lease_id,
                    failure: scheduler_proto::FailureReport {
                        http_status: 529,
                        error_class: scheduler_proto::ErrorClass::Overloaded529,
                        ..Default::default()
                    },
                    next_attempt,
                })
                .await
                .unwrap();
            assert_eq!((next.reset_generation, next.sticky_generation), (1, 2));
            flush(&engine, &store).await;
            let pending = restore_seats(&store, clock.clone(), codex).await;
            assert_eq!(
                seat_counts(&pending),
                [if fault_on_a { [0; 4] } else { HELD }, [0; 4]]
            );
            finish_parent(&engine, next.lease_id);
            assert!(flush(&engine, &store).await > 0);
            let cold = restore_seats(&store, clock, codex).await;
            let expected = if fault_on_a {
                [[0; 4], HELD]
            } else {
                [HELD, [0; 4]]
            };
            assert_eq!(seat_counts(&engine), expected);
            assert_eq!(seat_counts(&cold), expected);
            let settled = cold
                .acquire(pinned(codex, "settled", "A", fault))
                .await
                .unwrap();
            assert_eq!(
                (settled.reset_generation, settled.sticky_generation),
                (0, 2)
            );
            pg.cleanup().await;
        }
    }
}

#[tokio::test]
async fn uncommitted_529_only_retires_the_faulting_pin_in_pg() {
    const T: u64 = 1_800_000_000_000;
    let mut failures = Vec::new();
    for codex in [false, true] {
        for same_vm in [false, true] {
            let Some(pg) = TestPg::open("seat_fault").await else {
                return;
            };
            super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
            let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
            let clock = Arc::new(ManualClock::new(T));
            let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
            bootstrap_seats(&engine, codex, 4, true, &[]);
            let on_a = |id| pinned(codex, id, "A", "B");
            let first = engine.acquire(on_a("first")).await.unwrap();
            finish_parent(&engine, first.lease_id);
            assert_eq!(flush(&engine, &store).await, 1);
            assert_eq!(seat_counts(&engine), [HELD, [0; 4]]);
            let exclude = if same_vm { "B" } else { "A" };
            let fault = engine
                .acquire(pinned(codex, "fault", "A", exclude))
                .await
                .unwrap();
            assert!(engine.release(uncommitted_529(fault.lease_id)).released);
            assert!(flush(&engine, &store).await > 0);
            assert_eq!(engine.health().dirty_deltas, 0);
            let rows = store.load_active_sticky_bindings(T).await.unwrap();
            assert_eq!(rows.len(), usize::from(!same_vm));
            if !same_vm {
                assert_eq!((rows[0].node_id.as_str(), rows[0].generation), ("A", 1));
            }
            let cold = restore_seats(&store, clock, codex).await;
            let hot = admission_on_a(&engine, on_a("hot")).await;
            let restored = admission_on_a(&cold, on_a("cold")).await;
            let expected = if same_vm {
                ([0; 4], 200, [1, 0, 0, 0])
            } else {
                DENIED
            };
            if hot != expected || restored != expected {
                failures.push((codex, same_vm, hot, restored));
            }
            if !same_vm {
                for scheduler in [&engine, &cold] {
                    let next = scheduler.acquire(on_a("next")).await.unwrap();
                    assert_eq!((next.reset_generation, next.sticky_generation), (1, 2));
                    finish_parent(scheduler, next.lease_id);
                    let settled = scheduler.acquire(on_a("settled")).await.unwrap();
                    assert_eq!(
                        (settled.reset_generation, settled.sticky_generation),
                        (0, 2)
                    );
                }
            }
            pg.cleanup().await;
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn expired_repin_survives_reap_and_writer_change() {
    const T: u64 = 1_800_000_000_000;
    let mut failures = Vec::new();
    for codex in [false, true] {
        for restart in [false, true] {
            for gateway in [false, true] {
                let Some(pg) = TestPg::open("seat_expired").await else {
                    return;
                };
                super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
                let mut store =
                    SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
                let clock = Arc::new(ManualClock::new(T));
                let mut engine =
                    SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
                bootstrap_seats(&engine, codex, 4, true, &[]);
                for (exclude, generation) in [("B", 1), ("A", 2)] {
                    let lease = engine
                        .acquire(pinned(codex, exclude, "A", exclude))
                        .await
                        .unwrap();
                    finish_parent(&engine, lease.lease_id);
                    assert_eq!(flush(&engine, &store).await, 1);
                    let rows = store.load_active_sticky_bindings(T).await.unwrap();
                    assert_eq!(
                        (rows[0].generation, rows[0].expires_at_ms),
                        (generation, T + 60000)
                    );
                }
                clock.set(T + 60001);
                engine.reap_expired();
                assert!(
                    store
                        .load_active_sticky_bindings(clock.current_ms())
                        .await
                        .unwrap()
                        .is_empty()
                );
                if restart {
                    store =
                        SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
                    store.begin_seat_writer_term().await.unwrap();
                    engine = restore_seats(&store, clock.clone(), codex).await;
                }
                let lease = engine
                    .acquire(pinned(codex, "third", "A", "A"))
                    .await
                    .unwrap();
                finish_parent(&engine, lease.lease_id);
                assert!(probe_parent(&engine, pinned(codex, "hot", "A", "A"), true).await);
                let written = if gateway {
                    flush(&engine, &store).await == 1 && engine.health().dirty_deltas == 0
                } else {
                    let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
                    let outcome = store.persist_drain_outcome(&batch).await.unwrap();
                    (outcome.written, outcome.rejected, outcome.no_op) == (1, 0, 0)
                };
                let cold = restore_seats(&store, clock.clone(), codex).await;
                let held = probe_parent(&cold, pinned(codex, "cold", "A", "A"), true).await;
                let rows = store
                    .load_active_sticky_bindings(clock.current_ms())
                    .await
                    .unwrap();
                if !written || !held || rows.first().map(|r| r.generation) != Some(3) {
                    failures.push((codex, restart, gateway, written, held));
                }
                pg.cleanup().await;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn rejected_seat_retains_gateway_drain_marker() {
    let Some(pg) = TestPg::open("seat_conflict").await else {
        return;
    };
    super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let engine = SchedulerEngine::new(EngineOptions::default());
    bootstrap_seats(&engine, false, 1, false, &[]);
    successful_parent(&engine, false, "first").await;
    let mut newer = engine.drain_persistence(DrainRequest::default()).unwrap();
    newer.sticky_upserts[0].generation = 2;
    assert_eq!(store.persist_drain_batch(&newer).await.unwrap(), 1);
    assert_eq!(flush(&engine, &store).await, 0);
    assert_eq!(engine.health().dirty_deltas, 1);
    pg.cleanup().await;
}

#[tokio::test]
async fn recreated_parent_survives_clock_rollback_in_pg_and_repeated_bootstrap() {
    const T: u64 = 1_800_000_000_000;
    let mut failures = Vec::new();
    for codex in [false, true] {
        for rollback in [0, 5000] {
            for moving in [true, false] {
                let Some(pg) = TestPg::open("seat_recreate").await else {
                    return;
                };
                super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
                let store =
                    SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
                let clock = Arc::new(ManualClock::new(T));
                let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
                let persist = async || {
                    let batch = engine.drain_persistence(DrainRequest::default()).unwrap();
                    assert_eq!(batch.sticky_upserts.len(), 1);
                    assert!(batch.sticky_deletes.is_empty());
                    let result = store.persist_drain_outcome(&batch).await.unwrap();
                    engine
                        .drain_persistence(DrainRequest {
                            max_items: 0,
                            ack_batch_id: batch.batch_id,
                            ack_only: true,
                        })
                        .unwrap();
                    (batch.sticky_upserts, result)
                };
                bootstrap_seats(&engine, codex, 1, moving, &[]);
                successful_parent(&engine, codex, "first").await;
                assert_eq!(persist().await.0[0].last_seen_ms, T + 1);
                successful_parent(&engine, codex, "second").await;
                bootstrap_seats(&engine, codex, 2, moving, &[]);
                let (revoked, _) = persist().await;
                assert_eq!(
                    (
                        revoked[0].last_seen_ms,
                        revoked[0].generation,
                        revoked[0].idle_since_ms
                    ),
                    (T + 3, 1, Some(0))
                );
                clock.set(T - rollback);
                if !moving {
                    assert_eq!(
                        engine
                            .delete_sticky(&StickyQuery {
                                session_id: Some("P".into()),
                                ..Default::default()
                            })
                            .deleted,
                        1
                    );
                }
                bootstrap_seats(&engine, codex, 3, moving, &[]);
                successful_parent(&engine, codex, "third").await;
                let (fresh, result) = persist().await;
                assert!(fresh[0].generation > revoked[0].generation);
                assert!(holds_parent(&engine, codex, moving, "probe").await);
                let cold = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
                bootstrap_seats(&cold, codex, 4, moving, &[]);
                let rows = store
                    .load_active_sticky_bindings(clock.current_ms())
                    .await
                    .unwrap();
                let resets = store
                    .load_reset_watermarks(clock.current_ms())
                    .await
                    .unwrap();
                cold.hydrate_persisted_state(&rows, &[], &resets);
                let pg_ok = holds_parent(&cold, codex, moving, "C").await;
                bootstrap_seats(&engine, codex, 4, moving, &revoked);
                let memory_ok = holds_parent(&engine, codex, moving, "C2").await;
                if !pg_ok || !memory_ok || result.no_op != 0 || result.rejected != 0 {
                    failures.push((codex, rollback, moving, pg_ok, memory_ok, result));
                }
                pg.cleanup().await;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

struct Gateway {
    child: Child,
    events: Lines<BufReader<ChildStdout>>,
    uds: Client,
}

#[tokio::test]
async fn caller_reset_preserves_same_name_peer_in_pg() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        for fault in [false, true] {
            let Some(pg) = TestPg::open("seat_caller").await else {
                return;
            };
            super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
            let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
            bootstrap_seats(&engine, codex, 4, true, &[]);
            for (caller, exclude) in [("A", "B"), ("B", "A")] {
                let lease = engine
                    .acquire(pinned(codex, caller, caller, exclude))
                    .await
                    .unwrap();
                finish_parent(&engine, lease.lease_id);
            }
            assert_eq!(flush(&engine, &store).await, 2);
            if fault {
                let lease = engine
                    .acquire(pinned(codex, "fault", "A", "B"))
                    .await
                    .unwrap();
                assert!(
                    engine
                        .release(scheduler_proto::ReleaseRequest {
                            lease_id: lease.lease_id,
                            outcome: scheduler_proto::ReleaseOutcome::Error,
                            http_status: Some(529),
                            error_class: Some(scheduler_proto::ErrorClass::Overloaded529),
                            ..Default::default()
                        })
                        .released
                );
            } else {
                let deleted = engine.delete_sticky(&StickyQuery {
                    node_key: Some(if codex { "codex_vm:A" } else { "claude_vm:A" }.into()),
                    record_reset: Some(true),
                    ..Default::default()
                });
                assert_eq!(deleted.deleted, 1);
            }
            assert!(flush(&engine, &store).await >= 2);
            assert!(probe_parent(&engine, pinned(codex, "hot", "B", "A"), true).await);
            let rows = store
                .load_active_sticky_bindings(clock.current_ms())
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].api_key_id, "B");
            let cold = restore_seats(&store, clock, codex).await;
            if !probe_parent(&cold, pinned(codex, "cold", "B", "A"), true).await {
                failures.push((codex, fault));
            }
            pg.cleanup().await;
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

// Each case owns a schema, but gateway startup uses a database-wide migration
// lock. Prepare independent schemas in parallel so the startup lock only needs
// to verify the ledger, even when several two-process cases start together.
async fn prepare_gateway_schema(pg: &TestPg) {
    use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};
    apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(pg.url.clone()),
            ..Default::default()
        },
        &MigrateOptions {
            source: MigrationSource::Embedded,
            lock_scope: LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

impl Gateway {
    async fn start(tmp: &TempDir, pg: &TestPg, role: &str) -> Self {
        let marker = tmp.path.join(format!("{role}.active"));
        if role == "leader" {
            prepare_gateway_schema(pg).await;
            fs::write(&marker, "leader").unwrap();
        }
        let socket = tmp.path.join(format!("{role}.sock"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOST", "127.0.0.1")
            .env("PORT", "0")
            .env("KIN_NODE_INTERNAL_PORT", "0")
            .env("KIN_PROJECT_ROOT", &tmp.path)
            .env("KIN_DATA_DIR", tmp.path.join("data"))
            .env("KIN_CONTROL_PLANE", "node")
            .env("KIN_SCHEDULER_TOPOLOGY_OWNER", "node")
            .env("KIN_GATEWAY_MANAGE_NODE", "0")
            .env("KIN_STANDBY", "1")
            .env("KIN_STANDBY_ACTIVE_FILE", marker)
            .env("KIN_RUST_DATAPLANE_MODE", "all")
            .env("KIN_SCHEDULER_SOCK", &socket)
            .env("KIN_SCHEDULER_TOKEN", "fake-seat-test")
            .env("VM2API_DATABASE_URL", &pg.url)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut gateway = Self {
            events: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            uds: Client::builder()
                .unix_socket(socket)
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
        };
        gateway.wait_event("vm2api-started").await;
        gateway.bootstrap(role, 1, json!([])).await;
        gateway
    }

    async fn wait_event(&mut self, event: &str) {
        let expected = format!(r#""event":"{event}""#);
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(line) = self.events.next_line().await.unwrap() {
                if line.contains(&expected) {
                    return;
                }
            }
            panic!("gateway exited before {event}");
        })
        .await
        .unwrap_or_else(|_| panic!("gateway event deadline: {event}"));
    }

    async fn signal(&mut self, signal: i32, event: &str) {
        let pid = self.child.id().unwrap() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        self.wait_event(event).await;
    }

    async fn request(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("http://localhost/internal/v1/{path}");
        let req = match path {
            "live" | "health" => self.uds.get(url),
            "sticky" => self.uds.delete(url).json(&body),
            _ => self.uds.post(url).json(&body),
        };
        let response = req
            .header("x-kin-internal-token", "fake-seat-test")
            .send()
            .await
            .unwrap();
        (response.status(), response.json().await.unwrap())
    }

    async fn call(&self, path: &str, body: Value) -> Value {
        let (status, result) = self.request(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {result}");
        result
    }

    async fn bootstrap(&self, role: &str, version: u64, rows: Value) {
        let node = json!({"node_key":"claude_vm:A", "node_id":"A", "node_type":"claude_vm"});
        let mut config = node.clone();
        config["provider"] = json!("anthropic");
        config["capacity"] = json!({"max_concurrency":8,"max_sessions":3,
            "max_primary_sessions":3,"max_subagents_per_session":0});
        self.call(
            "bootstrap",
            json!({
                "controller_epoch":format!("ep-{version}"),"role":role,"config_version":version,
                "config_snapshot":{"config_version":version,"nodes":[config],"pools":[{
                    "id":"p","members":[node],"session_sticky_enabled":true,
                    "session_ttl_seconds":60,"unbound_idle_first_window_seconds":if version==2 {0} else {30}
                }]},"active_sticky_bindings":rows
            }),
        )
        .await;
    }

    async fn counts(&self) -> [u64; 4] {
        self.counts_at(0).await
    }

    async fn counts_at(&self, index: usize) -> [u64; 4] {
        let live = self.call("live", Value::Null).await;
        let node = &live["nodes"][index];
        let sum = |key: &str| {
            node["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[key].as_u64().unwrap())
                .sum()
        };
        [
            node["online_sessions"].as_u64().unwrap(),
            node["held_sessions"].as_u64().unwrap(),
            sum("subagents_running"),
            sum("subagents_queued"),
        ]
    }

    async fn publish(&self, id: &str) {
        self.publish_request(seat_request(false, id)).await;
    }

    async fn publish_request(&self, request: AcquireRequest) {
        let lease = self.call("schedule/acquire", json!(request)).await;
        let id = &lease["lease_id"];
        assert_eq!(
            self.call("schedule/commit", json!({"lease_id":id})).await["committed"],
            true
        );
        assert_eq!(
            self.call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
                .await["released"],
            true
        );
    }

    async fn admission_on_a(&self, id: &str) -> ([u64; 4], StatusCode, [u64; 4]) {
        let before = self.counts().await;
        let child = child_of_p(pinned(false, id, "A", "B"));
        let (status, _) = self.request("schedule/acquire", json!(child)).await;
        (before, status, self.counts().await)
    }

    // Markers remain dirty until the writer ACKs the committed transaction. This
    // also covers changes that leave the active row count unchanged.
    async fn wait_flush(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let health = self.call("health", Value::Null).await;
            if health["dirty_deltas"] == 0 {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "flush timeout: {health}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn delete(&self, store: &SchedulerPersistenceStore, reset: bool) {
        let result = self
            .call("sticky", json!({"session_id":"P","record_reset":reset}))
            .await;
        assert_eq!(result["deleted"], 1);
        self.wait_flush().await;
        assert!(
            store
                .load_active_sticky_bindings(0)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.load_reset_watermarks(0).await.unwrap().len(),
            usize::from(reset)
        );
    }
}

fn two_pool_topology(codex: bool, two_nodes: bool) -> Value {
    let mut req = seat_topology(codex, 4, two_nodes, &[]);
    let pools = req["config_snapshot"]["pools"].as_array_mut().unwrap();
    let mut q = pools[0].clone();
    q["id"] = json!("q");
    pools.push(q);
    req
}

fn in_q(codex: bool, id: &str) -> AcquireRequest {
    let mut req = seat_request(codex, id);
    req.origin_pool_id = "q".into();
    req.api_key_scope.api_key_id = "B".into();
    req.api_key_scope.allowed_pool_ids = vec!["q".into()];
    req
}

#[tokio::test]
async fn pool_filtered_node_delete_preserves_other_pool_in_pg() {
    const T: u64 = 1_800_000_000_000;
    let mut failures = Vec::new();
    for codex in [false, true] {
        for record_reset in [true, false] {
            for hit in [true, false] {
                let Some(pg) = TestPg::open("seat_pool").await else {
                    return;
                };
                super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
                let store =
                    SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
                let new_engine = || {
                    let engine = SchedulerEngine::with_clock(
                        EngineOptions::default(),
                        Arc::new(ManualClock::new(T)),
                    );
                    let req = two_pool_topology(codex, false);
                    assert!(
                        engine
                            .bootstrap(serde_json::from_value(req).unwrap())
                            .bootstrapped
                    );
                    engine
                };
                let engine = new_engine();
                successful_parent(&engine, codex, "first").await;
                if hit {
                    let second = engine.acquire(in_q(codex, "second")).await.unwrap();
                    finish_parent(&engine, second.lease_id);
                }
                assert_eq!(flush(&engine, &store).await, 1 + usize::from(hit));
                assert_eq!(seat_counts(&engine), [[0, 1 + u32::from(hit), 0, 0]]);
                let deleted = engine.delete_sticky(&StickyQuery {
                    pool_id: Some(if hit { "p" } else { "q" }.into()),
                    node_key: Some(if codex { "codex_vm:A" } else { "claude_vm:A" }.into()),
                    record_reset: Some(record_reset),
                    ..Default::default()
                });
                assert_eq!(deleted.deleted, usize::from(hit));
                flush(&engine, &store).await;
                assert_eq!(engine.health().dirty_deltas, 0);
                let rows = store.load_active_sticky_bindings(T).await.unwrap();
                assert_eq!(rows.len(), 1);
                let survivor = |id| {
                    if hit {
                        in_q(codex, id)
                    } else {
                        seat_request(codex, id)
                    }
                };
                let probe = survivor("hot");
                assert_eq!(rows[0].pool_id, probe.origin_pool_id);
                assert_eq!(rows[0].api_key_id, probe.api_key_scope.api_key_id);
                assert_eq!(rows[0].generation, 1);
                let hot = admission_on_a(&engine, probe).await;
                let cold = new_engine();
                gateway_bin::hydrate_scheduler_state_from_store(&cold, &store, "seat-test")
                    .await
                    .unwrap();
                let restored = admission_on_a(&cold, survivor("cold")).await;
                let resets = store.load_reset_watermarks(T).await.unwrap();
                if hot != DENIED
                    || restored != DENIED
                    || resets.len() != usize::from(hit && record_reset)
                    || resets.iter().any(|wm| !wm.scope_key.starts_with("seat:"))
                {
                    failures.push((codex, record_reset, hit, hot, restored, resets));
                }
                pg.cleanup().await;
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn pure_node_reset_flushes_before_inflight_first_commit() {
    for codex in [false, true] {
        let Some(pg) = TestPg::open("seat_empty_node").await else {
            return;
        };
        super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
        let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        bootstrap_seats(&engine, codex, 4, true, &[]);
        let first = engine
            .acquire(pinned(codex, "first", "A", "B"))
            .await
            .unwrap();
        assert_eq!(first.sticky_generation, 1);
        let node = first.selected_node.node_key;
        let deleted = engine.delete_sticky(&StickyQuery {
            node_key: Some(node.clone()),
            ..Default::default()
        });
        assert_eq!(deleted.deleted, 0);
        assert_eq!(flush(&engine, &store).await, 1);
        let resets = store
            .load_reset_watermarks(clock.current_ms())
            .await
            .unwrap();
        assert_eq!(resets.len(), 1);
        assert_eq!(resets[0].scope_key, format!("node:{node}"));
        assert_eq!(resets[0].reset_generation, 1);
        finish_parent(&engine, first.lease_id);
        assert_eq!(flush(&engine, &store).await, 1);
        assert_eq!(
            store.load_active_sticky_bindings(0).await.unwrap()[0].generation,
            2
        );
        let cold = restore_seats(&store, clock, codex).await;
        assert_eq!(
            admission_on_a(&engine, pinned(codex, "hot", "A", "B")).await,
            DENIED
        );
        assert_eq!(
            admission_on_a(&cold, pinned(codex, "cold", "A", "B")).await,
            DENIED
        );
        pg.cleanup().await;
    }
}

#[derive(Debug)]
enum BeforePromotion {
    FaultOnB,
    DeleteQ { record_reset: bool },
    ParentOnly,
}

#[tokio::test]
async fn uncommitted_529_on_b_preserves_a_through_gateway_promotion() {
    check_promotion(BeforePromotion::FaultOnB).await;
}

#[tokio::test]
async fn pool_filtered_node_delete_preserves_p_through_gateway_promotion() {
    check_promotion(BeforePromotion::ParentOnly).await;
    for record_reset in [false, true] {
        check_promotion(BeforePromotion::DeleteQ { record_reset }).await;
    }
}

async fn check_promotion(action: BeforePromotion) {
    let Some(pg) = TestPg::open("seat_promote").await else {
        return;
    };
    let tmp = TempDir::new("seat-promote");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
    let mut leader = Gateway::start(&tmp, &pg, "leader").await;
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    let mut topology = two_pool_topology(false, true);
    leader.call("bootstrap", topology.clone()).await;
    topology["role"] = json!("standby");
    standby.call("bootstrap", topology).await;
    leader
        .publish_request(pinned(false, "first", "A", "B"))
        .await;
    leader.wait_flush().await;
    let saved = store.load_active_sticky_bindings(0).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].node_id.as_str(), saved[0].generation), ("A", 1));
    match action {
        BeforePromotion::FaultOnB => {
            let lease = leader
                .call("schedule/acquire", json!(pinned(false, "fault", "A", "A")))
                .await;
            let fault = uncommitted_529(serde_json::from_value(lease["lease_id"].clone()).unwrap());
            assert_eq!(
                leader.call("schedule/release", json!(fault)).await["released"],
                true
            );
        }
        BeforePromotion::DeleteQ { record_reset } => {
            let mut second = in_q(false, "second");
            second.exclude_nodes.push("claude_vm:B".into());
            leader.publish_request(second).await;
            leader.wait_flush().await;
            assert_eq!(store.load_active_sticky_bindings(0).await.unwrap().len(), 2);
            assert_eq!(leader.counts().await, [0, 2, 0, 0]);
            let deleted = leader
                .call(
                    "sticky",
                    json!({"pool_id":"q","node_key":"claude_vm:A","record_reset":record_reset}),
                )
                .await;
            assert_eq!(deleted["deleted"], 1);
        }
        BeforePromotion::ParentOnly => {}
    }
    leader.wait_flush().await;
    assert_eq!(
        json!(store.load_active_sticky_bindings(0).await.unwrap()),
        json!(saved)
    );
    let hot = leader.admission_on_a("hot").await;
    leader.signal(libc::SIGUSR1, "handover-released").await;
    leader.child.kill().await.unwrap();
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let promoted = standby.admission_on_a("promoted").await;
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    assert_eq!(
        hot,
        ([0, 1, 0, 0], StatusCode::SERVICE_UNAVAILABLE, [0, 1, 0, 0])
    );
    assert_eq!(promoted, hot, "{action:?}");
}

#[tokio::test]
async fn reset_between_acquire_and_commit_survives_pg_restore() {
    let mut failures = Vec::new();
    for codex in [false, true] {
        let Some(pg) = TestPg::open("seat_inflight").await else {
            return;
        };
        super::fixtures::pg::seed_e2e_pg(&pg.pool, "fake-seat", "http://127.0.0.1:1").await;
        let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        bootstrap_seats(&engine, codex, 4, true, &[]);
        let lease = engine
            .acquire(pinned(codex, "first", "B", "A"))
            .await
            .unwrap();
        let deleted = engine.delete_sticky(&StickyQuery {
            node_key: Some(if codex { "codex_vm:B" } else { "claude_vm:B" }.into()),
            record_reset: Some(true),
            ..Default::default()
        });
        assert_eq!(deleted.deleted, 0);
        assert_eq!(deleted.reset_watermarks[0].reset_generation, 1);
        finish_parent(&engine, lease.lease_id);
        assert_eq!(flush(&engine, &store).await, 2);
        assert!(probe_parent(&engine, pinned(codex, "hot", "B", "A"), true).await);
        let cold = restore_seats(&store, clock, codex).await;
        let generation = store.load_active_sticky_bindings(0).await.unwrap()[0].generation;
        if !probe_parent(&cold, pinned(codex, "cold", "B", "A"), true).await || generation <= 1 {
            failures.push((codex, generation));
        }
        pg.cleanup().await;
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn automatic_flush_preserves_bootstrap_revocation_through_promotion() {
    let Some(pg) = TestPg::open("seat_flush").await else {
        return;
    };
    let tmp = TempDir::new("seat");
    fs::create_dir(tmp.path.join("data")).unwrap();
    let mut leader = Gateway::start(&tmp, &pg, "leader").await;
    let mut standby = Gateway::start(&tmp, &pg, "standby").await;
    // Hold the automatic writer just before commit. Its advisory lock exposes
    // the actual batch ID without racing the ticker for the first drain.
    let mut client = pg.pool.get().await.unwrap();
    client
        .batch_execute(
            "CREATE FUNCTION observe_batch() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM pg_advisory_xact_lock(TG_RELID::int, NEW.batch_id::int);
           RETURN NEW;
         END $$;
         CREATE TRIGGER observe_batch AFTER UPDATE OF batch_id ON scheduler_seat_revisions
           FOR EACH ROW EXECUTE FUNCTION observe_batch();",
        )
        .await
        .unwrap();
    let barrier = client.transaction().await.unwrap();
    barrier
        .batch_execute("SELECT pg_advisory_xact_lock('scheduler_seat_revisions'::regclass::int, 1)")
        .await
        .unwrap();
    let mut request = json!({
        "request_id":"first","session_id":"P","session_id_source":"explicit","controller_epoch":"ep-1",
        "origin_pool_id":"p","model":"claude-sonnet-4-6","model_family":"claude","protocol":"anthropic",
        "api_key_scope":{"api_key_id":"A","allowed_pool_ids":["p"]},"no_queue":true
    });
    let lease = leader.call("schedule/acquire", request.clone()).await;
    let id = &lease["lease_id"];
    leader.call("schedule/commit", json!({"lease_id":id})).await;
    leader
        .call("schedule/release", json!({"lease_id":id,"outcome":"ok"}))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let pending = barrier
            .query_opt(
                "SELECT objid::bigint FROM pg_locks WHERE locktype='advisory' AND NOT granted
             AND classid='scheduler_seat_revisions'::regclass::oid AND objsubid=2",
                &[],
            )
            .await
            .unwrap();
        if let Some(row) = pending {
            assert_eq!(row.get::<_, i64>(0), 1);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "first batch never blocked: {}",
            leader.call("health", Value::Null).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let batch = leader.call("persistence/drain", json!({})).await;
    assert_eq!(batch["batch_id"], 2);
    let mut row = batch["sticky_upserts"][0].clone();
    assert_eq!(
        row["held_until_ms"].as_u64().unwrap() - row["idle_since_ms"].as_u64().unwrap(),
        30000
    );
    row["idle_since_ms"] = json!(0);
    row.as_object_mut().unwrap().remove("held_until_ms");
    leader.bootstrap("leader", 3, json!([row])).await;
    assert_eq!(leader.counts().await, [0; 4]);
    barrier.commit().await.unwrap();
    leader.wait_flush().await;
    let saved = client.query_one("SELECT idle_since_ms, held_until_ms FROM scheduler_seat_bindings WHERE identity_id='P'", &[]).await.unwrap();
    let stored = (saved.get::<_, i64>(0), saved.get::<_, Option<i64>>(1));
    drop(client);
    leader.signal(libc::SIGUSR1, "handover-released").await;
    standby.signal(libc::SIGUSR2, "standby-activated").await;
    let before = standby.counts().await;
    request["request_id"] = json!("child");
    request["session_id"] = json!("C");
    request["parent_session_id"] = json!("P");
    let (status, _) = standby.request("schedule/acquire", request).await;
    let after = standby.counts().await;
    leader.child.kill().await.unwrap();
    standby.child.kill().await.unwrap();
    pg.cleanup().await;
    assert_eq!(
        (stored, before, status, after),
        ((0, None), [0; 4], StatusCode::OK, [1, 0, 0, 0])
    );
}

#[tokio::test]
async fn replay_after_delete_cannot_resurrect_or_revoke_across_processes() {
    let mut failures = Vec::new();
    for promote in [false, true] {
        for (reset, recreate) in [(false, false), (true, false), (false, true)] {
            let Some(pg) = TestPg::open("seat_replay").await else {
                return;
            };
            let tmp = TempDir::new("seat-replay");
            fs::create_dir(tmp.path.join("data")).unwrap();
            let store = SchedulerPersistenceStore::new(StoreDatabase::Postgres(pg.pool.clone()));
            let mut leader = Gateway::start(&tmp, &pg, "leader").await;
            let standby = if promote {
                Some(Gateway::start(&tmp, &pg, "standby").await)
            } else {
                None
            };
            // Delay the first writer beyond a tick while allowing reads of the old snapshot.
            let mut blocker = pg.pool.get().await.unwrap();
            let lock = blocker.transaction().await.unwrap();
            lock.batch_execute("LOCK TABLE scheduler_seat_bindings IN SHARE MODE")
                .await
                .unwrap();
            leader.publish("first").await;
            let release = async {
                tokio::time::sleep(Duration::from_millis(1600)).await;
                lock.commit().await.unwrap();
            };
            tokio::join!(leader.wait_flush(), release);
            drop(blocker);
            let mut saved = store.load_active_sticky_bindings(0).await.unwrap();
            assert_eq!(saved.len(), 1, "{saved:?}");
            assert_eq!(saved[0].generation, 1);
            leader.delete(&store, reset).await;
            if recreate {
                leader.publish("second").await;
                leader.bootstrap("leader", 2, json!([])).await;
                leader.wait_flush().await;
                saved = store.load_active_sticky_bindings(0).await.unwrap();
                assert_eq!(saved.len(), 1, "{saved:?}");
                assert_eq!((saved[0].generation, saved[0].idle_since_ms), (2, Some(0)));
                leader.delete(&store, false).await;
            }
            let mut next = if let Some(mut standby) = standby {
                leader.signal(libc::SIGUSR1, "handover-released").await;
                standby.signal(libc::SIGUSR2, "standby-activated").await;
                leader.child.kill().await.unwrap();
                standby
            } else {
                leader.child.kill().await.unwrap();
                Gateway::start(&tmp, &pg, "leader").await
            };
            let expected = if recreate {
                next.publish("third").await;
                [0, 1, 0, 0]
            } else {
                [0; 4]
            };
            next.wait_flush().await;
            let fresh = store.load_active_sticky_bindings(0).await.unwrap();
            assert_eq!(fresh.len(), usize::from(recreate), "{fresh:?}");
            assert_eq!(next.counts().await, expected);
            next.bootstrap("leader", 3, json!(saved)).await;
            let before = next.counts().await;
            let mut child = seat_request(false, "child");
            child.controller_epoch = "ep-3".into();
            child.session_id = "C".into();
            child.parent_session_id = Some("P".into());
            let (status, _) = next.request("schedule/acquire", json!(child)).await;
            let after = next.counts().await;
            next.wait_flush().await;
            let persisted = store.load_active_sticky_bindings(0).await.unwrap();
            let ok = if recreate {
                status == StatusCode::SERVICE_UNAVAILABLE
                    && after == expected
                    && fresh[0].generation > 2
            } else {
                status == StatusCode::OK && after == [1, 0, 0, 0]
            };
            if !ok || before != expected || json!(persisted) != json!(fresh) {
                failures.push((promote, reset, recreate, before, status, after));
            }
            next.child.kill().await.unwrap();
            pg.cleanup().await;
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}
