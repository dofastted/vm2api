//! Actual child gateways. Only the upstream and test-only timing headers are synthetic.
use super::*;
use axum::middleware::{self, Next};
use serde_json::Value;

#[derive(Default)]
struct Sample {
    node: String,
    outcome: i64,
    retired: u64,
    claim_us: u64,
    wait_us: u64,
    blocked: u64,
    unrelated: u64,
    deferred: u64,
    batch: u64,
    release_us: u64,
    lag_us: u64,
}

impl Visit for Sample {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        if f.name() == "node" {
            self.node = format!("{v:?}");
        }
    }
    fn record_i64(&mut self, f: &Field, value: i64) {
        if f.name() == "outcome" {
            self.outcome = value;
        }
    }
    fn record_u64(&mut self, f: &Field, value: u64) {
        match f.name() {
            "wait_us" => self.wait_us = value,
            "blocked" => self.blocked = value,
            "unrelated" => self.unrelated = value,
            "deferred" => self.deferred = value,
            "claim_us" => self.claim_us = value,
            "retired" => self.retired = value,
            "release_us" => self.release_us = value,
            "batch" => self.batch = value,
            "lag_us" => self.lag_us = value,
            _ => {}
        }
    }
}

#[derive(Default)]
struct Attempts {
    authorized: String,
    wins: u64,
    retired: u64,
    grant: u64,
    misses: u64,
    suppressed: u64,
    busy: u64,
    wakes: u64,
    sleep: u64,
    first_wait: u64,
    multi_wait: u64,
    deferred: u64,
    unrelated: u64,
    after_wake_busy: u64,
    last_signal: String,
    last_notice_age: Option<u64>,
    refreshed: u64,
    redirects: u64,
}

#[derive(Default)]
struct Counters {
    count: AtomicUsize,
    suppressed: AtomicUsize,
    full: AtomicUsize,
    // acquire_with_deadline is awaited inline by the measured HTTP/1 request.
    // Match the two markers on the same task, even across worker migrations.
    active: Mutex<HashMap<tokio::task::Id, Attempts>>,
    finished: Mutex<HashMap<String, Attempts>>,
    releases: Mutex<Vec<[u64; 3]>>,
    // Only the two test endpoints publish here. Relays may reuse a previous
    // notification, so this is the latest local notice age, not network RTT.
    notices: Mutex<HashMap<String, Instant>>,
}

struct Claims(Arc<Counters>);

impl<S: Subscriber> Layer<S> for Claims {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let target = event.metadata().target();
        let mut s = Sample::default();
        if target == "gateway_execution::notice" {
            event.record(&mut s);
            self.0.notices.lock().insert(s.node, Instant::now());
            return;
        }
        if target == "gateway_execution::release" {
            event.record(&mut s);
            self.0
                .releases
                .lock()
                .push([s.batch, s.lag_us, s.release_us]);
            return;
        }
        let id = tokio::task::id();
        match target {
            "gateway_execution::full" => {
                self.0.full.fetch_add(1, Ordering::SeqCst);
            }
            "gateway_dispatch::scheduler_start" => {
                self.0.active.lock().insert(id, Attempts::default());
            }
            "gateway_dispatch::scheduler_end" => {
                let mut f = Fields::default();
                event.record(&mut f);
                let totals = self.0.active.lock().remove(&id).expect("unmatched acquire");
                if totals.wins != 0 {
                    assert_eq!(totals.authorized, f.node, "grant and lease disagree");
                }
                self.0.finished.lock().insert(f.request_id, totals);
            }
            "gateway_execution" => {
                self.0.count.fetch_add(1, Ordering::SeqCst);
                event.record(&mut s);
                if let Some(a) = self.0.active.lock().get_mut(&id) {
                    if s.outcome == 1 {
                        a.authorized = s.node;
                        a.wins += 1;
                        a.retired += s.retired;
                        a.grant += s.claim_us;
                    } else {
                        a.misses += 1;
                        a.after_wake_busy += u64::from(a.wakes > 0);
                        a.busy += s.claim_us;
                    }
                }
            }
            "gateway_execution::suppressed" => {
                self.0.suppressed.fetch_add(1, Ordering::SeqCst);
                if let Some(a) = self.0.active.lock().get_mut(&id) {
                    a.suppressed += 1;
                }
            }
            "gateway_execution::wake" => {
                event.record(&mut s);
                if let Some(a) = self.0.active.lock().get_mut(&id) {
                    if a.wakes == 0 {
                        a.first_wait = s.wait_us;
                    }
                    if s.blocked > 1 {
                        a.multi_wait += s.wait_us;
                    }
                    a.unrelated += s.unrelated;
                    a.deferred += s.deferred;
                    a.refreshed += u64::from(s.node.is_empty());
                    a.last_notice_age = self
                        .0
                        .notices
                        .lock()
                        .get(&s.node)
                        .map(|at| at.elapsed().as_micros() as u64);
                    a.last_signal = s.node;
                    a.wakes += 1;
                    a.sleep += s.wait_us;
                }
            }
            "gateway_execution::redirect" => {
                if let Some(a) = self.0.active.lock().get_mut(&id) {
                    a.redirects += 1;
                }
            }
            _ => {}
        }
    }
}

