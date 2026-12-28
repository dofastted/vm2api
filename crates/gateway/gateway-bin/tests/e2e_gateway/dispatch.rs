//! Isolated CLI-replay experiment. Run as the only test in this process.
use super::*;
use axum::{body::Body, http::Request};
use futures_util::StreamExt;
use gateway_store::LogSink;
use http_body_util::BodyExt;
use parking_lot::Mutex;
use serde_json::json;
use std::{collections::HashMap, time::Instant};
use tower::ServiceExt;
use tracing::{
    Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[path = "dispatch/board.rs"]
mod board;
#[path = "dispatch/dual.rs"]
pub(super) mod dual;
use board::Board;

#[derive(Default)]
struct Fields {
    request_id: String,
    node: String,
    lease: String,
    decide_us: u64,
    queue_ms: u64,
    credentials_us: u64,
    lookup_us: u64,
}
impl Visit for Fields {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        match f.name() {
            "request_id" => self.request_id = format!("{v:?}"),
            "node" => self.node = format!("{v:?}"),
            "lease" => self.lease = format!("{v:?}"),
            _ => {}
        }
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        match f.name() {
            "decide_us" => self.decide_us = v,
            "queue_ms" => self.queue_ms = v,
            "credentials_us" => self.credentials_us = v,
            "lookup_us" => self.lookup_us = v,
            _ => {}
        }
    }
}
#[derive(Default)]
struct Timeline {
    endpoint: String,
    matched: Option<(String, String)>,
    marks: HashMap<&'static str, Instant>,
    cpu: HashMap<&'static str, (std::thread::ThreadId, u64)>,
    ban_task: Option<tokio::task::Id>,
    ban_reload: Option<bool>,
    eof: Option<tokio::sync::oneshot::Sender<()>>,
    decide_us: u64,
    queue_ms: u64,
    credentials_us: u64,
    lookup_us: u64,
}
impl Timeline {
    // Worker CPU is a diagnostic only. An await can yield to another task.
    fn worker_us(&self, start: &str, end: &str) -> Option<u64> {
        let (a, t) = self.cpu.get(start)?;
        let (b, u) = self.cpu.get(end)?;
        if a != b {
            return None;
        }
        u.checked_sub(*t)
    }
}

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<HashMap<String, Timeline>>>);
impl Probe {
    fn mark(&self, id: String, phase: &'static str, at: Instant, f: Fields) {
        let mut map = self.0.lock();
        let t = map.entry(id).or_default();
        if phase == "risk_ban_miss" {
            t.ban_task = tokio::task::try_id();
            t.ban_reload = t.ban_task.map(|_| false);
        } else if phase == "risk_publish" {
            assert_eq!(t.ban_task.take(), tokio::task::try_id());
        }
        // The fused engine checks Tier 1 again during review. Attribute
        // only the first config read to the pre-dispatch refusal check.
        let phase = if phase == "risk_config_ready" && t.marks.contains_key("risk_snapshot") {
            "review_config_ready"
        } else {
            phase
        };
        assert!(
            t.marks.insert(phase, at).is_none(),
            "duplicate phase {phase}"
        );
        #[cfg(target_os = "linux")]
        if matches!(phase, "risk_identity" | "risk_refusal" | "risk_hard") {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: clock_gettime writes into a live, aligned timespec.
            if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } == 0 {
                t.cpu.insert(
                    phase,
                    (
                        std::thread::current().id(),
                        ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000,
                    ),
                );
            }
        }
        if phase == "upstream_eof"
            && let Some(tx) = t.eof.take()
        {
            tx.send(()).expect("completion listener");
        }
        if phase == "http" {
            t.credentials_us = f.credentials_us;
            t.lookup_us = f.lookup_us;
        } else if phase == "scheduler_end" {
            assert!(!f.node.is_empty() && !f.lease.is_empty());
            t.matched = Some((f.node, f.lease));
            t.decide_us = f.decide_us;
            t.queue_ms = f.queue_ms;
        } else if phase == "handoff" {
            assert_eq!(
                t.matched.as_ref(),
                Some(&(f.node, f.lease)),
                "lease changed before dispatch"
            );
        }
    }
}
impl<S: Subscriber> Layer<S> for Probe {
    fn on_event(&self, e: &tracing::Event<'_>, _: Context<'_, S>) {
        let now = Instant::now();
        // SSE can spawn a separate task below the HTTP middleware. Match
        // the inline store call within the actual gate task on any worker.
        if e.metadata().target() == "gateway_risk::ban_reload" {
            let Some(task) = tokio::task::try_id() else {
                return;
            };
            if let Some(t) = self
                .0
                .lock()
                .values_mut()
                .find(|t| t.ban_task == Some(task))
            {
                t.ban_reload = Some(true);
            }
            return;
        }
        let Some(phase) = e.metadata().target().strip_prefix("gateway_dispatch::") else {
            return;
        };
        let mut f = Fields::default();
        e.record(&mut f);
        // Batch, lease and commit events carry other identities. They are not
        // phases of one request, and would all collide on the empty ID.
        if f.request_id.is_empty() {
            return;
        }
        self.mark(std::mem::take(&mut f.request_id), phase, now, f);
    }
}

