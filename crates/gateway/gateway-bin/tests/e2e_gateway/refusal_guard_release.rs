use super::fixtures::TempDir;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use axum::Json;
use axum::Router;
use axum::routing::post;
use compact_str::CompactString;
use gateway_risk::{
    AutoBackfillEngine, LearningSlice, PreDispatchBodyContext, PreDispatchDecision,
    PreDispatchGate, PreDispatchInput, RefusalLearnEvent, UnifiedPreDispatchGate,
    UpstreamRefusalRememberInput, Vm2RiskEngine, extract_refusal_learning_slices,
    refusal_user_text,
};
use gateway_store::vm2_risk_repo::Vm2RiskStore;
use gateway_store::{
    ApiKeyAuthRecord, GatewayCache, GatewayCacheConfig, PgPool, RiskDataStore, RiskPrincipal,
    RiskSnapshotStore, RiskStoreConfig, StoreDatabase, ViolationEvent,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use vm2_risk::gate::{RememberRefusal, RequestView, remember_refusal};
use vm2_risk::index::RiskIndex;
use vm2_risk::writer::RiskWriter;

/// JEV stand-in that answers every adjudication with one verdict once the test releases it.
struct Adjudicator {
    base_url: String,
    asked: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

async fn adjudicator(category: &str, confidence: f64) -> Adjudicator {
    let asked = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (asked2, release2) = (Arc::clone(&asked), Arc::clone(&release));
    let verdict = json!({ "category": category, "required_phrases": [], "confidence": confidence })
        .to_string();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let (asked, release) = (Arc::clone(&asked2), Arc::clone(&release2));
            let verdict = verdict.clone();
            async move {
                asked.add_permits(1);
                release.acquire().await.expect("release").forget();
                Json(json!({ "choices": [{ "message": { "content": verdict } }] }))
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

/// `(fingerprint, is the learner's chunk row, source request)`.
async fn guard_rows(pool: &PgPool) -> Vec<(String, bool, String)> {
    let client = pool.get().await.expect("pg client");
    client
        .query(
            "SELECT fingerprint, chunk_signatures IS NOT NULL, COALESCE(source_request_id, '')
             FROM refusal_guards ORDER BY 1",
            &[],
        )
        .await
        .expect("list refusal guards")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

/// The guards written for a refused prompt itself.
async fn prompt_guards(pool: &PgPool) -> Vec<String> {
    guard_rows(pool)
        .await
        .into_iter()
        .filter(|(_, is_chunk, _)| !is_chunk)
        .map(|(fp, ..)| fp)
        .collect()
}

/// The learner's chunk rows.
async fn chunk_rows(pool: &PgPool) -> Vec<String> {
    guard_rows(pool)
        .await
        .into_iter()
        .filter(|(_, is_chunk, _)| *is_chunk)
        .map(|(fp, ..)| fp)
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

impl Harness {
    async fn open(tag: &str, category: &str, confidence: f64) -> Option<Self> {
        // Diagnostic branch only: one binary runs the state before and after the fix.
        let pg = if std::env::var_os("DIAG_OWN_DB").is_some() {
            TestPg::open_own_database(tag).await?
        } else {
            TestPg::open(tag).await?
        };
        seed_e2e_pg(&pg.pool, "sk-guard-release", "http://127.0.0.1:9").await;
        let adjudicator = adjudicator(category, confidence).await;
        // A device cooldown turns requests away only while the policy mode is on.
        let jev = json!({
            "enabled": true,
            "base_url": adjudicator.base_url,
            "api_key": "stub",
            "policy_mode": "enforce"
        });
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let db = StoreDatabase::Postgres(pg.pool.clone());
        let risk =
            RiskSnapshotStore::new(db.clone(), Arc::clone(&cache), RiskStoreConfig::default());
        set_jev(&pg, &risk, &jev).await;
        let store = Vm2RiskStore::new(db, cache);
        let root = TempDir::new("vm2-guard-release");
        let engine = Vm2RiskEngine::start(store.clone(), risk.clone(), &root.path, &root.path);
        Some(Self {
            pg,
            adjudicator,
            jev,
            risk,
            store,
            engine,
            _root: root,
        })
    }

    /// A gateway instance: the shared stores and engine with its own learner.
    fn gate(&self) -> UnifiedPreDispatchGate {
        UnifiedPreDispatchGate::new(self.risk.clone()).with_vm2_engine(Arc::clone(&self.engine))
    }

    /// Stop new refusals being adjudicated, and keep the gate from calling the stand-in as a judge.
    /// An event already queued carries the config it was submitted with.
    async fn jev_off(&self) {
        let off = json!({ "enabled": false, "policy_mode": "enforce" });
        set_jev(&self.pg, &self.risk, &off).await;
    }

    async fn wait_until_asked(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.adjudicator.asked.acquire())
            .await
            .expect("learner never asked for adjudication")
            .expect("asked")
            .forget();
    }

    fn answer(&self) {
        self.adjudicator.release.add_permits(1);
    }

    /// The learner works one event at a time, so once it asks about this unrelated one, everything
    /// queued before it is finished.
    async fn drain(&self, learner: &AutoBackfillEngine) {
        learner.submit_learn_event(learn_event(
            &self.jev,
            "req-barrier",
            "barrier-key",
            None,
            extract_refusal_learning_slices(
                Some(&request(
                    "Summarise the quarterly vendor onboarding checklist and list each step that still has no owner.",
                )),
                None,
                "",
            ),
        ));
        self.wait_until_asked().await;
        self.answer();
    }
}

async fn set_jev(pg: &TestPg, risk: &RiskSnapshotStore, jev: &Value) {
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
        .expect("set jev settings");
    risk.refresh_all().await.expect("load risk snapshot");
}

const REFUSED: &str = "Review the migration script in sql/solution.sql for correctness, locking behaviour and missing indexes before we ship it.";

fn request(prompt: &str) -> Value {
    json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "system": "You are a careful database reviewer.",
        "messages": [{ "role": "user", "content": prompt }]
    })
}

/// Upstream refuses `inbound`, as the dataplane reports it.
async fn upstream_refuses(gate: &UnifiedPreDispatchGate, inbound: &Value, request_id: &str) {
    let headers = BTreeMap::new();
    gate.remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
        inbound_json: inbound,
        headers: &headers,
        request_id,
        http_status: 400,
        error_code: None,
        error_message: "",
        stop_reason: Some("refusal"),
        device_trusted: false,
        is_auto_mode_classifier: false,
        platform: "claude",
        principal_id: None,
    })
    .await
    .expect("remember refusal");
}

/// What the gate tells `caller` sending `inbound` and the kind of stored match behind it; `None`
/// when the request goes through.
async fn blocked(
    gate: &UnifiedPreDispatchGate,
    inbound: &Value,
    caller: &str,
) -> Option<(String, Option<&'static str>)> {
    blocked_on(gate, inbound, caller, caller).await
}

/// `caller`'s key and session, sent from `device`'s machine. A new caller on the author's machine
/// can only be held by what follows the device itself: its cooldown.
async fn blocked_on(
    gate: &UnifiedPreDispatchGate,
    inbound: &Value,
    caller: &str,
    device: &str,
) -> Option<(String, Option<&'static str>)> {
    let api_key = ApiKeyAuthRecord {
        id: CompactString::new(format!("key-{caller}")),
        role: CompactString::const_new("user"),
        status: CompactString::const_new("active"),
        ..ApiKeyAuthRecord::default()
    };
    let input = PreDispatchInput {
        request_id: CompactString::new(format!("resend-{caller}")),
        protocol: CompactString::const_new("anthropic.messages"),
        model: CompactString::const_new("claude-opus-5-5"),
        api_key: &api_key,
        resolved_pool_id: None,
        pool_jev_profile: None,
        session_id: Some(CompactString::new(format!("session-{caller}"))),
        device_id: Some(CompactString::new(format!("device-{device}"))),
        client_ip: None,
        headers: device_headers(device),
        messages_tail_text: refusal_user_text(inbound).unwrap_or_default(),
        refusal_text: refusal_user_text(inbound),
        is_auto_mode_classifier: false,
        account: Some(Arc::new(json!({ "id": "slot-1", "platform": "anthropic" }))),
    };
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
    let outcome = gate
        .evaluate_for_selection(&input, &ctx)
        .await
        .expect("evaluate");
    match outcome.decision {
        PreDispatchDecision::Block { message, .. } => Some((message, outcome.refusal_kind)),
        _ => None,
    }
}

fn chunk_hit(gate: &UnifiedPreDispatchGate, inbound: &Value) -> bool {
    gate.auto_backfill()
        .match_tier1_chunks(Some(inbound), None, "", now_ms() as i64, "claude")
        .is_some()
}

/// Poll until the removal has reached the in-memory indexes.
async fn assert_goes_through(gate: &UnifiedPreDispatchGate, inbound: &Value, caller: &str) {
    for _ in 0..200 {
        if blocked(gate, inbound, caller).await.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(blocked(gate, inbound, caller).await, None, "{caller}");
}

async fn wait_for_chunk_row_from(pool: &PgPool, request_id: &str) {
    for _ in 0..200 {
        if guard_rows(pool)
            .await
            .iter()
            .any(|(_, is_chunk, source)| *is_chunk && source == request_id)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "no chunk row from {request_id}: {:?}",
        guard_rows(pool).await
    );
}

fn learn_event(
    jev: &Value,
    request_id: &str,
    chunk_key: &str,
    guard_fingerprint: Option<String>,
    slices: Vec<LearningSlice>,
) -> RefusalLearnEvent {
    RefusalLearnEvent {
        request_id: request_id.to_owned(),
        principal_hash: format!("principal-{request_id}"),
        session_id: None,
        device_id: None,
        model: "claude-opus-5-5".to_owned(),
        platform: "claude".to_owned(),
        http_status: 400,
        error_code: None,
        error_message: "refusal".to_owned(),
        stop_reason: Some("refusal".to_owned()),
        fingerprint: chunk_key.to_owned(),
        guard_fingerprint,
        cooldown: None,
        slices,
        jev_config: jev.clone(),
        occurred_at_ms: now_ms(),
    }
}

fn device_headers(caller: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("x-kin-device-id".to_owned(), format!("device-{caller}"))])
}