pub(in super::super) fn instrument(app: Router, engine: Arc<SchedulerEngine>) -> Router {
    let probe = Probe::default();
    let claims = Arc::new(Counters::default());
    tracing_subscriber::registry()
        .with(
            Claims(claims.clone()).with_filter(
                tracing_subscriber::filter::Targets::new()
                    .with_target("gateway_execution", tracing::Level::DEBUG)
                    .with_target("gateway_dispatch::scheduler_start", tracing::Level::DEBUG)
                    .with_target("gateway_dispatch::scheduler_end", tracing::Level::DEBUG),
            ),
        )
        .with(
            probe.clone().with_filter(
                tracing_subscriber::filter::Targets::new()
                    .with_target("gateway_risk::ban_reload", tracing::Level::DEBUG)
                    .with_target("gateway_dispatch", tracing::Level::DEBUG),
            ),
        )
        .init();
    let timeline = claims.clone();
    let releases = claims.clone();
    let full = claims.clone();
    let probes = claims.clone();
    let timing = middleware::from_fn(move |req: Request<Body>, next: Next| {
        let start = Instant::now();
        let probe = probe.clone();
        let counters = timeline.clone();
        async move {
            let mut response = next.run(req).await;
            if let Some(id) = response
                .headers()
                .get("x-kin-ingress-id")
                .and_then(|v| v.to_str().ok())
                && let Some(t) = probe.0.lock().remove(id)
                && let Some(hand) = t.marks.get("handoff")
            {
                let m = &t.marks;
                let a = counters.finished.lock().remove(id).expect("acquire timing");
                let mut timing_queue = json!({
                    "first_wait": a.first_wait, "repeat_wait": a.sleep - a.first_wait,
                    "multi_wait": a.multi_wait, "after_wake_busy": a.after_wake_busy,
                    "unrelated": a.unrelated, "deferred": a.deferred,
                    "notice_age": a.last_notice_age, "refresh": a.refreshed,
                    "other_grant": !a.last_signal.is_empty() && a.last_signal != a.authorized,
                    "redirects":a.redirects, "retired":a.retired,
                });
                let mut times = json!({
                    "ingress_id": id,
                    "lease_id": t.matched.as_ref().expect("missing lease").1,
                    "handoff": us(*hand,start),
                    "matched": t.matched.as_ref().expect("missing lease").0,
                    "to_unified": us(m["unified"], start),
                    "pre_pg": us(m["pg_start"],start),
                    "credential_lookup":t.lookup_us,
                    "credential_checks":t.credentials_us-t.lookup_us,
                    "router_other":us(m["http"],start)-t.credentials_us,
                    "pre_read":us(m["read_start"],m["http"]),
                    "read_body":us(m["body_read"],m["read_start"]),
                    "decode":us(m["decoded"],m["body_read"]),
                    "platform":us(m["auth_start"],m["decoded"]),
                    "auth":us(m["authenticated"],m["auth_start"]),
                    "key_checks":us(m["rpm_start"],m["authenticated"]),
                    "rpm":us(m["admitted"],m["rpm_start"]),
                    "deadline":us(m["conc_start"],m["admitted"]),
                    "concurrency":us(m["conc_end"],m["conc_start"]),
                    "bridge":us(m["context_start"],m["conc_end"]),
                    "context":us(m["unified"],m["context_start"]),
                });
                times
                    .as_object_mut()
                    .unwrap()
                    .append(timing_queue.as_object_mut().unwrap());
                if m.contains_key("risk_start") {
                    assert_eq!(m.contains_key("risk_ban_miss"), t.ban_reload.is_some());
                    let lookup = m.get("risk_lookup").copied().unwrap_or(m["risk_refusal"]);
                    let publish = m.get("risk_publish").copied().unwrap_or(lookup);
                    let gates = json!({
                        "identity_cache":us(lookup,m["risk_identity"]),
                        "identity_store":us(publish,lookup),
                        "identity_finish":us(m["risk_refusal"],publish),
                        "ban_miss":m.contains_key("risk_ban_miss"),
                        "ban_reload":t.ban_reload == Some(true),
                        "config_us":m.get("risk_config_ready").map(|at| us(*at,m["risk_refusal"])),
                        "snapshot_scan":m.contains_key("risk_snapshot_scan"),
                        "identity_cpu":t.worker_us("risk_identity","risk_refusal"),
                        "refusal_cpu":t.worker_us("risk_refusal","risk_hard"),
                        "refusal_native":us(m["risk_snapshot"],m["risk_refusal"]),
                        "refusal_snapshot":us(m["risk_chunks"],m["risk_snapshot"]),
                        "refusal_chunks":us(m["risk_replay"],m["risk_chunks"]),
                        "refusal_replay":us(m["risk_hard"],m["risk_replay"]),
                        "gate_setup":us(m["risk_start"],m["parsed"]),
                        "gate_policy":us(m["risk_identity"],m["risk_start"]),
                        "gate_identity":us(m["risk_refusal"],m["risk_identity"]),
                        "gate_refusal":us(m["risk_hard"],m["risk_refusal"]),
                        "gate_hard":us(m["risk_review"],m["risk_hard"]),
                        // The review runs after the synchronous admission checks
                        // marked by `gated`, not inside them.
                        "gate_review":us(
                            m.get("gate_done").copied().unwrap_or(m["risk_review"]),
                            m["risk_review"],
                        ),
                    });
                    times
                        .as_object_mut()
                        .unwrap()
                        .extend(gates.as_object().unwrap().clone());
                }
                let timing = json!({
                    "parse": us(m["parsed"], m["unified"]),
                    "gates": us(m["gated"], m["parsed"]),
                    "policy": us(m["quota_start"],m["gated"]),
                    "redis_hint": us(m["pg_start"],m["quota_start"]),
                    "pg_pool": us(m["pg_connected"],m["pg_start"]),
                    "pg_setup": us(m["pg_prepared"],m["pg_connected"]),
                    "pg_lock": us(m["pg_locked"],m["pg_prepared"]),
                    "pg_insert": us(m["pg_written"],m["pg_locked"]),
                    "pg_commit": us(m["pg_end"],m["pg_written"]),
                    "before_match": us(m["scheduler_start"],m["pg_end"]),
                    "slot_context": us(m["slot_ready"],m["scheduler_end"]),
                    "build": us(*hand,m["slot_ready"]),
                    "pg": us(m["pg_end"],m["pg_start"]),
                    "sched": us(m["scheduler_end"],m["scheduler_start"]),
                    "queue": t.queue_ms*1000, "decide": t.decide_us,
                    "wins": a.wins, "grant": a.grant, "misses": a.misses,
                    "busy": a.busy, "wakes": a.wakes, "sleep": a.sleep, "suppressed": a.suppressed
                });
                times
                    .as_object_mut()
                    .unwrap()
                    .extend(timing.as_object().unwrap().clone());
                response
                    .headers_mut()
                    .insert("x-test-times", times.to_string().parse().unwrap());
            }
            response
        }
    });
    app.layer(timing)
        .route(
            "/test-active",
            axum::routing::get(move || async move { engine.health().active_leases.to_string() }),
        )
        .route(
            "/test-full",
            axum::routing::get(move || async move { full.full.load(Ordering::SeqCst).to_string() }),
        )
        .route(
            "/test-probes",
            axum::routing::get(move || async move {
                (probes.count.load(Ordering::SeqCst) + probes.suppressed.load(Ordering::SeqCst))
                    .to_string()
            }),
        )
        .route(
            "/test-claims",
            axum::routing::get(
                move || async move { claims.count.load(Ordering::SeqCst).to_string() },
            ),
        )
        .route(
            "/test-releases",
            axum::routing::get(move || async move {
                axum::Json(std::mem::take(&mut *releases.releases.lock()))
            }),
        )
}

