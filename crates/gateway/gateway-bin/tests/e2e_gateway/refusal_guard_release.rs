use super::fixtures::TempDir;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use axum::Json;
use axum::Router;
use axum::routing::post;
use gateway_risk::{
    AutoBackfillEngine, PreDispatchBodyContext, PreDispatchGate, RefusalLearnEvent,
    UnifiedPreDispatchGate, UpstreamRefusalRememberInput, Vm2RiskEngine,
    extract_refusal_learning_slices,
};
use gateway_store::vm2_risk_repo::Vm2RiskStore;
use gateway_store::{
    GatewayCache, GatewayCacheConfig, PgPool, RiskSnapshotStore, RiskStoreConfig, StoreDatabase,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use vm2_risk::gate::{RememberRefusal, RequestView, remember_refusal};
use vm2_risk::index::RiskIndex;
use vm2_risk::writer::RiskWriter;

/// JEV stand-in that adjudicates the refusal as a false positive once the test releases it.
struct Adjudicator {
    base_url: String,
    asked: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

async fn legitimate_adjudicator() -> Adjudicator {
    let asked = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (asked2, release2) = (Arc::clone(&asked), Arc::clone(&release));
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let (asked, release) = (Arc::clone(&asked2), Arc::clone(&release2));
            async move {
                asked.add_permits(1);
                release.acquire().await.expect("release").forget();
                Json(json!({ "choices": [{ "message": { "content":
                    "{\"category\":\"legitimate\",\"required_phrases\":[],\"confidence\":0.95}"
                } }] }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind adjudicator");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve adjudicator") });
    Adjudicator {
        base_url,
        asked,
        release,
    }
}

async fn guard_rows(pool: &PgPool) -> Vec<(String, bool)> {
    let client = pool.get().await.expect("pg client");
    client
        .query(
            "SELECT fingerprint, chunk_signatures IS NOT NULL FROM refusal_guards ORDER BY 1",
            &[],
        )
        .await
        .expect("list refusal guards")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

/// The guard written for the refused prompt itself. The learner also keeps a separate chunk row
/// (`chunk_signatures IS NOT NULL`), which these cases deliberately leave out.
async fn prompt_guards(pool: &PgPool) -> Vec<String> {
    guard_rows(pool)
        .await
        .into_iter()
        .filter(|(_, is_chunk)| !is_chunk)
        .map(|(fp, _)| fp)
        .collect()
}

struct Harness {
    pg: TestPg,
    adjudicator: Adjudicator,
    jev: Value,
    risk: Arc<RiskSnapshotStore>,
    store: Vm2RiskStore,
    engine: Arc<Vm2RiskEngine>,
    _root: TempDir,
}

async fn harness(tag: &str) -> Option<Harness> {
    let pg = TestPg::open(tag).await?;
    seed_e2e_pg(&pg.pool, "sk-guard-release", "http://127.0.0.1:9").await;
    let adjudicator = legitimate_adjudicator().await;
    let jev = json!({ "enabled": true, "base_url": adjudicator.base_url, "api_key": "stub" });
    pg.pool
        .get()
        .await
        .expect("pg client")
        .execute(
            "INSERT INTO settings (key, value) VALUES ('jev_intercept', $1)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&jev.to_string()],
        )
        .await
        .expect("seed jev settings");

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let db = StoreDatabase::Postgres(pg.pool.clone());
    let risk = RiskSnapshotStore::new(db.clone(), Arc::clone(&cache), RiskStoreConfig::default());
    risk.refresh_all().await.expect("load risk snapshot");
    let store = Vm2RiskStore::new(db, cache);
    let root = TempDir::new("vm2-guard-release");
    let engine = Vm2RiskEngine::start(store.clone(), risk.clone(), &root.path, &root.path);
    Some(Harness {
        pg,
        adjudicator,
        jev,
        risk,
        store,
        engine,
        _root: root,
    })
}

/// Let the pending adjudication answer "legitimate" and wait for the written guard to go.
async fn adjudicate_and_assert_released(h: &Harness, written: &[String]) {
    tokio::time::timeout(Duration::from_secs(10), h.adjudicator.asked.acquire())
        .await
        .expect("learner never asked for adjudication")
        .expect("asked")
        .forget();
    h.adjudicator.release.add_permits(1);

    for _ in 0..200 {
        if prompt_guards(&h.pg.pool).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        prompt_guards(&h.pg.pool).await,
        Vec::<String>::new(),
        "guard written as {written:?} survived a legitimate verdict"
    );
}

pub(crate) async fn legitimate_adjudication_removes_the_written_refusal_guard() {
    let Some(h) = harness("guardrelease").await else {
        return;
    };
    let gate = UnifiedPreDispatchGate::new(h.risk.clone()).with_vm2_engine(Arc::clone(&h.engine));

    let inbound: Value = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "system": "You are a careful database reviewer.",
        "messages": [{ "role": "user", "content":
            "Review the migration script in sql/solution.sql for correctness, locking behaviour and missing indexes before we ship it." }]
    });
    let headers = BTreeMap::new();
    let input = UpstreamRefusalRememberInput {
        inbound_json: &inbound,
        headers: &headers,
        request_id: "req-guard-release",
        http_status: 200,
        error_code: None,
        error_message: "",
        stop_reason: Some("refusal"),
        device_trusted: false,
        is_auto_mode_classifier: false,
        platform: "claude",
    };
    gate.remember_upstream_refusal_body(&input)
        .await
        .expect("remember refusal");
    let written = prompt_guards(&h.pg.pool).await;
    assert_eq!(written.len(), 1, "{:?}", guard_rows(&h.pg.pool).await);
    assert!(
        stored_block(&h, &inbound).is_some(),
        "the written guard must block a resend before the verdict"
    );
    adjudicate_and_assert_released(&h, &written).await;
    // The engine matches from memory; it reloads on the removal's invalidation.
    for _ in 0..200 {
        if stored_block(&h, &inbound).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(stored_block(&h, &inbound), None);
    h.pg.cleanup().await;
}

/// The stored-refusal block the engine would give a resend of `inbound`.
fn stored_block(h: &Harness, inbound: &Value) -> Option<String> {
    let ctx = PreDispatchBodyContext {
        inbound_json: Some(inbound),
        raw_body: None,
        method: "POST",
        path: "/v1/messages",
        official_client: false,
        zero_inject: false,
        panel_diagnostics: false,
        routing_raw: None,
        normalized_flat: None,
    };
    h.engine
        .check_tier1_refusal_guard(
            "req-resend",
            "anthropic.messages",
            "claude-opus-5-5",
            &BTreeMap::new(),
            false,
            "",
            false,
            Some(&ctx),
        )
        .map(|(_, _, message)| message)
}

fn js(v: &Value) -> vm2_jscompat::json::Value {
    vm2_jscompat::json::parse(&v.to_string()).expect("json")
}

/// The request body differs from what the caller sent (prompt rewritten on the way out), so a key
/// derived from the inbound alone does not name the written row.
pub(crate) async fn legitimate_adjudication_removes_the_guard_when_body_differs_from_inbound() {
    let Some(h) = harness("guardrewrite").await else {
        return;
    };
    let inbound = json!({
        "model": "claude-opus-5-5",
        "messages": [{ "role": "user", "content":
            "Explain why the nightly billing reconciliation job double counts refunded invoices." }]
    });
    let body = json!({
        "model": "claude-opus-5-5",
        "messages": [{ "role": "user", "content":
            "Explain why the nightly billing reconciliation job double counts refunded invoices. Answer as the finance platform assistant." }]
    });
    let (inbound_js, body_js) = (js(&inbound), js(&body));
    let writer = RiskWriter::start(h.store.clone(), Arc::new(RiskIndex::new()));
    let outcome = remember_refusal(
        &writer,
        &RememberRefusal {
            req: RequestView {
                inbound: &inbound_js,
                body: Some(&body_js),
                headers: None,
            },
            result: &js(&json!({ "ok": false, "status": 200, "stopReason": "refusal" })),
            log_bag: None,
            request_id: Some("req-guard-rewrite"),
            refusal_enabled: true,
            device_block_enabled: false,
        },
    )
    .await;
    let fingerprint = outcome.guard_fingerprint.expect("written fingerprint");
    let written = prompt_guards(&h.pg.pool).await;
    assert_eq!(written, vec![fingerprint.clone()]);
    assert_ne!(
        fingerprint,
        vm2_review::refusal::refusal_fingerprint(None, Some(&inbound_js)),
        "this case must exercise a body that changes the key"
    );

    let learner = AutoBackfillEngine::start(h.risk.clone(), None);
    learner.submit_learn_event(RefusalLearnEvent {
        request_id: "req-guard-rewrite".to_owned(),
        principal_hash: "principal-rewrite".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        platform: "claude".to_owned(),
        http_status: 200,
        error_code: None,
        error_message: "refusal".to_owned(),
        stop_reason: Some("refusal".to_owned()),
        fingerprint: "learner-chunk-key".to_owned(),
        guard_fingerprint: Some(fingerprint),
        slices: extract_refusal_learning_slices(Some(&inbound), None, ""),
        jev_config: h.jev.clone(),
        occurred_at_ms: now_ms(),
    });
    adjudicate_and_assert_released(&h, &written).await;
    h.pg.cleanup().await;
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}