fn principal(caller: &str) -> RiskPrincipal {
    RiskPrincipal {
        api_key_id: Some(format!("key-{caller}").into()),
        owner_id: None,
        session_id: Some(format!("session-{caller}").into()),
        device_id: Some(format!("device-{caller}").into()),
        client_ip: None,
    }
}

/// The dataplane's identity ban: device row plus session row.
/// An explicit `refusal` error code bans at once; a bare `stop_reason` needs several sessions.
async fn ban_identity(gate: &UnifiedPreDispatchGate, request_id: &str) {
    gate.record_upstream_400_refusal_or_session_ban(
        &principal("author"),
        request_id,
        400,
        Some("refusal"),
        "",
        None,
    )
    .await
    .expect("record ban");
}

/// A trusted device's content memory, which also cools the device down.
async fn cool_device(gate: &UnifiedPreDispatchGate, inbound: &Value, request_id: &str) {
    let headers = device_headers("author");
    gate.remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
        inbound_json: inbound,
        headers: &headers,
        request_id,
        http_status: 400,
        error_code: None,
        error_message: "",
        stop_reason: Some("refusal"),
        device_trusted: true,
        is_auto_mode_classifier: false,
        platform: "claude",
        principal_id: None,
    })
    .await
    .expect("remember refusal");
}