async fn send(
    http: reqwest::Client,
    url: String,
    probe: Probe,
    i: usize,
    origin: Instant,
    offered: Instant,
) -> Value {
    let id = format!("bench-{i:06}");
    let stream = i % 5 != 0;
    let restricted = i % 3 == 0;
    let model = if restricted {
        "claude-haiku-4-5"
    } else {
        "claude-sonnet-4-6"
    };
    let req = request(&http, &url, &id)
        .json(&json!({"model":model,"max_tokens":64,"stream":stream,
        "messages":[{"role":"user","content":id}]}));
    let start = Instant::now();
    let mut resp = req.send().await.unwrap();
    assert!(
        resp.status().is_success(),
        "{id} {} {}",
        resp.status(),
        resp.text().await.unwrap()
    );
    let mut row: Value = serde_json::from_slice(resp.headers()["x-test-times"].as_bytes()).unwrap();
    assert_eq!(resp.headers()["x-request-id"], id.as_str());
    assert_ne!(row["ingress_id"], id);
    let mut token = None;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.unwrap() {
        bytes.extend_from_slice(&chunk);
        if stream && token.is_none() && String::from_utf8_lossy(&bytes).contains("\"text_delta\"") {
            token = Some(Instant::now());
        }
    }
    let end = Instant::now();
    let text = String::from_utf8(bytes).unwrap();
    if stream {
        let mut echo = String::new();
        for line in text.lines().filter_map(|l| l.strip_prefix("data: ")) {
            let event: Value = serde_json::from_str(line).unwrap();
            if let Some(s) = event["delta"]["text"].as_str() {
                echo.push_str(s);
            }
        }
        assert!(
            echo.ends_with(&id) && text.contains("message_stop") && token.is_some(),
            "{id}"
        );
    } else {
        assert!(text.contains(&id));
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["stop_reason"],
            "end_turn"
        );
    }
    let t = probe.0.lock().remove(&id).unwrap();
    let ep = match t.endpoint.as_str() {
        "/ep1/v1/messages" => 1,
        "/ep2/v1/messages" => 2,
        path => panic!("unexpected endpoint {path}"),
    };
    if restricted {
        assert_eq!(ep, 2, "incompatible dispatch");
    }
    assert_eq!(
        row["matched"],
        format!("api_endpoint:ep{ep}"),
        "lease and actual upstream disagree"
    );
    let wire = t.marks["wire"];
    let eof = t.marks["upstream_eof"];
    assert!(start <= wire && wire <= eof && eof <= end);
    row.as_object_mut().unwrap().extend(
        json!({"id":id,"stream":stream,"slot":ep,
        "ingress":us(start,origin),"offer_delay":us(start,offered),"offered_wire":us(wire,offered),
        "wire":us(wire,start),"upstream_eof":us(eof,start),"token":token.map(|v|us(v,start)),
        "end":us(end,start)})
        .as_object()
        .unwrap()
        .clone(),
    );
    row
}