// The first hop receives the real serialized request; delay only AFTER receipt.
// cli-replay echo supplies the protocol frames and terminal usage for both paths.
async fn upstream(pg: &TestPg, probe: Probe) -> tokio::task::JoinHandle<()> {
    let port: u16 = env::var("DISPATCH_REPLAY_PORT").unwrap().parse().unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let router = Router::new().route(
        "/{*endpoint}",
        post(move |uri: axum::http::Uri, body: bytes::Bytes| {
            let now = Instant::now();
            let txt = std::str::from_utf8(&body).unwrap();
            let pos = txt.find("bench-").expect("correlation marker");
            let id = txt[pos..pos + 12].to_owned();
            probe.mark(id.clone(), "wire", now, Fields::default());
            probe.0.lock().get_mut(&id).unwrap().endpoint = uri.path().to_owned();
            let eof = probe.clone();
            let client = http.clone();
            async move {
                sleep(Duration::from_millis(5)).await;
                let res = client
                    .post(format!("http://127.0.0.1:{port}/v1/messages"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                let ct = res.headers()[header::CONTENT_TYPE].clone();
                let status = res.status();
                let tail = futures_util::stream::once(async move {
                    eof.mark(id, "upstream_eof", Instant::now(), Fields::default());
                    Ok::<_, reqwest::Error>(bytes::Bytes::new())
                });
                (
                    status,
                    [(header::CONTENT_TYPE, ct)],
                    Body::from_stream(res.bytes_stream().chain(tail)),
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
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() })
}

#[track_caller]
fn us(t: Instant, start: Instant) -> u64 {
    t.checked_duration_since(start).unwrap().as_micros() as u64
}

async fn one(
    app: Router,
    probe: Probe,
    i: usize,
    start: Instant,
    offer: Instant,
    board: Option<Board>,
) -> serde_json::Value {
    let id = format!("bench-{i:06}");
    let stream = i % 5 != 0;
    let payload = json!({"model":"claude-sonnet-4-6","max_tokens":64,"stream":stream,
            "messages":[{"role":"user","content":id}]})
    .to_string();
    let req = Request::post("/v1/messages")
        .header("x-api-key", KEY)
        .header("content-type", "application/json")
        .header("x-request-id", &id)
        .body(Body::from(payload.clone()))
        .unwrap();
    let ingress = Instant::now();
    let release = if let Some(b) = board.clone() {
        let op = uuid::Uuid::new_v4().to_string();
        let p = b.admit(op, &id, i % 3 == 0, &payload).await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let trigger = if b.on_eof {
            probe.0.lock().entry(id.clone()).or_default().eof = Some(tx);
            None
        } else {
            Some(tx)
        };
        let rid = id.clone();
        let task = tokio::spawn(async move {
            timeout(Duration::from_secs(12), rx)
                .await
                .expect("ambiguous execution remains held")
                .expect("release signal");
            let before = Instant::now();
            let peak = b.release(&p, &rid).await.unwrap().max(p.backlog);
            (p, peak, us(Instant::now(), before))
        });
        Some((trigger, task))
    } else {
        None
    };
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let ingress_id = response.headers()["x-kin-ingress-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let mut body = response.into_body();
    let mut buf = Vec::new();
    let mut token = None;
    while let Some(frame) = body.frame().await {
        if let Ok(bytes) = frame.unwrap().into_data() {
            buf.extend_from_slice(&bytes);
            if stream && token.is_none() && String::from_utf8_lossy(&buf).contains("\"text_delta\"")
            {
                token = Some(Instant::now());
            }
        }
    }
    let end = Instant::now();
    let text = String::from_utf8(buf).unwrap();
    let coordination = if let (Some(b), Some((trigger, task))) = (board, release) {
        // A local pool rejection has no upstream body and will never signal EOF.
        // Do not infer a refund from an ambiguous timeout or transport error.
        let rejected =
            status == StatusCode::TOO_MANY_REQUESTS && text.contains("pool_overloaded") && {
                let timelines = probe.0.lock();
                timelines
                    .get(&ingress_id)
                    .is_some_and(|t| !t.marks.contains_key("handoff"))
                    && timelines
                        .get(&id)
                        .is_none_or(|t| !t.marks.contains_key("wire"))
            };
        let trigger = trigger.or_else(|| {
            if rejected {
                probe.0.lock().get_mut(&id)?.eof.take()
            } else {
                None
            }
        });
        if let Some(tx) = trigger {
            tx.send(()).expect("release listener");
        }
        let (p, peak, latency) = task.await.unwrap();
        let peak = b.terminal(&p, &id, rejected).await.unwrap().max(peak);
        if rejected {
            b.await_rejection(&p).await.unwrap();
        }
        json!({"receipt":p.receipt,"match":p.matching,"wait":p.wait,
            "slot":p.slot,"release":latency,"backlog":peak})
    } else {
        json!({})
    };
    assert!(status.is_success(), "{id} {status} {text}");
    if stream {
        let mut echo = String::new();
        for line in text.lines().filter_map(|l| l.strip_prefix("data: ")) {
            let event = serde_json::from_str::<serde_json::Value>(line).unwrap();
            if let Some(s) = event["delta"]["text"].as_str() {
                echo.push_str(s);
            }
        }
        assert!(
            echo.ends_with(&id) && token.is_some() && text.contains("message_stop"),
            "{id} {echo}"
        );
    } else {
        assert!(text.contains(&id));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["stop_reason"],
            "end_turn"
        );
    }
    let t = probe.0.lock().remove(&ingress_id).unwrap();
    let mut m = t.marks;
    m.extend(probe.0.lock().remove(&id).unwrap().marks);
    assert_eq!(m.len(), 16, "{m:?}");
    assert!(m["wire"] <= m["upstream_eof"] && m["upstream_eof"] <= end);
    assert!(
        ingress <= m["pg_start"]
            && m["pg_end"] <= m["scheduler_start"]
            && m["scheduler_end"] <= m["handoff"]
            && m["handoff"] <= m["wire"]
            && m["wire"] <= token.unwrap_or(end)
    );
    let mut row = json!({"id":id,"ingress_id":ingress_id,"stream":stream,"ingress":us(ingress,start),
        "offer_delay":us(ingress,offer),"offered_wire":us(m["wire"],offer),
        "upstream_eof":us(m["upstream_eof"],ingress),
        "pg":us(m["pg_end"],m["pg_start"]),"sched":us(m["scheduler_end"],m["scheduler_start"]),
        "decide":t.decide_us,"queue":1000*t.queue_ms,"handoff":us(m["handoff"],ingress),
        "wire":us(m["wire"],ingress),"token":token.map(|x|us(x,ingress)),"end":us(end,ingress)});
    row.as_object_mut()
        .unwrap()
        .extend(coordination.as_object().unwrap().clone());
    row
}

async fn reconcile(pg: &TestPg, n: usize, engine: Option<&SchedulerEngine>) {
    let db = pg.pool.get().await.unwrap();
    for tick in 0..300 {
        let r = db
            .query_one(
                "SELECT requests, quota_requests_used,
            (SELECT count(*) FROM billing_applied_ops),(SELECT count(*) FROM request_quota_holds),
            (SELECT count(*) FROM usage_logs WHERE status=200),
            (SELECT count(DISTINCT request_id) FROM request_attempts),
            (SELECT count(*) FROM request_attempts) FROM api_keys WHERE id='ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        let totals: Vec<i64> = (0..7).map(|i| r.get(i)).collect();
        let x = n as i64;
        if totals == [x, x, x, 0, x, x, x] && engine.is_none_or(|e| e.health().active_leases == 0) {
            return;
        }
        if tick == 299 {
            panic!(
                "requests/used/ops/holds/usage/attempts/rows {totals:?} expected {n}, active {}",
                engine.map_or(0, |e| e.health().active_leases)
            );
        }
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlimited_ingress_keeps_caller_id_out_of_leases_and_logs() {
    let Some(pg) = TestPg::open("unlimited").await else {
        return;
    };
    let (finish, rx) = tokio::sync::watch::channel(false);
    let upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let stream = gated_sse_body(rx.clone());
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], stream) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    seed_e2e_pg(
        &pg.pool,
        KEY,
        &format!("http://{}", listener.local_addr().unwrap()),
    )
    .await;
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let tmp = TempDir::new("unlimited");
    let (app, mut wired, engine) = wired_app(&tmp.path, pg.url.clone(), pg.schema.clone()).await;
    let request = || {
        Request::post("/v1/messages")
        .header("x-api-key", KEY)
        .header("x-request-id", "repeat")
        .header("x-kin-ingress-id", "untrusted")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hello"}]}"#))
        .unwrap()
    };
    let mut ids = Vec::new();
    let mut responses = Vec::new();
    for _ in 0..2 {
        let resp = timeout(Duration::from_secs(6), app.clone().oneshot(request()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-request-id"], "repeat");
        let id = resp.headers()["x-kin-ingress-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        ids.push(id);
        responses.push(resp);
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(engine.health().active_leases, 2);
    finish.send_replace(true);
    for resp in responses {
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("message_stop"));
    }
    // EOF goes out before the lease release and the log write, so wait for both.
    timeout(Duration::from_secs(5), async {
        loop {
            wired
                .store
                .logs
                .flush_pending(Duration::from_secs(5))
                .await
                .unwrap();
            let count: i64 = pg.pool.get().await.unwrap().query_one(
                "SELECT count(DISTINCT request_id) FROM usage_logs JOIN request_attempts USING(request_id)
                 WHERE request_id=ANY($1)", &[&ids]
            ).await.unwrap().get(0);
            if count == 2 && engine.health().active_leases == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both streams must release their lease and write a usage log");
    wired.stop_background_jobs();
    task.abort();
    drop(wired);
    pg.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated durable PG/Redis and local cli-replay echo"]
async fn dispatch_bench() {
    let probe = Probe::default();
    tracing_subscriber::registry()
        .with(
            probe.clone().with_filter(
                tracing_subscriber::filter::Targets::new()
                    .with_target("gateway_dispatch", tracing::Level::DEBUG),
            ),
        )
        .init();
    let pg = TestPg::open("dispatch").await.expect("test PG");
    let up = upstream(&pg, probe.clone()).await;
    prepare(&pg).await;
    run_bench(pg, probe, up).await;
}

async fn prepare(pg: &TestPg) {
    // The minimal single-request fixture otherwise aborts auth refresh transactions
    // on missing scheduler_pools and makes evidence writes fail under load.
    pg.pool
        .get()
        .await
        .unwrap()
        .batch_execute(concat!(
            include_str!("../../../../../migrations/008_scheduler_center.sql"),
            include_str!("../../../../../migrations/020_refusal_evidence_logs.sql"),
            include_str!("../../../../../migrations/023_evidence_files.sql")
        ))
        .await
        .unwrap();
    pg.pool.get().await.unwrap().batch_execute(
        "UPDATE api_keys SET quota_requests=100000, quota_requests_used=0, max_concurrency=16, rpm=20000;
         CREATE TABLE IF NOT EXISTS billing_applied_ops (
            op_id TEXT PRIMARY KEY, api_key_id TEXT NOT NULL, applied_at TEXT NOT NULL
         )").await.unwrap();
}
async fn run_bench(pg: TestPg, probe: Probe, up: tokio::task::JoinHandle<()>) {
    let dir = TempDir::new("dispatch");
    let (app, _wired, engine) = wired_app(&dir.path, pg.url.clone(), pg.schema.clone()).await;
    let number = |key, default| {
        env::var(key)
            .map(|v| v.parse::<usize>().unwrap())
            .unwrap_or(default)
    };
    let burst = number("DISPATCH_BURST", 6);
    let interval = number("DISPATCH_INTERVAL_MS", 100);
    let count = number("DISPATCH_COUNT", 84);
    let mode = env::var("DISPATCH_MODE").unwrap_or_else(|_| "base".to_owned());
    let board = if mode == "base" {
        None
    } else {
        let b = Board::open(pg.pool.clone(), &pg.schema, &mode)
            .await
            .unwrap();
        b.init().await.unwrap();
        Some(b)
    };
    let worker = board.as_ref().map(Board::projector);
    let warm = 30;
    for (offset, n) in [(0, warm), (warm, count)] {
        let (burst, interval) = if offset == 0 {
            (2, 80)
        } else {
            (burst, interval)
        };
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        let mut rows = Vec::new();
        for i in 0..n {
            let offer = start + Duration::from_millis((i / burst * interval) as u64);
            if i % burst == 0 {
                tokio::time::sleep_until(offer.into()).await;
            }
            while tasks.len() >= 12 {
                rows.push(tasks.join_next().await.unwrap().unwrap());
            }
            tasks.spawn(one(
                app.clone(),
                probe.clone(),
                i + offset,
                start,
                offer,
                board.clone(),
            ));
        }
        while let Some(res) = tasks.join_next().await {
            rows.push(res.unwrap());
        }
        let last_body = rows
            .iter()
            .map(|r| r["ingress"].as_u64().unwrap() + r["end"].as_u64().unwrap())
            .max()
            .unwrap();
        let returned = start + Duration::from_micros(last_body);
        reconcile(&pg, offset + n, Some(&engine)).await;
        if let Some(b) = &board {
            assert!(!worker.as_ref().unwrap().is_finished());
            b.verify(offset + n, &mut rows).await.unwrap();
        }
        assert!(probe.0.lock().is_empty());
        if offset > 0 {
            let drain = us(Instant::now(), returned);
            println!(
                "DISPATCH {}",
                json!({"mode":mode,"burst":burst,"interval_ms":interval,
                "on_eof":board.as_ref().is_some_and(|b|b.on_eof),
                "rows":rows,"drain":drain,"billing":billing(&pg).await})
            );
        }
    }
    up.abort();
    if let Some(worker) = worker {
        worker.abort();
        let _ = worker.await;
    }
    if let Some(b) = board {
        b.cleanup().await.unwrap();
    }
    pg.cleanup().await;
}

async fn billing(pg: &TestPg) -> serde_json::Value {
    let billing:String=pg.pool.get().await.unwrap().query_one(
                "SELECT json_build_object(
                  'key',(SELECT row_to_json(k) FROM (SELECT id, quota_requests_used, requests, tokens_in, tokens_out, quota_used FROM api_keys WHERE id='ak_e2e_1') k),
                  'usage',(SELECT row_to_json(a) FROM (SELECT api_key_id,count(*) total_logs,
                    count(*) FILTER(WHERE status=200) ok_logs,sum(input_tokens) sum_tokens_in,
                    sum(output_tokens) sum_tokens_out,sum(coalesce(actual_cost,total_cost*coalesce(rate_multiplier,1),0)) sum_cost
                    FROM usage_logs GROUP BY api_key_id) a))::text",&[]).await.unwrap().get(0);
    serde_json::from_str(&billing).unwrap()
}