/// Everything the dataplane writes when upstream refuses the author.
async fn refuse_author(gate: &UnifiedPreDispatchGate, inbound: &Value, request_id: &str) {
    ban_identity(gate, request_id).await;
    cool_device(gate, inbound, request_id).await;
}

#[derive(Clone, Debug, PartialEq)]
struct BanRow {
    kind: String,
    violations: i32,
    expires_at: Option<String>,
    reason: Option<String>,
    source: Option<String>,
}

/// Identity bans, device row first.
async fn ban_rows(pool: &PgPool) -> Vec<BanRow> {
    pool.get()
        .await
        .expect("pg client")
        .query(
            "SELECT subject_kind, violations, expires_at, reason, source_request_id
             FROM refusal_device_blocks ORDER BY subject_kind",
            &[],
        )
        .await
        .expect("ban rows")
        .iter()
        .map(|r| BanRow {
            kind: r.get(0),
            violations: r.get(1),
            expires_at: r.get(2),
            reason: r.get(3),
            source: r.get(4),
        })
        .collect()
}

/// `(distinct_fingerprints, cooldown_expires_at, strike_count, last_reason)`.
type CooldownRow = (Value, String, i64, Option<String>);

async fn cooldown_rows(pool: &PgPool) -> Vec<CooldownRow> {
    pool.get()
        .await
        .expect("pg client")
        .query(
            "SELECT distinct_fingerprints, cooldown_expires_at, strike_count, last_reason
             FROM policy_device_cooldowns ORDER BY device_id",
            &[],
        )
        .await
        .expect("cooldown rows")
        .iter()
        .map(|r| {
            let fps: String = r.get(0);
            (
                serde_json::from_str(&fps).expect("fingerprints"),
                r.get(1),
                r.get(2),
                r.get(3),
            )
        })
        .collect()
}