fn check_capacity(rows: &[Value]) {
    for ep in [1, 2] {
        let mut marks = Vec::new();
        for r in rows.iter().filter(|r| r["slot"] == ep) {
            let start = r["ingress"].as_u64().unwrap();
            marks.push((start + r["wire"].as_u64().unwrap(), 1));
            marks.push((start + r["upstream_eof"].as_u64().unwrap(), -1));
        }
        marks.sort_unstable();
        let mut active = 0;
        let mut peak = 0;
        for (_, delta) in marks {
            active += delta;
            peak = peak.max(active);
        }
        assert_eq!(active, 0);
        assert!((1..=2).contains(&peak), "ep{ep} peak={peak}");
        eprintln!("ep{ep} upstream peak={peak}");
    }
}
async fn check_drained(pg: &TestPg, http: &reqwest::Client, urls: &[String; 2]) {
    let mut redis = redis::Client::open(env::var("VM2API_TEST_REDIS_STATE_URL").unwrap())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            let mut active = 0;
            for addr in urls {
                active += http
                    .get(addr.replace("/v1/messages", "/test-active"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
            }
            let keys =
                [1, 2].map(|ep| format!("{}:{{execution}}:v1:api_endpoint:ep{ep}", pg.schema));
            let occupied: usize = redis::cmd("EXISTS")
                .arg(&keys[..])
                .query_async(&mut redis)
                .await
                .unwrap();
            if active == 0 && occupied == 0 {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("orphaned local or Redis lease");
}

async fn endpoints(pg: &TestPg) {
    prepare(pg).await;
    pg.pool.get().await.unwrap().batch_execute(
        "INSERT INTO api_endpoints(id,name,disabled,base_url,protocol,body_policy)
          SELECT 'ep2','Mock B',0,base_url||'/ep2','anthropic','caller' FROM api_endpoints WHERE id='ep1';
         UPDATE api_endpoints SET base_url=base_url||'/ep1' WHERE id='ep1';
         INSERT INTO api_endpoint_keys(id,endpoint_id,api_key,disabled) VALUES('epk2','ep2','sk-test-ep2',0);"
    ).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run-dispatch.sh --dual with durable PG and state Redis"]
async fn two_gateways() {
    let mode = env::var("DISPATCH_MODE").unwrap();
    assert!(matches!(mode.as_str(), "shared" | "split"));
    let pg = TestPg::open("dual").await.unwrap();
    let probe = Probe::default();
    let up = upstream(&pg, probe.clone()).await;
    endpoints(&pg).await;
    let dirs = [TempDir::new("dual-a"), TempDir::new("dual-b")];
    let ((mut a, x), (mut b, y)) = tokio::join!(
        launch_with(&pg, &dirs[0], Some(&mode)),
        launch_with(&pg, &dirs[1], Some(&mode))
    );
    assert_ne!(a.id(), b.id());
    let urls = [x, y];
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap();
    let interval: usize = env::var("DISPATCH_INTERVAL_MS").unwrap().parse().unwrap();
    let balanced = env::var("DISPATCH_BALANCED").as_deref() == Ok("1");
    for (offset, count, burst, spacing) in [(0, 30, 2, 80), (30, 84, 6, interval)] {
        let origin = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        let mut rows = Vec::new();
        for j in 0..count {
            let offer = origin + Duration::from_millis((j / burst * spacing) as u64);
            if j % burst == 0 {
                tokio::time::sleep_until(offer.into()).await;
            }
            while tasks.len() >= 12 {
                rows.push(tasks.join_next().await.unwrap().unwrap());
            }
            // Same fixed sequence in both arms, never load-aware client routing.
            let idx = if balanced {
                j % 2
            } else {
                usize::from(j % 4 == 3)
            };
            if offset == 0 && j == 0 {
                // One isolated unrestricted request before applying any contention.
                let row = send(
                    http.clone(),
                    urls[idx].clone(),
                    probe.clone(),
                    1,
                    origin,
                    offer,
                )
                .await;
                assert_eq!(row["slot"], 1, "highest eligible weight tier");
                rows.push(row);
                continue;
            }
            tasks.spawn(send(
                http.clone(),
                urls[idx].clone(),
                probe.clone(),
                if offset == 0 && j == 1 { 0 } else { offset + j },
                origin,
                offer,
            ));
        }
        while let Some(r) = tasks.join_next().await {
            rows.push(r.unwrap());
        }
        assert_eq!(rows.len(), count);
        let last = rows
            .iter()
            .map(|r| r["ingress"].as_u64().unwrap() + r["end"].as_u64().unwrap())
            .max()
            .unwrap();
        check_capacity(&rows);
        // One sample after the last response. Avoid a competing periodic PG
        // workload in the measured interval. This is not a high-water mark.
        let expected = (offset + count) as i64;
        let pending = pg
            .pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT (SELECT count(*) FROM request_quota_holds),
                    (SELECT count(*) FROM billing_applied_ops),
                    (SELECT count(*) FROM usage_logs WHERE status=200),
                    (SELECT count(*) FROM request_attempts)",
                &[],
            )
            .await
            .unwrap();
        let holds = pending.get::<_, i64>(0);
        let missing: Vec<i64> = (1..4)
            .map(|i| expected - pending.get::<_, i64>(i))
            .collect();
        reconcile(&pg, offset + count, None).await;
        check_drained(&pg, &http, &urls).await;
        let drain = us(Instant::now(), origin + Duration::from_micros(last));
        let ids: Vec<_> = rows
            .iter()
            .map(|r| r["ingress_id"].as_str().unwrap())
            .collect();
        let joined: i64 = pg.pool.get().await.unwrap().query_one(
            "SELECT count(DISTINCT request_id) FROM usage_logs JOIN request_attempts USING(request_id)
             WHERE request_id=ANY($1)", &[&ids]
        ).await.unwrap().get(0);
        assert_eq!(joined, count as i64, "PG ingress links");
        let leases: std::collections::HashSet<_> = rows
            .iter()
            .map(|r| r["lease_id"].as_str().unwrap())
            .collect();
        assert_eq!(leases.len(), count, "reused lease");
        let mut releases = Vec::<[u64; 3]>::new();
        if mode == "shared" {
            assert!(
                rows.iter().all(|r| r["wins"] == 1),
                "missing or duplicate grant"
            );
            timeout(Duration::from_secs(2), async {
                while releases.iter().map(|r| r[0]).sum::<u64>() < count as u64 {
                    for url in &urls {
                        let data = http
                            .get(url.replace("/v1/messages", "/test-releases"))
                            .send()
                            .await
                            .unwrap()
                            .bytes()
                            .await
                            .unwrap();
                        releases.extend(serde_json::from_slice::<Vec<[u64; 3]>>(&data).unwrap());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("missing release metrics");
            assert_eq!(releases.iter().map(|r| r[0]).sum::<u64>(), count as u64);
        }
        assert!(probe.0.lock().is_empty());
        if offset > 0 {
            println!(
                "DISPATCH {}",
                json!({"mode":mode,"balanced":balanced,"interval_ms":interval,"pids":[a.id(),b.id()],
                "live":matches!(env::var("KIN_EXECUTION_MATCH").as_deref(),Ok("live"|"flex"|"last"|"queue")),
                "match_mode":env::var("KIN_EXECUTION_MATCH").unwrap_or_else(|_| "off".to_string()),
                "rows":rows,"drain":drain,"billing":billing(&pg).await,"releases":releases,
                "holds":holds,"missing":missing})
            );
        }
    }
    a.kill().await.unwrap();
    b.kill().await.unwrap();
    up.abort();
    pg.cleanup().await;
}

async fn metric(http: &reqwest::Client, url: &str, key: &str) -> usize {
    http.get(url.replace("/v1/messages", key))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .parse()
        .unwrap()
}

// Only the runner can stop its own containers. The test synchronizes at known
// request boundaries without Docker access or timing guesses.
async fn checkpoint(dir: &std::path::Path, name: &str) {
    fs::write(dir.join(name), b"").unwrap();
    timeout(Duration::from_secs(12), async {
        while !dir.join(format!("{name}.done")).exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("runner failed to inject fault");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run-dispatch.sh --dual, dedicated Redis namespace"]
async fn held_streams() {
    let mode = env::var("DISPATCH_MODE").unwrap();
    held_case(&mode, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PG and state Redis"]
async fn repeated_caller_id() {
    held_case("shared", true).await;
}

// Keep both primary streams open. The third request must be dispatched
// on the secondary before there is a release, timeout or retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PG and state Redis, KIN_EXECUTION_MATCH=live"]
async fn live_overflow_before_eof() {
    overflow_before_eof(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PG and state Redis, KIN_EXECUTION_MATCH=off, last or queue"]
async fn last_grant_before_eof() {
    overflow_before_eof(false).await;
}

async fn overflow_before_eof(peer_notice: bool) {
    let last = matches!(
        env::var("KIN_EXECUTION_MATCH").as_deref(),
        Ok("last" | "queue")
    );
    let pg = TestPg::open("live").await.unwrap();
    let (release, gate) = tokio::sync::watch::channel(false);
    let (sent, mut paths) = tokio::sync::mpsc::channel(3);
    let app = Router::new().route(
        "/{*endpoint}",
        post(move |uri: axum::http::Uri| {
            sent.try_send(uri.path().to_owned()).unwrap();
            let rx = gate.clone();
            async move {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    gated_sse_body(rx),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    seed_e2e_pg(
        &pg.pool,
        KEY,
        &format!("http://{}", listener.local_addr().unwrap()),
    )
    .await;
    let up = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    endpoints(&pg).await;
    let dirs = [TempDir::new("live-a"), TempDir::new("live-b")];
    let ((mut a, x), (mut b, y)) = tokio::join!(
        launch_with(&pg, &dirs[0], Some("shared")),
        launch_with(&pg, &dirs[1], Some("shared"))
    );
    assert_ne!(a.id(), b.id());
    let urls = [x, y];
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut held = Vec::new();
    for (i, ep) in [1, 1, 2].into_iter().enumerate() {
        if peer_notice && i == 2 {
            // Isolate routing after delivery from pubsub network latency.
            timeout(Duration::from_secs(2), async {
                while metric(&http, &urls[0], "/test-full").await == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("peer's full notice");
        }
        // For the reply-only case, B wins the last slot while A is still
        // serving. Send the third request to B without a notification barrier.
        let gateway = if peer_notice { i % 2 } else { i.min(1) };
        let response = request(&http, &urls[gateway], &format!("live-{i}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let row: Value =
            serde_json::from_slice(response.headers()["x-test-times"].as_bytes()).unwrap();
        assert_eq!(row["wins"], 1);
        assert_eq!(row["redirects"], u64::from((peer_notice || last) && i == 2));
        assert_eq!(row["retired"], u64::from(last && i == 1));
        assert_eq!(row["misses"], u64::from(!peer_notice && !last && i == 2));
        if !peer_notice {
            assert_eq!(row["suppressed"], u64::from(last && i == 2));
            eprintln!(
                "gateway={gateway} ep={ep} wins={} busy={} retired={} suppressed={} wakes={}",
                row["wins"], row["misses"], row["retired"], row["suppressed"], row["wakes"]
            );
        }
        assert_eq!(row["wakes"], 0);
        assert_eq!(row["matched"], format!("api_endpoint:ep{ep}"));
        assert_eq!(paths.try_recv().unwrap(), format!("/ep{ep}/v1/messages"));
        held.push(response);
    }
    let primary = usize::from(!peer_notice);
    assert_eq!(metric(&http, &urls[primary], "/test-active").await, 2);
    assert_eq!(metric(&http, &urls[1 - primary], "/test-active").await, 1);
    release.send_replace(true);
    for response in held {
        assert!(response.text().await.unwrap().contains("message_stop"));
    }
    reconcile(&pg, 3, None).await;
    check_drained(&pg, &http, &urls).await;
    a.kill().await.unwrap();
    b.kill().await.unwrap();
    up.abort();
    pg.cleanup().await;
}

// Every unit of both endpoints is taken by a stream that ends only on command.
// Two gateways then queue for them: nothing is dispatched while the board is
// full, each release serves the oldest waiter wherever it was admitted, and a
// client that leaves the line neither keeps its place nor its reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PG and state Redis, KIN_EXECUTION_MATCH=queue"]
async fn saturated_board_serves_one_line_across_gateways() {
    let pg = TestPg::open("full").await.unwrap();
    let gates: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>> = Default::default();
    let (sent, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let open = gates.clone();
    let app = Router::new().route(
        "/{*endpoint}",
        post(move |uri: axum::http::Uri, body: axum::body::Bytes| {
            let body = String::from_utf8_lossy(&body);
            let at = body.find("full-").expect("request label");
            let id = body[at..at + 6].to_owned();
            let (tx, rx) = tokio::sync::watch::channel(false);
            assert!(
                open.lock().insert(id.clone(), tx).is_none(),
                "{id} dispatched twice"
            );
            sent.send((id, uri.path()[1..4].to_owned())).unwrap();
            async move {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    gated_sse_body(rx),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    seed_e2e_pg(
        &pg.pool,
        KEY,
        &format!("http://{}", listener.local_addr().unwrap()),
    )
    .await;
    let up = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    endpoints(&pg).await;
    let dirs = [TempDir::new("full-a"), TempDir::new("full-b")];
    let ((mut a, x), (mut b, y)) = tokio::join!(
        launch_with(&pg, &dirs[0], Some("shared")),
        launch_with(&pg, &dirs[1], Some("shared"))
    );
    let urls = [x, y];
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let start = |i: usize| {
        let req = request(&http, &urls[i % 2], &format!("full-{i}"));
        tokio::spawn(async move {
            let r = req.send().await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            let times: Value =
                serde_json::from_slice(r.headers()["x-test-times"].as_bytes()).unwrap();
            assert!(r.text().await.unwrap().contains("message_stop"));
            times
        })
    };
    let mut redis = redis::Client::open(env::var("VM2API_TEST_REDIS_STATE_URL").unwrap())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let line = |ep: usize| format!("{}:{{execution}}:v1:queue:n:api_endpoint:ep{ep}", pg.schema);
    let mut work = Vec::new();
    let mut place = HashMap::new();
    for i in 0..4 {
        work.push(start(i));
        let (id, ep) = timeout(Duration::from_secs(5), arrivals.recv())
            .await
            .expect("a free alternative was not used")
            .unwrap();
        assert_eq!(id, format!("full-{i}"));
        place.insert(i, ep);
    }
    for ep in ["ep1", "ep2"] {
        assert_eq!(place.values().filter(|p| *p == ep).count(), 2);
    }
    // One at a time, so the order in the line is known: A, B, A, B.
    for i in 4..8 {
        work.push(start(i));
        timeout(Duration::from_secs(5), async {
            loop {
                let mut n = [0; 2];
                for (ep, n) in n.iter_mut().enumerate() {
                    *n = redis::cmd("ZCARD")
                        .arg(line(ep + 1))
                        .query_async::<usize>(&mut redis)
                        .await
                        .unwrap();
                }
                if n == [i - 3; 2] {
                    return;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("waiter must join both lines");
    }
    sleep(Duration::from_millis(1_200)).await;
    assert!(arrivals.try_recv().is_err(), "dispatched on a full board");
    let claims = [
        metric(&http, &urls[0], "/test-claims").await,
        metric(&http, &urls[1], "/test-claims").await,
    ];
    // 5 leaves the line. Each release is on the gateway that did not admit the
    // next waiter: 1 (B) serves 4 (A), 3 (B) serves 6 (A), 2 (A) serves 7 (B).
    let gone = work.remove(5);
    gone.abort();
    let _ = gone.await;
    timeout(Duration::from_secs(5), async {
        while redis::cmd("ZCARD")
            .arg(line(1))
            .query_async::<usize>(&mut redis)
            .await
            .unwrap()
            != 3
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelled waiter must leave the line");
    for (ended, next) in [(1, 4), (3, 6), (2, 7)] {
        let at = Instant::now();
        gates.lock()[&format!("full-{ended}")].send_replace(true);
        let (id, ep) = timeout(Duration::from_secs(3), arrivals.recv())
            .await
            .expect("no wake after a remote release")
            .unwrap();
        eprintln!("release {ended} -> {id} on {ep} in {:?}", at.elapsed());
        assert_eq!(id, format!("full-{next}"));
        assert_eq!(ep, place[&ended], "matched the released unit");
        place.insert(next, ep);
        assert!(arrivals.try_recv().is_err(), "one release, one grant");
    }
    let after = [
        metric(&http, &urls[0], "/test-claims").await,
        metric(&http, &urls[1], "/test-claims").await,
    ];
    assert_eq!(
        [after[0] - claims[0], after[1] - claims[1]],
        [2, 1],
        "only the waiter whose turn it was may ask the board"
    );
    for gate in gates.lock().values() {
        gate.send_replace(true);
    }
    for (i, task) in work.into_iter().enumerate() {
        let row = task.await.unwrap();
        assert_eq!(row["wins"], 1);
        assert_eq!(row["wakes"].as_u64().unwrap() > 0, i >= 4);
    }
    reconcile(&pg, 7, None).await;
    check_drained(&pg, &http, &urls).await;
    let left: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{}:*:queue:[nt]:*", pg.schema))
        .query_async(&mut redis)
        .await
        .unwrap();
    assert_eq!(left, Vec::<String>::new());
    a.kill().await.unwrap();
    b.kill().await.unwrap();
    up.abort();
    pg.cleanup().await;
}

async fn held_case(mode: &str, repeat: bool) {
    assert!(matches!(mode, "uncoordinated" | "shared"));
    let shared = mode == "shared";
    let pg = TestPg::open("held").await.unwrap();
    let (keep_local, local_rx) = tokio::sync::watch::channel(false);
    let (release, rx) = tokio::sync::watch::channel(false);
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let app = Router::new().route(
        "/ep2/v1/messages",
        post(move || {
            let gate = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                local_rx.clone()
            } else {
                rx.clone()
            };
            async move {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    gated_sse_body(gate),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    seed_e2e_pg(
        &pg.pool,
        KEY,
        &format!("http://{}", listener.local_addr().unwrap()),
    )
    .await;
    let up = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    endpoints(&pg).await;
    let dirs = [TempDir::new("held-a"), TempDir::new("held-b")];
    let ((mut a, x), (mut b, y)) = tokio::join!(
        launch_with(&pg, &dirs[0], Some(mode)),
        launch_with(&pg, &dirs[1], Some(mode))
    );
    assert_ne!(a.id(), b.id());
    let urls = [x, y];
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap();
    let start = |idx: usize, id: &str| {
        let req = request(&http, &urls[idx], id).json(
            &json!({"model":"claude-haiku-4-5","max_tokens":32,"stream":true,
            "messages":[{"role":"user","content":id}]}),
        );
        tokio::spawn(async move { req.send().await.unwrap() })
    };
    let first = start(0, "hold-1").await.unwrap();
    let second = start(1, "hold-2").await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let faults = env::var_os("DUAL_FAULT_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &faults {
        assert!(shared);
        checkpoint(dir, "state-down").await;
        let failed = start(0, "redis-down").await.unwrap();
        eprintln!("redis down status {}", failed.status());
        assert_eq!(failed.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        checkpoint(dir, "state-up").await;
    }
    let db = pg.pool.get().await.unwrap();
    let mut redis = redis::Client::open(env::var("VM2API_TEST_REDIS_STATE_URL").unwrap())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    if faults.is_some() {
        // A reconnect intentionally triggers a rescan. Establish a quiet window
        // after both subscriptions recover before counting capacity probes.
        let began = Instant::now();
        let topic = format!("{}:{{execution}}:v1:available", pg.schema);
        timeout(Duration::from_secs(3), async {
            loop {
                let (_, count): (String, usize) = redis::cmd("PUBSUB")
                    .arg("NUMSUB")
                    .arg(&topic)
                    .query_async(&mut redis)
                    .await
                    .unwrap();
                if count == 2 {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both gateways must resubscribe after Redis restart");
        eprintln!("both subscribed after readiness {:?}", began.elapsed());
    }
    // A second HTTP ingress may echo the same caller ID while the first
    // stream is open. It still needs a new reservation, lease and log row.
    let third = start(0, if repeat { "hold-1" } else { "hold-3" });
    if shared {
        timeout(Duration::from_secs(3), async {
            while metric(&http, &urls[0], "/test-probes").await < 2 {
                assert_eq!(hits.load(Ordering::SeqCst), 2, "reused an active lease");
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("no cross-process contention");
        let key = format!("{}:{{execution}}:v1:api_endpoint:ep2", pg.schema);
        let fields: usize = redis::cmd("HLEN")
            .arg(key)
            .query_async(&mut redis)
            .await
            .unwrap();
        assert_eq!(fields, 3, "one capacity field plus two owners");
        assert_eq!(metric(&http, &urls[0], "/test-active").await, 1);
        sleep(Duration::from_millis(180)).await;
        assert_eq!(
            metric(&http, &urls[0], "/test-probes").await,
            2,
            "polled while blocked"
        );
        let claims = metric(&http, &urls[0], "/test-claims").await;
        if env::var("KIN_EXECUTION_MATCH").as_deref() == Ok("live") {
            assert!((1..=2).contains(&claims));
        } else {
            assert_eq!(claims, 2);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(!third.is_finished());
    } else {
        timeout(Duration::from_secs(3), async {
            while hits.load(Ordering::SeqCst) < 3 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("negative control must reproduce overbooking");
    }
    let holds: i64 = db
        .query_one("SELECT count(*) FROM request_quota_holds", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(holds, 3);
    eprintln!(
        "{mode} before release hits={} holds={holds}",
        hits.load(Ordering::SeqCst)
    );
    let wake = Instant::now();
    release.send_replace(true);
    let third = timeout(Duration::from_secs(3), third)
        .await
        .unwrap()
        .unwrap();
    eprintln!("{mode} release to third headers {:?}", wake.elapsed());
    let ids = [&first, &second, &third]
        .map(|r| r.headers()["x-kin-ingress-id"].to_str().unwrap().to_owned());
    if repeat {
        assert_eq!(first.headers()["x-request-id"], "hold-1");
        assert_eq!(third.headers()["x-request-id"], "hold-1");
        assert_ne!(ids[0], ids[2]);
    }
    // Only gateway B has finished. A cannot be woken by its own completion.
    keep_local.send_replace(true);
    for r in [first, second, third] {
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.text().await.unwrap().contains("message_stop"));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    reconcile(&pg, 3, None).await;
    let rows: i64 = db.query_one(
        "SELECT count(DISTINCT request_id) FROM usage_logs JOIN request_attempts USING(request_id)
         WHERE request_id=ANY($1)", &[&ids.as_slice()]
    ).await.unwrap().get(0);
    assert_eq!(rows, 3);
    check_drained(&pg, &http, &urls).await;
    drop(db);
    if let Some(dir) = &faults {
        checkpoint(dir, "pg-down").await;
        let failed = start(1, "pg-down").await.unwrap();
        eprintln!("pg down status {}", failed.status());
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        checkpoint(dir, "pg-up").await;
        let successful = start(1, "post-restart").await.unwrap();
        assert_eq!(successful.status(), StatusCode::OK);
        assert!(successful.text().await.unwrap().contains("message_stop"));
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        check_drained(&pg, &http, &urls).await;
        let db = pg.pool.get().await.unwrap();
        let row=db.query_one("SELECT requests, quota_requests_used, (SELECT count(*) FROM billing_applied_ops), (SELECT count(*) FROM request_quota_holds) FROM api_keys WHERE id='ak_e2e_1'",&[]).await.unwrap();
        assert_eq!(
            (0..4).map(|i| row.get::<_, i64>(i)).collect::<Vec<_>>(),
            [4, 4, 4, 0]
        );
        eprintln!("recovered 4 executions 4 bills 0 holds");
    } else if shared {
        let db = pg.pool.get().await.unwrap();
        let removed: usize = redis::cmd("DEL")
            .arg(format!("{}:{{execution}}:v1:epoch", pg.schema))
            .query_async(&mut redis)
            .await
            .unwrap();
        assert_eq!(removed, 1);
        let refused = start(1, "lost-epoch").await.unwrap();
        eprintln!("epoch loss status {}", refused.status());
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let began = Instant::now();
        timeout(Duration::from_secs(3), async {
            loop {
                let row=db.query_one("SELECT (SELECT count(*) FROM request_quota_holds), (SELECT count(*) FROM billing_applied_ops)",&[]).await.unwrap();
                assert_eq!(row.get::<_, i64>(1),3);
                if row.get::<_,i64>(0)==0 { break; }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("unbilled dispatch refusal must release");
        eprintln!("epoch loss PG drain {:?}", began.elapsed());
    }
    a.kill().await.unwrap();
    b.kill().await.unwrap();
    up.abort();
    pg.cleanup().await;
}