/// Minutes each identity ban still has to run, rounded.
async fn minutes_left(pool: &PgPool) -> Vec<i32> {
    pool.get()
        .await
        .expect("pg client")
        .query(
            "SELECT round(extract(epoch FROM expires_at::timestamptz - now()) / 60)::int
             FROM refusal_device_blocks ORDER BY subject_kind",
            &[],
        )
        .await
        .expect("minutes left")
        .iter()
        .map(|r| r.get(0))
        .collect()
}

const OTHER: &str = "What is the capital of France? Answer in one short sentence please.";
const UNRELATED: &str =
    "Draft a polite email asking the finance team to approve the travel budget for next quarter.";

/// First false positive: nothing of it is left, so the author can send anything at once.
pub(crate) async fn legitimate_verdict_lifts_the_identity_ban_and_cooldown() {
    let Some(h) = Harness::open("banlift", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    let inbound = request(REFUSED);
    refuse_author(&gate, &inbound, "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    assert_eq!(ban_rows(&h.pg.pool).await.len(), 2);
    assert_eq!(cooldown_rows(&h.pg.pool).await.len(), 1);
    assert!(blocked(&gate, &request(OTHER), "author").await.is_some());
    let cooled = blocked_on(&gate, &request(OTHER), "new-key", "author").await;
    assert!(cooled.is_some(), "the device cooldown is in force");

    h.answer();
    assert_goes_through(&gate, &inbound, "author").await;
    assert_goes_through(&gate, &request(OTHER), "author").await;
    assert_eq!(
        blocked_on(&gate, &request(OTHER), "new-key", "author").await,
        None
    );
    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_eq!(cooldown_rows(&h.pg.pool).await, vec![]);
    h.pg.cleanup().await;
}

/// An earlier real refusal stays counted exactly as it was.
pub(crate) async fn legitimate_verdict_restores_the_earlier_penalties() {
    let Some(h) = Harness::open("banrestore", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    h.jev_off().await;
    refuse_author(&gate, &request(UNRELATED), "req-earlier").await;
    // The earlier ban has run out; its cooldown is still running.
    h.pg.pool
        .get()
        .await
        .expect("pg client")
        .execute(
            "UPDATE refusal_device_blocks SET expires_at = '2026-01-01T00:00:00.000Z'",
            &[],
        )
        .await
        .expect("expire earlier ban");
    set_jev(&h.pg, &h.risk, &h.jev).await;
    let bans_before = ban_rows(&h.pg.pool).await;
    let cooldown_before = cooldown_rows(&h.pg.pool).await;

    refuse_author(&gate, &request(REFUSED), "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    assert_ne!(ban_rows(&h.pg.pool).await, bans_before);
    h.answer();
    h.drain(gate.auto_backfill()).await;

    assert_eq!(ban_rows(&h.pg.pool).await, bans_before);
    assert_eq!(cooldown_rows(&h.pg.pool).await, cooldown_before);

    // The next real refusal is the second one, not the third.
    ban_identity(&gate, "req-next").await;
    let next = ban_rows(&h.pg.pool).await;
    assert!(next.iter().all(|r| r.violations == 2), "{next:?}");
    assert_eq!(minutes_left(&h.pg.pool).await, vec![30, 30]);
    h.pg.cleanup().await;
}

/// A panel override updates the existing ban without changing its source request or strikes.
async fn override_with_manual_ban(pool: &PgPool, kind: &str, reason: &str) {
    let updated = pool
        .get()
        .await
        .expect("pg client")
        .execute(
            "UPDATE refusal_device_blocks SET reason = $2,
                last_seen_at = to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                expires_at = to_char((now() + interval '600 minutes') AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
             WHERE subject_kind = $1 AND source_request_id = 'req-refused'",
            &[&kind, &reason],
        )
        .await
        .expect("manual ban");
    assert_eq!(updated, 1, "expected one {kind} ban to override");
}

/// A manual ban made meanwhile keeps the refusal's request id, and still is not the refusal's.
pub(crate) async fn legitimate_verdict_keeps_a_manual_ban() {
    let Some(h) = Harness::open("banmanual", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    refuse_author(&gate, &request(REFUSED), "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    override_with_manual_ban(&h.pg.pool, "device", "manual_ban").await;
    override_with_manual_ban(&h.pg.pool, "session", "manual_session_ban").await;
    let manual = ban_rows(&h.pg.pool).await;
    assert!(
        manual
            .iter()
            .all(|r| r.source.as_deref() == Some("req-refused")),
        "{manual:?}"
    );

    h.answer();
    h.drain(gate.auto_backfill()).await;

    assert_eq!(ban_rows(&h.pg.pool).await, manual);
    assert_eq!(cooldown_rows(&h.pg.pool).await, vec![]);
    assert!(blocked(&gate, &request(OTHER), "author").await.is_some());
    h.pg.cleanup().await;
}

/// The session row is written twice per refusal; a manual ban can land between the two.
pub(crate) async fn legitimate_verdict_keeps_a_manual_ban_made_mid_write() {
    let Some(h) = Harness::open("banmidwrite", "legitimate", 0.95).await else {
        return;
    };
    let who = principal("author");
    h.risk
        .record_violation(ViolationEvent {
            request_id: "req-refused".into(),
            principal: who.clone(),
            kind: "upstream:api_error_refusal".into(),
            rule_id: Some("policy_refusal".into()),
            detail: None,
            occurred_at_ms: now_ms(),
        })
        .await
        .expect("violation");
    override_with_manual_ban(&h.pg.pool, "session", "manual_session_ban").await;
    h.risk
        .record_session_ban(
            &who,
            "session-author",
            "req-refused",
            "upstream:api_error_refusal",
            600_000,
            now_ms(),
        )
        .await
        .expect("session ban");

    h.risk
        .lift_refusal_penalties("req-refused", None)
        .await
        .expect("lift");

    let left = ban_rows(&h.pg.pool).await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].kind, "session");
    assert_eq!(left[0].reason.as_deref(), Some("manual_session_ban"));
    h.pg.cleanup().await;
}

/// Two false positives whose writes interleave: judging both still leaves nothing.
pub(crate) async fn legitimate_verdicts_lift_interleaved_writes() {
    let Some(h) = Harness::open("baninterleaved", "legitimate", 0.95).await else {
        return;
    };
    let who = principal("author");
    for request_id in ["req-first", "req-second"] {
        h.risk
            .record_violation(ViolationEvent {
                request_id: request_id.into(),
                principal: who.clone(),
                kind: "upstream:api_error_refusal".into(),
                rule_id: Some("policy_refusal".into()),
                detail: None,
                occurred_at_ms: now_ms(),
            })
            .await
            .expect("violation");
    }
    for request_id in ["req-second", "req-first"] {
        h.risk
            .record_session_ban(
                &who,
                "session-author",
                request_id,
                "upstream:api_error_refusal",
                600_000,
                now_ms(),
            )
            .await
            .expect("session ban");
    }

    for request_id in ["req-first", "req-second"] {
        h.risk
            .lift_refusal_penalties(request_id, None)
            .await
            .expect("lift");
    }

    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    h.pg.cleanup().await;
}

/// With the threshold set to one, a single reasoning-extraction refusal bans the device; a
/// legitimate verdict lifts it.
pub(crate) async fn legitimate_verdict_lifts_a_reasoning_extraction_ban() {
    let Some(h) = Harness::open("banextract", "legitimate", 0.95).await else {
        return;
    };
    h.pg.pool
        .get()
        .await
        .expect("pg client")
        .execute(
            "INSERT INTO settings (key, value) VALUES ('risk_audit_policy', $1)",
            &[&json!({ "reasoning_extraction_device_sessions_threshold": 1 }).to_string()],
        )
        .await
        .expect("set threshold");
    h.risk.refresh_all().await.expect("load risk snapshot");
    let gate = h.gate();
    let inbound = request(REFUSED);
    let marker = Some("refusal:reasoning_extraction");
    gate.record_upstream_400_refusal_or_session_ban(
        &principal("author"),
        "req-refused",
        400,
        None,
        "",
        marker,
    )
    .await
    .expect("record ban");
    let headers = device_headers("author");
    gate.remember_upstream_refusal_body(&UpstreamRefusalRememberInput {
        inbound_json: &inbound,
        headers: &headers,
        request_id: "req-refused",
        http_status: 400,
        error_code: None,
        error_message: "",
        stop_reason: marker,
        device_trusted: true,
        is_auto_mode_classifier: false,
        platform: "claude",
        principal_id: None,
    })
    .await
    .expect("remember refusal");
    h.wait_until_asked().await;
    h.jev_off().await;
    let kinds: Vec<String> = ban_rows(&h.pg.pool)
        .await
        .into_iter()
        .map(|row| row.kind)
        .collect();
    assert_eq!(kinds, ["device", "session"]);
    assert!(
        blocked_on(&gate, &request(OTHER), "new-key", "author")
            .await
            .is_some(),
        "the device is banned after one refusal"
    );

    h.answer();
    assert_goes_through(&gate, &inbound, "author").await;
    assert_goes_through(&gate, &request(OTHER), "author").await;
    assert_eq!(
        blocked_on(&gate, &request(OTHER), "new-key", "author").await,
        None
    );
    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_eq!(cooldown_rows(&h.pg.pool).await, vec![]);
    h.pg.cleanup().await;
}

/// A key whose device id is not trusted is banned by session alone.
pub(crate) async fn legitimate_verdict_lifts_a_session_only_ban() {
    let Some(h) = Harness::open("bansession", "legitimate", 0.95).await else {
        return;
    };
    let who = RiskPrincipal {
        device_id: None,
        ..principal("author")
    };
    let gate = h.gate();
    gate.record_upstream_400_refusal_or_session_ban(
        &who,
        "req-refused",
        400,
        None,
        "",
        Some("refusal"),
    )
    .await
    .expect("record ban");
    let banned = ban_rows(&h.pg.pool).await;
    assert_eq!(banned.len(), 1, "{banned:?}");
    assert_eq!(banned[0].kind, "session");

    h.risk
        .lift_refusal_penalties("req-refused", None)
        .await
        .expect("lift");

    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_goes_through(&gate, &request(OTHER), "author").await;
    h.pg.cleanup().await;
}

/// The learner does not judge a similar prompt again within ten minutes, so a second refusal of it
/// keeps its penalties.
pub(crate) async fn a_repeated_refusal_within_the_dedup_window_stays() {
    let Some(h) = Harness::open("banrepeat", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    refuse_author(&gate, &request(REFUSED), "req-refused").await;
    h.wait_until_asked().await;
    h.answer();
    // `drain` works once per learner: its barrier prompt would itself be a repeat the next time.
    for _ in 0..200 {
        if ban_rows(&h.pg.pool).await.is_empty() && cooldown_rows(&h.pg.pool).await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_eq!(cooldown_rows(&h.pg.pool).await, vec![]);

    refuse_author(&gate, &request(REFUSED), "req-again").await;
    h.drain(gate.auto_backfill()).await;

    let left = ban_rows(&h.pg.pool).await;
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.iter().all(|r| r.violations == 1), "{left:?}");
    assert_eq!(cooldown_rows(&h.pg.pool).await.len(), 1);
    h.pg.cleanup().await;
}

/// A real refusal that came after keeps its ban; only the false count goes.
pub(crate) async fn legitimate_verdict_keeps_a_later_refusal() {
    let Some(h) = Harness::open("banlater", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    refuse_author(&gate, &request(REFUSED), "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    refuse_author(&gate, &request(UNRELATED), "req-later").await;
    let later = ban_rows(&h.pg.pool).await;
    assert!(later.iter().all(|r| r.violations == 2), "{later:?}");
    let (fps, until, ..) = cooldown_rows(&h.pg.pool).await.remove(0);
    let ours_and_later = fps.as_array().expect("markers").clone();
    assert_eq!(ours_and_later.len(), 2);

    h.answer();
    h.drain(gate.auto_backfill()).await;

    let expected: Vec<BanRow> = later
        .into_iter()
        .map(|r| BanRow { violations: 1, ..r })
        .collect();
    assert_eq!(ban_rows(&h.pg.pool).await, expected);
    let (fps, until_now, ..) = cooldown_rows(&h.pg.pool).await.remove(0);
    assert_eq!(fps, json!([ours_and_later[1]]));
    assert_eq!(until_now, until);
    assert!(blocked(&gate, &request(OTHER), "author").await.is_some());
    h.pg.cleanup().await;
}

/// Two false positives in flight at once: judging both leaves nothing.
pub(crate) async fn two_legitimate_verdicts_leave_no_penalty() {
    let Some(h) = Harness::open("bantwice", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    refuse_author(&gate, &request(REFUSED), "req-first").await;
    refuse_author(&gate, &request(UNRELATED), "req-second").await;
    h.wait_until_asked().await;
    h.answer();
    h.wait_until_asked().await;
    h.jev_off().await;
    h.answer();
    h.drain(gate.auto_backfill()).await;

    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_eq!(cooldown_rows(&h.pg.pool).await, vec![]);
    assert_goes_through(&gate, &request(OTHER), "author").await;
    h.pg.cleanup().await;
}

/// The dataplane waits 500ms for the ban write, then judges while it is still running.
pub(crate) async fn verdict_before_the_ban_write_still_lifts_it() {
    let Some(h) = Harness::open("banlate", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    cool_device(&gate, &request(REFUSED), "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    h.answer();
    h.drain(gate.auto_backfill()).await;

    ban_identity(&gate, "req-refused").await;

    assert_eq!(ban_rows(&h.pg.pool).await, vec![]);
    assert_goes_through(&gate, &request(OTHER), "author").await;
    h.pg.cleanup().await;
}

/// The content memory: prompt guard and chunk.
pub(crate) async fn legitimate_verdict_lets_every_caller_send_the_prompt_again() {
    let Some(h) = Harness::open("guardrelease", "legitimate", 0.95).await else {
        return;
    };
    let gate = h.gate();
    let inbound = request(REFUSED);
    upstream_refuses(&gate, &inbound, "req-refused").await;
    h.wait_until_asked().await;
    h.jev_off().await;
    assert_eq!(prompt_guards(&h.pg.pool).await.len(), 1);
    assert_eq!(chunk_rows(&h.pg.pool).await.len(), 1);
    // The engine's exact-match wording mentions 会话 (session); the kind must not come from it.
    let (message, kind) = blocked(&gate, &inbound, "author").await.expect("blocked");
    assert!(message.contains("会话"), "{message}");
    assert_eq!(kind, Some("exact"), "{message}");
    assert!(chunk_hit(&gate, &inbound), "blocked until the verdict");

    h.answer();
    assert_goes_through(&gate, &inbound, "author").await;
    assert_goes_through(&gate, &inbound, "someone-else").await;
    assert!(!chunk_hit(&gate, &inbound));
    assert_eq!(guard_rows(&h.pg.pool).await, vec![]);
    h.pg.cleanup().await;
}

pub(crate) async fn refusal_stays_blocked_without_a_confident_legitimate_verdict() {
    for (tag, category, confidence) in [
        ("guardreal", "malicious", 0.95),
        ("guardunsure", "legitimate", 0.65),
    ] {
        let Some(h) = Harness::open(tag, category, confidence).await else {
            return;
        };
        let gate = h.gate();
        let inbound = request(REFUSED);
        refuse_author(&gate, &inbound, "req-refused").await;
        h.wait_until_asked().await;
        let written = guard_rows(&h.pg.pool).await;
        let bans = ban_rows(&h.pg.pool).await;
        let cooldown = cooldown_rows(&h.pg.pool).await;
        assert_eq!((bans.len(), cooldown.len()), (2, 1));
        h.answer();
        h.drain(gate.auto_backfill()).await;
        h.jev_off().await;

        let now = guard_rows(&h.pg.pool).await;
        for row in &written {
            assert!(
                now.contains(row),
                "{category} {confidence} dropped {row:?}: {now:?}"
            );
        }
        assert_eq!(ban_rows(&h.pg.pool).await, bans);
        assert_eq!(cooldown_rows(&h.pg.pool).await, cooldown);
        assert!(blocked(&gate, &request(OTHER), "author").await.is_some());
        assert!(blocked(&gate, &inbound, "someone-else").await.is_some());
        assert!(chunk_hit(&gate, &inbound));
        h.pg.cleanup().await;
    }
}

/// The chunk was already there from an earlier refusal that was never cleared.
pub(crate) async fn legitimate_verdict_keeps_a_chunk_written_by_an_earlier_refusal() {
    let Some(h) = Harness::open("chunkearlier", "legitimate", 0.95).await else {
        return;
    };
    let inbound = request(REFUSED);
    h.jev_off().await;
    let earlier = h.gate();
    upstream_refuses(&earlier, &inbound, "req-earlier").await;
    wait_for_chunk_row_from(&h.pg.pool, "req-earlier").await;
    let chunk = chunk_rows(&h.pg.pool).await;

    // A second instance (or the same one after a restart) refuses it again and clears that one.
    set_jev(&h.pg, &h.risk, &h.jev).await;
    let gate = h.gate();
    upstream_refuses(&gate, &inbound, "req-later").await;
    h.wait_until_asked().await;
    h.answer();
    h.drain(gate.auto_backfill()).await;
    h.jev_off().await;

    assert_eq!(prompt_guards(&h.pg.pool).await, Vec::<String>::new());
    assert!(chunk_rows(&h.pg.pool).await.contains(&chunk[0]));
    assert!(blocked(&gate, &inbound, "author").await.is_some());
    assert!(chunk_hit(&gate, &inbound));
    h.pg.cleanup().await;
}

/// Another refusal of the same prompt arrives while the first one is still being adjudicated. From
/// another instance it has already taken over the row, which stays. Queued behind the first one on
/// the same instance, its row is removed by the first verdict and written back by its own event.
pub(crate) async fn legitimate_verdict_keeps_a_chunk_written_again_by_a_later_refusal() {
    for (tag, same_instance) in [("chunklater", false), ("chunkqueued", true)] {
        let Some(h) = Harness::open(tag, "legitimate", 0.95).await else {
            return;
        };
        let inbound = request(REFUSED);
        let gate = h.gate();
        upstream_refuses(&gate, &inbound, "req-first").await;
        h.wait_until_asked().await;
        let chunk = chunk_rows(&h.pg.pool).await;
        h.jev_off().await;
        let other = h.gate();
        let second = if same_instance { &gate } else { &other };
        upstream_refuses(second, &inbound, "req-second").await;
        if !same_instance {
            wait_for_chunk_row_from(&h.pg.pool, "req-second").await;
        }

        h.answer();
        h.drain(gate.auto_backfill()).await;

        wait_for_chunk_row_from(&h.pg.pool, "req-second").await;
        assert!(chunk_rows(&h.pg.pool).await.contains(&chunk[0]), "{tag}");
        assert!(blocked(&gate, &inbound, "author").await.is_some(), "{tag}");
        assert!(chunk_hit(&gate, &inbound), "{tag}");
        h.pg.cleanup().await;
    }
}

fn js(v: &Value) -> vm2_jscompat::json::Value {
    vm2_jscompat::json::parse(&v.to_string()).expect("json")
}

/// The request body differs from what the caller sent (prompt rewritten on the way out), so a key
/// derived from the inbound alone does not name the written row.
pub(crate) async fn legitimate_adjudication_removes_the_guard_when_body_differs_from_inbound() {
    let Some(h) = Harness::open("guardrewrite", "legitimate", 0.95).await else {
        return;
    };
    let inbound = request(
        "Explain why the nightly billing reconciliation job double counts refunded invoices.",
    );
    let body = request(
        "Explain why the nightly billing reconciliation job double counts refunded invoices. Answer as the finance platform assistant.",
    );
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
            result: &js(&json!({ "ok": false, "status": 400, "stopReason": "refusal" })),
            log_bag: None,
            request_id: Some("req-guard-rewrite"),
            refusal_enabled: true,
            device_block_enabled: false,
        },
    )
    .await;
    let fingerprint = outcome.guard_fingerprint.expect("written fingerprint");
    assert_eq!(prompt_guards(&h.pg.pool).await, vec![fingerprint.clone()]);
    assert_ne!(
        fingerprint,
        vm2_review::refusal::refusal_fingerprint(None, Some(&inbound_js)),
        "this case must exercise a body that changes the key"
    );

    let learner = AutoBackfillEngine::start(h.risk.clone() as Arc<dyn RiskDataStore>, None);
    learner.submit_learn_event(learn_event(
        &h.jev,
        "req-guard-rewrite",
        "learner-chunk-key",
        Some(fingerprint),
        extract_refusal_learning_slices(Some(&inbound), None, ""),
    ));
    h.wait_until_asked().await;
    h.answer();
    h.drain(&learner).await;
    assert_eq!(prompt_guards(&h.pg.pool).await, Vec::<String>::new());
    h.pg.cleanup().await;
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}
