use super::topology::{barrier, listen, port};
use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cut {
    Unsent,
    Unacknowledged,
    NextUse,
}

#[derive(Default)]
struct Fault {
    armed: parking_lot::Mutex<Option<(&'static str, Cut)>>,
    fired: AtomicUsize,
    down: AtomicBool,
    stick: parking_lot::Mutex<Option<&'static str>>,
    stuck: AtomicUsize,
}

impl Fault {
    fn arm(&self, tag: &'static str, cut: Cut) {
        *self.armed.lock() = Some((tag, cut));
    }

    fn fire(&self, tags: &[String], cut: Cut) -> bool {
        let mut armed = self.armed.lock();
        if !armed.is_some_and(|(tag, at)| at == cut && tags.iter().any(|t| t == tag)) {
            return false;
        }
        *armed = None;
        self.fired.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn fired(&self) -> usize {
        self.fired.load(Ordering::SeqCst)
    }

    fn stick(&self, sql: &'static str) {
        *self.stick.lock() = Some(sql);
    }

    fn sticks(&self, sent: &[u8]) -> bool {
        let mut stick = self.stick.lock();
        let found = stick.is_some_and(|sql| sent.windows(sql.len()).any(|w| w == sql.as_bytes()));
        if found {
            *stick = None;
            self.stuck.fetch_add(1, Ordering::SeqCst);
        }
        found
    }

    async fn until_stuck(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.stuck.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no connection sent the statement");
    }
}

async fn relay(pg: &IsolatedPgSchema) -> (String, Arc<Fault>) {
    let mut url = url::Url::parse(&pg.url).unwrap();
    let target = (
        url.host_str().unwrap().to_owned(),
        url.port().unwrap_or(5432),
    );
    let server = listen().await;
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(port(&server))).unwrap();
    url.query_pairs_mut().append_pair("sslmode", "disable");
    let fault = Arc::new(Fault::default());
    let shared = fault.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = server.accept().await {
            let (target, fault) = (target.clone(), shared.clone());
            tokio::spawn(async move {
                let _ = forward(client, target, &fault).await;
            });
        }
    });
    (url.to_string(), fault)
}

async fn forward(
    mut client: TcpStream,
    target: (String, u16),
    fault: &Fault,
) -> std::io::Result<()> {
    if fault.down.load(Ordering::SeqCst) {
        return Ok(());
    }
    let mut server = TcpStream::connect(target).await?;
    let (mut up, mut down) = (vec![0; 16 * 1024], vec![0; 16 * 1024]);
    let mut frames = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    let mut broken = false;
    let mut stuck = false;
    loop {
        tokio::select! {
            n = client.read(&mut up) => {
                let sent = &up[..n?];
                if sent.is_empty()
                    || broken
                    || fault.down.load(Ordering::SeqCst)
                    || (sent.ends_with(b"COMMIT\0") && fault.fire(&tags, Cut::Unsent))
                {
                    return Ok(());
                }
                stuck = stuck || fault.sticks(sent);
                if !stuck {
                    server.write_all(sent).await?;
                }
            }
            n = server.read(&mut down), if !stuck => {
                let n = n?;
                if n == 0 {
                    return Ok(());
                }
                frames.extend_from_slice(&down[..n]);
                while let Some(head) = frames.get(1..5) {
                    let len = 1 + u32::from_be_bytes(head.try_into().unwrap()) as usize;
                    if frames.len() < len {
                        break;
                    }
                    let frame: Vec<u8> = frames.drain(..len).collect();
                    match frame[0] {
                        b'C' => {
                            let tag = String::from_utf8_lossy(&frame[5..len - 1]).into_owned();
                            if tag == "COMMIT" {
                                if fault.fire(&tags, Cut::Unacknowledged) {
                                    return Ok(());
                                }
                                broken = fault.fire(&tags, Cut::NextUse);
                            }
                            tags.push(tag);
                        }
                        b'Z' if frame[5] == b'I' => tags.clear(),
                        _ => {}
                    }
                    client.write_all(&frame).await?;
                }
            }
        }
    }
}

fn gateway(url: &str) -> Arc<GatewayAuthStore> {
    GatewayAuthStore::new(
        StoreDatabase::Postgres(crate::build_pg_pool(url, 4).unwrap()),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    )
}

async fn set_quota(pg: &IsolatedPgSchema, quota: i64) {
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(LOADER_COLUMNS).await.unwrap();
    crate::auth::pg::ensure_billing_ops_table_pg(&db, &AtomicBool::new(false))
        .await
        .unwrap();
    db.batch_execute(&format!(
        "UPDATE api_keys SET quota_requests={quota} WHERE id='k'"
    ))
    .await
    .unwrap();
}

async fn ledger(pg: &IsolatedPgSchema) -> [i64; 6] {
    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests,quota_requests_used,tokens_in,
              (SELECT count(*) FROM billing_applied_ops WHERE api_key_id='k'),
              (SELECT count(*) FROM request_quota_holds WHERE api_key_id='k'),
              (SELECT count(DISTINCT scheduler_request_id) FROM request_quota_holds
                WHERE api_key_id='k' AND dispatch_intent_at IS NOT NULL)
             FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap();
    std::array::from_fn(|i| row.get(i))
}

async fn holds_settle_at(pg: &IsolatedPgSchema, expected: usize) {
    let expected = expected as i64;
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        while ledger(pg).await[4] != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let row = ledger(pg).await;
    assert!(done.is_ok(), "holds never reached {expected}: {row:?}");
    assert_eq!(row, [0, 0, 0, 0, expected, expected]);
}

type Reserved = Result<Option<Arc<dyn AuthStore>>, StoreError>;

struct Outcomes {
    held: Vec<Arc<dyn AuthStore>>,
    refused: usize,
    failed: usize,
}

async fn burst(auth: &Arc<GatewayAuthStore>, label: &str, callers: usize) -> Outcomes {
    let pool = auth.db.pool();
    let mut busy = Vec::new();
    for _ in 0..pool.status().max_size {
        busy.push(pool.get().await.unwrap());
    }
    let ids: Vec<_> = (0..callers).map(|i| format!("{label}-{i}")).collect();
    let mut calls: Vec<_> = ids
        .iter()
        .map(|id| Box::pin(auth.reserve_for_dispatch("k", "same", id, true)))
        .collect();
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for call in &mut calls {
            assert!(call.as_mut().poll(&mut cx).is_pending());
        }
    }
    drop(busy);
    let mut out = Outcomes {
        held: Vec::new(),
        refused: 0,
        failed: 0,
    };
    for call in calls {
        let result: Reserved = call.await;
        match result {
            Ok(Some(hold)) => out.held.push(hold),
            Ok(None) => out.refused += 1,
            Err(_) => out.failed += 1,
        }
    }
    out
}

async fn unknown_batch_commit(quota: usize, callers: usize, first: usize, tags: [&'static str; 2]) {
    let last = quota - first;
    let over = callers - quota;
    for (tag, cut, granted, refused, failed) in [
        (tags[0], Cut::Unsent, first, 0, last + over),
        (tags[0], Cut::Unacknowledged, quota, over, 0),
        (tags[1], Cut::Unsent, first, over, last),
        (tags[1], Cut::Unacknowledged, quota, over, 0),
    ] {
        let Some(pg) = fixture().await else { return };
        set_quota(&pg, quota as i64).await;
        let (url, fault) = relay(&pg).await;
        let auth = gateway(&url);
        fault.arm(tag, cut);
        let out = burst(&auth, "first", callers).await;
        assert_eq!(fault.fired(), 1, "{tag} {cut:?}");
        assert_eq!(
            (out.held.len(), out.refused, out.failed),
            (granted, refused, failed),
            "{tag} {cut:?}"
        );
        holds_settle_at(&pg, granted).await;
        let again = burst(&auth, "again", callers - first).await;
        assert_eq!(
            (again.held.len(), again.failed),
            (quota - granted, 0),
            "{tag} {cut:?}"
        );
        holds_settle_at(&pg, quota).await;
        let peer = store(&pg);
        assert!(
            peer.reserve_request_quota("k", "peer")
                .await
                .unwrap()
                .is_none()
        );
        drop((out, again));
        holds_settle_at(&pg, 0).await;
        pg.cleanup().await;
    }
}

#[tokio::test]
async fn unknown_first_batch_commit_never_grants_or_loses_a_unit() {
    unknown_batch_commit(3, 4, 0, ["INSERT 0 3", "UPDATE 3"]).await;
}

#[tokio::test]
async fn unknown_continued_batch_commit_never_grants_or_loses_a_unit() {
    unknown_batch_commit(40, 45, 32, ["INSERT 0 8", "UPDATE 8"]).await;
}

fn usage() -> BillingDelta {
    BillingDelta {
        api_key_id: "k".into(),
        requests: 1,
        tokens_in: 42,
        ..Default::default()
    }
}

#[tokio::test]
async fn stalled_foreign_charge_receipt_frees_the_client_without_charging_again() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    assert!(held.stage_billing_overlay(&usage()));
    let op = live_op(&pg).await.unwrap();
    let delta = AccumulatedBillingDelta::from_billing_delta(&usage());
    store(&pg)
        .commit_billing_ops_to_db(&[(op.clone(), delta)], &now_iso(), true)
        .await
        .unwrap();
    let message = serde_json::json!({
        "origin": "peer",
        "committed_billing_ops": [["k", op]],
    });
    auth.cache.apply_remote_invalidation(&message.to_string());
    assert_eq!(auth.staged_bill_count(), 0);
    fault.stick("SELECT EXISTS(SELECT 1 FROM billing_applied_ops");
    let read = held.record_billing_delta_with_stage(usage(), true);
    let result = tokio::time::timeout(Duration::from_secs(6), read)
        .await
        .expect("settlement receipt lookup never ended");
    assert_eq!(fault.stuck.load(Ordering::SeqCst), 1);
    assert!(matches!(result, Err(StoreError::Timeout(_))), "{result:?}");
    assert_eq!(outcome(&held), SettlementOutcome::Pending);
    let status = auth.db.pool().status();
    assert_eq!(status.available, status.size);
    pool_answers(auth.db.pool()).await;

    let locker = pg.pool.get().await.unwrap();
    locker
        .batch_execute("BEGIN; LOCK TABLE billing_applied_ops IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let read = held.record_billing_delta_with_stage(usage(), true);
    let result = tokio::time::timeout(Duration::from_secs(6), read)
        .await
        .expect("receipt lookup still waiting for the ledger lock");
    assert!(matches!(result, Err(StoreError::Database(_))), "{result:?}");
    assert_eq!(lock_waiters(&locker, "billing_applied_ops").await, 0);
    assert_eq!(outcome(&held), SettlementOutcome::Pending);
    pool_answers(auth.db.pool()).await;
    locker.batch_execute("ROLLBACK").await.unwrap();
    drop(locker);

    held.record_billing_delta_with_stage(usage(), true)
        .await
        .unwrap();
    assert_eq!(outcome(&held), SettlementOutcome::Applied);
    assert_eq!(ledger(&pg).await, [1, 1, 42, 1, 0, 0]);
    pg.cleanup().await;
}

#[tokio::test]
async fn unknown_settlement_commit_or_lost_readback_charges_exactly_once() {
    for (tag, cut, charged) in [
        ("UPDATE 1", Cut::Unsent, 0),
        ("UPDATE 1", Cut::Unacknowledged, 0),
        ("DELETE 1", Cut::Unsent, 0),
        ("DELETE 1", Cut::Unacknowledged, 1),
        ("DELETE 1", Cut::NextUse, 1),
    ] {
        let Some(pg) = fixture().await else { return };
        set_quota(&pg, 1).await;
        let (url, fault) = relay(&pg).await;
        let auth = gateway(&url);
        let peer = store(&pg);
        let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
        fault.arm(tag, cut);
        let result = held.record_billing_delta(usage()).await;
        assert_eq!(fault.fired(), 1, "{tag} {cut:?}");
        assert_eq!(result.is_ok(), cut == Cut::NextUse, "{tag} {cut:?}");
        assert!(
            peer.reserve_request_quota("k", "retry")
                .await
                .unwrap()
                .is_none()
        );
        let row = ledger(&pg).await;
        assert_eq!(
            row[..5],
            [charged, charged, 42 * charged, charged, 1 - charged],
            "{tag} {cut:?}"
        );
        if cut == Cut::NextUse {
            let hash = auth.key_snapshots.get("k").map(|r| r.key_hash.to_string());
            assert_eq!(hash.as_deref(), Some("settled"));
        }
        pg.pool
            .get()
            .await
            .unwrap()
            .batch_execute(
                "UPDATE request_quota_holds SET recover_after=now()-interval '1 second'
                 WHERE terminal_delta IS NOT NULL",
            )
            .await
            .unwrap();
        let (replayed, recovered) = tokio::join!(
            held.record_billing_delta_with_stage(usage(), true),
            peer.recover_requests()
        );
        replayed.unwrap();
        recovered.unwrap();
        assert_eq!(ledger(&pg).await, [1, 1, 42, 1, 0, 0], "{tag} {cut:?}");
        assert!(auth.pending_overlay.get("k").is_none_or(|m| m.is_empty()));
        drop(held);
        assert_eq!(peer.recover_requests().await.unwrap(), 0);
        assert!(
            peer.reserve_request_quota("k", "settled")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(ledger(&pg).await, [1, 1, 42, 1, 0, 0], "{tag} {cut:?}");
        pg.cleanup().await;
    }
}

#[tokio::test]
async fn unknown_commit_of_a_shared_batch_charges_every_key_exactly_once() {
    for (tag, cut, charged) in [
        ("UPDATE 2", Cut::Unacknowledged, 0),
        ("DELETE 2", Cut::Unsent, 0),
        ("DELETE 2", Cut::Unacknowledged, 1),
    ] {
        let Some(pg) = fixture().await else { return };
        set_quota(&pg, 1).await;
        let (url, fault) = relay(&pg).await;
        let auth = gateway(&url);
        let first = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
        let other = auth
            .reserve_request_quota("other", "b")
            .await
            .unwrap()
            .unwrap();
        let second = BillingDelta {
            api_key_id: "other".into(),
            ..usage()
        };
        assert!(other.stage_billing_overlay(&second));
        fault.arm(tag, cut);
        assert!(first.record_billing_delta(usage()).await.is_err());
        assert_eq!(fault.fired(), 1, "{tag} {cut:?}");
        let totals = || async {
            let row = pg
                .pool
                .get()
                .await
                .unwrap()
                .query_one(
                    "SELECT sum(requests)::bigint,min(requests)::bigint,sum(tokens_in)::bigint,
                     (SELECT count(*) FROM billing_applied_ops),
                     (SELECT count(*) FROM request_quota_holds) FROM api_keys",
                    &[],
                )
                .await
                .unwrap();
            (0..5).map(|i| row.get::<_, i64>(i)).collect::<Vec<_>>()
        };
        let n = 2 * charged;
        assert_eq!(
            totals().await,
            [n, charged, 42 * n, n, 2 - n],
            "{tag} {cut:?}"
        );
        let (a, b) = tokio::join!(
            first.record_billing_delta_with_stage(usage(), true),
            other.record_billing_delta_with_stage(second, true)
        );
        a.unwrap();
        b.unwrap();
        for held in [&first, &other] {
            let outcome = *held.settlement_receipt().unwrap().borrow();
            assert_eq!(outcome, SettlementOutcome::Applied);
        }
        assert_eq!(totals().await, [2, 1, 84, 2, 0], "{tag} {cut:?}");
        pg.cleanup().await;
    }
}

#[tokio::test]
async fn database_outage_isolates_no_key_and_charges_once_after_it() {
    use crate::auth::pg::CommitError;
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    let mut held = Vec::new();
    for key in ["k", "other"] {
        let hold = auth.reserve_request_quota(key, "a").await.unwrap().unwrap();
        let delta = BillingDelta {
            api_key_id: key.into(),
            ..usage()
        };
        assert!(hold.stage_billing_overlay(&delta));
        held.push((hold, delta));
    }
    fault.down.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        for (hold, delta) in &held {
            let call = hold.record_billing_delta_with_stage(delta.clone(), true);
            assert!(call.await.is_err());
        }
        assert!(auth.flush_pending_billing(64).await.is_err());
    }
    assert!(auth.settlements.isolated.lock().is_empty());
    assert_eq!(ledger(&pg).await[..4], [0, 0, 0, 0]);
    fault.down.store(false, Ordering::SeqCst);
    auth.drain_billing_with_timeout(Duration::from_secs(10))
        .await
        .unwrap();
    let db = pg.pool.get().await.unwrap();
    let row = db
        .query_one(
            "SELECT sum(requests)::bigint,min(requests)::bigint,sum(tokens_in)::bigint,
             (SELECT count(*) FROM billing_applied_ops),
             (SELECT count(*) FROM request_quota_holds) FROM api_keys",
            &[],
        )
        .await
        .unwrap();
    let totals: [i64; 5] = std::array::from_fn(|i| row.get(i));
    assert_eq!(totals, [2, 1, 84, 2, 0]);
    assert_eq!(auth.settlements.backlog.load(Ordering::Acquire), 0);

    for code in [
        "08006", "0A000", "25006", "25P03", "25P04", "26000", "40001", "40P01", "42501", "42703",
        "53200", "57P01", "58030",
    ] {
        let raised = db
            .batch_execute(&format!(
                "DO $$ BEGIN RAISE EXCEPTION 'x' USING ERRCODE='{code}'; END $$"
            ))
            .await
            .unwrap_err();
        assert_eq!(raised.code().unwrap().code(), code);
        let class = CommitError::from(raised);
        assert!(matches!(class, CommitError::Retry(_)), "{code} {class:?}");
    }
    drop(db);
    pg.cleanup().await;
}

async fn leave_uncharged(pg: &IsolatedPgSchema, keys: &[&str]) {
    let dead = store(pg);
    let db = pg.pool.get().await.unwrap();
    for key in keys {
        let hold = dead.reserve_request_quota(key, "a").await.unwrap().unwrap();
        let mut delta = operation("op").1;
        delta.key_id = (*key).to_owned();
        let left = db
            .execute(
                "UPDATE request_quota_holds SET terminal_delta=$2,
                   recover_after=now()-interval '1 second' WHERE api_key_id=$1",
                &[key, &serde_json::to_string(&delta).unwrap()],
            )
            .await
            .unwrap();
        assert_eq!(left, 1);
        drop(hold);
    }
}

async fn until_charged(pg: &IsolatedPgSchema, key: &str, limit: Duration) {
    let done = tokio::time::timeout(limit, async {
        while charged(pg, key).await[0] == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(done.is_ok(), "{key} is not charged after {limit:?}");
}

type Flusher = (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
);

fn flusher(auth: &Arc<GatewayAuthStore>) -> Flusher {
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let tick = Duration::from_millis(250);
    (
        stop,
        auth.spawn_billing_flusher_with_shutdown(tick, 256, stopped),
    )
}

const CLAIM: &str = "WITH expired AS";

#[tokio::test]
async fn stuck_recovery_claim_never_returns_its_connection() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    leave_uncharged(&pg, &["k"]).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    fault.stick(CLAIM);
    let (stop, flushing) = flusher(&auth);
    fault.until_stuck(1).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    pool_answers(auth.db.pool()).await;
    until_charged(&pg, "k", Duration::from_secs(10)).await;
    stop.send_replace(true);
    flushing.await.unwrap();
    assert_eq!(ledger(&pg).await, [1, 1, 21, 1, 0, 0]);
    pg.cleanup().await;
}

#[tokio::test]
async fn stuck_recovery_delays_neither_other_charges_nor_the_exit() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    leave_uncharged(&pg, &["k"]).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    fault.stick(CLAIM);
    let (stop, flushing) = flusher(&auth);
    fault.until_stuck(1).await;
    assert!(auth.stage_billing_overlay(&BillingDelta {
        api_key_id: "other".into(),
        ..usage()
    }));
    until_charged(&pg, "other", Duration::from_millis(1500)).await;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), flushing)
        .await
        .expect("the exit waits for the recovery")
        .unwrap();
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(charged(&pg, "other").await, [1, 1, 1, 0]);
    assert_eq!(store(&pg).recover_requests().await.unwrap(), 1);
    assert_eq!(ledger(&pg).await, [1, 1, 21, 1, 0, 0]);
    pg.cleanup().await;
}

#[tokio::test]
async fn stuck_recovered_charge_ends_the_round_and_is_repeated_once() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    leave_uncharged(&pg, &["k", "other"]).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    fault.stick("DELETE FROM request_quota_holds h USING due");
    let round = tokio::time::timeout(Duration::from_secs(15), auth.recover_requests())
        .await
        .expect("the recovery never ended");
    assert!(round.is_err());
    assert_eq!(fault.stuck.load(Ordering::SeqCst), 1);
    for key in ["k", "other"] {
        assert_eq!(charged(&pg, key).await, [0, 0, 0, 1], "{key}");
    }
    pool_answers(auth.db.pool()).await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE request_quota_holds SET recover_after=now()-interval '1 second'")
        .await
        .unwrap();
    assert_eq!(auth.recover_requests().await.unwrap(), 2);
    assert_eq!(auth.recover_requests().await.unwrap(), 0);
    for key in ["k", "other"] {
        assert_eq!(charged(&pg, key).await, [1, 1, 1, 0], "{key}");
    }
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn authentication_stuck_before_its_snapshot_ends_and_closes_the_connection() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    for (i, sql) in [
        "CREATE TABLE IF NOT EXISTS billing_applied_ops",
        "START TRANSACTION",
    ]
    .into_iter()
    .enumerate()
    {
        fault.stick(sql);
        let read = auth.authenticate_with_mvcc_reconcile("settled", "settled", 1);
        let read = tokio::time::timeout(Duration::from_secs(6), read)
            .await
            .unwrap_or_else(|_| panic!("the authentication never ended: {sql}"));
        assert_eq!(fault.stuck.load(Ordering::SeqCst), i + 1, "{sql}");
        assert!(matches!(read, Err(StoreError::Database(_))), "{read:?}");
        pool_answers(auth.db.pool()).await;
        let key = auth
            .authenticate_with_mvcc_reconcile("settled", "settled", 1)
            .await
            .unwrap();
        assert_eq!(key.unwrap().id.as_str(), "k", "{sql}");
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn externally_cancelled_reads_never_recycle_a_busy_connection() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    let pool = auth.db.pool();
    macro_rules! cancel {
        ($sql:literal, $read:expr) => {{
            let next = fault.stuck.load(Ordering::SeqCst) + 1;
            fault.stick($sql);
            tokio::select! {
                _ = fault.until_stuck(next) => {}
                _ = $read => panic!("read ended before cancellation: {}", $sql),
            }
            pool_answers(pool).await;
            assert_eq!(pool.status().size, 0, "{}", $sql);
        }};
    }
    cancel!(
        "WHERE k.key_hash IN",
        auth.authenticate_with_mvcc_reconcile("settled", "settled", 1)
    );
    cancel!(
        "WHERE k.key_hash IN",
        auth.load_key_by_hash_from_db("settled")
    );
    cancel!("WHERE k.id", auth.load_key_by_id_from_db("k"));
    cancel!("gpt_model_policy", auth.image_model_policies());
    cancel!(
        "SELECT value FROM settings",
        auth.read_setting_json("setting")
    );
    let periods = [KeyUsagePeriodSpec::default()];
    cancel!(
        "FROM usage_logs",
        query_key_usage_periods_pg(pool, "k", &periods)
    );
    cancel!(
        "FROM usage_logs",
        query_key_recent_requests_pg(pool, "k", 1, None)
    );
    cancel!(
        "SELECT 1 FROM claude_session_trust",
        auth.claude_session_known("digest", 1)
    );
    cancel!(
        "INSERT INTO claude_session_trust",
        auth.confirm_claude_session("digest", 1)
    );
    cancel!(
        "SELECT extra FROM accounts",
        auth.load_account_extra_json(Some("a"), None)
    );
    assert_eq!(
        auth.load_key_by_hash_from_db("settled")
            .await
            .unwrap()
            .unwrap()
            .id
            .as_str(),
        "k"
    );
    assert_eq!(pool.status().available, 1);
    pool_answers(pool).await;
    pg.cleanup().await;
}

#[tokio::test]
async fn cancelled_panel_proxy_and_refusal_lift_queries_never_recycle_busy_connections() {
    let Some(pg) = fixture().await else { return };
    let token = "kin-panel-cancel-test-token";
    let token_hash = crate::crypto::sha256_hex(token.as_bytes());
    {
        let c = pg.pool.get().await.unwrap();
        c.batch_execute(
            "CREATE TABLE IF NOT EXISTS panel_sessions (
                token_hash TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                role TEXT,
                user_id TEXT,
                buyer_json TEXT,
                expires_at TIMESTAMPTZ NOT NULL
            );
            CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                role TEXT NOT NULL,
                status TEXT NOT NULL,
                deleted_at TIMESTAMPTZ
            );
            CREATE TABLE IF NOT EXISTS proxies (
                id TEXT PRIMARY KEY,
                protocol TEXT,
                host TEXT,
                port INTEGER,
                username TEXT,
                password TEXT,
                raw TEXT,
                enabled INTEGER DEFAULT 1,
                last_error TEXT,
                deleted_at TIMESTAMPTZ
            );
            CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                fingerprint TEXT,
                reason TEXT,
                subject_kind TEXT NOT NULL DEFAULT 'device',
                identity_value TEXT,
                session_id TEXT,
                violations INTEGER NOT NULL DEFAULT 1,
                expires_at TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_device_aliases (
                alias_key TEXT PRIMARY KEY,
                device_key TEXT NOT NULL REFERENCES refusal_device_blocks (device_id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS policy_device_cooldowns (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                cooldown_expires_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                strike_count BIGINT NOT NULL DEFAULT 0,
                distinct_fingerprints TEXT NOT NULL DEFAULT '[]',
                last_category TEXT,
                last_reason TEXT
            );",
        )
        .await
        .unwrap();
        c.execute(
            "INSERT INTO panel_sessions (token_hash, username, role, user_id, expires_at)
             VALUES ($1, 'alice', 'user', 'u-1', NOW() + INTERVAL '1 hour')",
            &[&token_hash],
        )
        .await
        .unwrap();
    }

    let (url, fault) = relay(&pg).await;
    let pool = crate::db::build_pg_pool(&url, 1).unwrap();
    let db = StoreDatabase::Postgres(pool.clone());
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        db.clone(),
        Arc::clone(&cache),
        AuthStoreConfig {
            panel_session_store_mode: Some(crate::config::PanelSessionStoreMode::Redis),
            ..AuthStoreConfig::default()
        },
    );
    let risk = crate::RiskSnapshotStore::new(db.clone(), cache, crate::RiskStoreConfig::default());

    macro_rules! cancel {
        ($sql:literal, $fut:expr) => {{
            let next = fault.stuck.load(Ordering::SeqCst) + 1;
            fault.stick($sql);
            tokio::select! {
                _ = fault.until_stuck(next) => {}
                _ = $fut => panic!("query ended before cancellation: {}", $sql),
            }
            pool_answers(&pool).await;
            assert_eq!(pool.status().size, 0, "{}", $sql);
        }};
    }

    cancel!(
        "FROM panel_sessions",
        auth.verify_panel_session(token, 1_700_000_000_000)
    );
    cancel!(
        "FROM users",
        auth.verify_panel_session(token, 1_700_000_000_000)
    );
    cancel!(
        "FROM proxies",
        crate::endpoint_proxy::ProxyDirectory::load(&db, std::iter::once("px-1"))
    );

    let _ = crate::traits::RiskDataStore::record_violation(
        risk.as_ref(),
        crate::ViolationEvent {
            principal: crate::RiskPrincipal {
                device_id: Some(compact_str::CompactString::const_new("dev-lift-cancel")),
                ..Default::default()
            },
            request_id: compact_str::CompactString::const_new("req-lift-cancel"),
            kind: compact_str::CompactString::const_new("refusal_guard"),
            detail: None,
            rule_id: None,
            occurred_at_ms: 1_700_000_000_000,
        },
    )
    .await
    .unwrap();
    cancel!(
        "pg_advisory_xact_lock",
        crate::traits::RiskDataStore::lift_refusal_penalties(
            risk.as_ref(),
            "req-lift-cancel",
            None
        )
    );

    let receipt = crate::vm2_risk_repo::policy_device_cooldowns::PolicyDeviceCooldownsRepo::new(
        crate::vm2_risk_repo::Vm2RiskStore::new(
            StoreDatabase::Postgres(pg.pool.clone()),
            Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        ),
    )
    .start_upstream_cooldown("dev-cool-cancel", Some("fp-cool-cancel"), None)
    .await
    .unwrap()
    .unwrap()
    .receipt
    .unwrap();
    cancel!(
        "policy_device_cooldowns",
        crate::traits::RiskDataStore::lift_refusal_penalties(
            risk.as_ref(),
            "req-cool-cancel",
            Some(&receipt)
        )
    );

    fault.stick("FROM proxies");
    let timed_out = tokio::time::timeout(
        crate::db::LOCKED_QUERY_TIMEOUT + Duration::from_secs(3),
        crate::endpoint_proxy::ProxyDirectory::load(&db, std::iter::once("px-1")),
    )
    .await
    .expect("ProxyDirectory::load must time out within LOCKED_QUERY_TIMEOUT");
    assert!(
        matches!(timed_out, Err(StoreError::Timeout(_))),
        "{timed_out:?}"
    );
    pool_answers(&pool).await;

    risk.close();
    pg.cleanup().await;
}

#[tokio::test]
async fn lift_ban_row_keeps_journal_on_update_and_commit_faults_and_retries_cleanly() {
    let Some(pg) = fixture().await else { return };
    {
        let c = pg.pool.get().await.unwrap();
        c.batch_execute(
            "CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                fingerprint TEXT,
                reason TEXT,
                subject_kind TEXT NOT NULL DEFAULT 'device',
                identity_value TEXT,
                session_id TEXT,
                violations INTEGER NOT NULL DEFAULT 1,
                expires_at TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_device_aliases (
                alias_key TEXT PRIMARY KEY,
                device_key TEXT NOT NULL REFERENCES refusal_device_blocks (device_id) ON DELETE CASCADE
            );",
        )
        .await
        .unwrap();
    }

    let (url, fault) = relay(&pg).await;
    let pool = crate::db::build_pg_pool(&url, 2).unwrap();
    let db = StoreDatabase::Postgres(pool.clone());
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let risk = crate::RiskSnapshotStore::new(
        db,
        cache,
        crate::RiskStoreConfig {
            refresh_interval: Duration::ZERO,
            ..crate::RiskStoreConfig::default()
        },
    );

    let record = |dev: &'static str, req: &'static str, ts: u64| {
        let risk = Arc::clone(&risk);
        async move {
            crate::traits::RiskDataStore::record_violation(
                risk.as_ref(),
                crate::ViolationEvent {
                    principal: crate::RiskPrincipal {
                        device_id: Some(compact_str::CompactString::const_new(dev)),
                        ..Default::default()
                    },
                    request_id: compact_str::CompactString::const_new(req),
                    kind: compact_str::CompactString::const_new("refusal_guard"),
                    detail: None,
                    rule_id: None,
                    occurred_at_ms: ts,
                },
            )
            .await
            .unwrap()
        }
    };

    let read_row = |key: String| {
        let pg_pool = pg.pool.clone();
        async move {
            let c = pg_pool.get().await.unwrap();
            c.query_opt(
                "SELECT source_request_id, violations FROM refusal_device_blocks WHERE device_id = $1",
                &[&key],
            )
            .await
            .unwrap()
            .map(|r| (r.get::<_, Option<String>>(0), r.get::<_, i32>(1)))
        }
    };

    let key_for = |req: &'static str| {
        let pg_pool = pg.pool.clone();
        async move {
            let c = pg_pool.get().await.unwrap();
            c.query_one(
                "SELECT device_id FROM refusal_device_blocks WHERE source_request_id = $1",
                &[&req],
            )
            .await
            .unwrap()
            .get::<_, String>(0)
        }
    };

    record("dev-upd-fault", "req-upd-1", 1_700_000_000_000).await;
    let upd_key = key_for("req-upd-1").await;
    assert_eq!(
        read_row(upd_key.clone()).await,
        Some((Some("req-upd-1".to_owned()), 1))
    );
    let next = fault.stuck.load(Ordering::SeqCst) + 1;
    fault.stick("DELETE FROM refusal_device_blocks");
    tokio::select! {
        _ = fault.until_stuck(next) => {}
        _ = crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-upd-1", None) => {
            panic!("DELETE lift ended before cancellation");
        }
    }
    pool_answers(&pool).await;
    assert_eq!(
        read_row(upd_key.clone()).await,
        Some((Some("req-upd-1".to_owned()), 1))
    );
    let retried =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-upd-1", None)
            .await
            .unwrap();
    assert!(retried, "retry after DELETE cancellation must lift the ban");
    assert_eq!(read_row(upd_key).await, None);

    record("dev-cmt-fault", "req-cmt-1", 1_700_000_010_000).await;
    record("dev-cmt-fault", "req-cmt-2", 1_700_000_020_000).await;
    let cmt_key = key_for("req-cmt-2").await;
    assert_eq!(
        read_row(cmt_key.clone()).await,
        Some((Some("req-cmt-2".to_owned()), 2))
    );

    let next = fault.stuck.load(Ordering::SeqCst) + 1;
    fault.stick("SET violations = $2");
    tokio::select! {
        _ = fault.until_stuck(next) => {}
        _ = crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-cmt-1", None) => {
            panic!("UPDATE lift ended before cancellation");
        }
    }
    pool_answers(&pool).await;
    assert_eq!(
        read_row(cmt_key.clone()).await,
        Some((Some("req-cmt-2".to_owned()), 2))
    );

    fault.arm("UPDATE 1", Cut::Unsent);
    let commit_err =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-cmt-1", None)
            .await;
    assert!(
        commit_err.is_err(),
        "expected COMMIT failure: {commit_err:?}"
    );
    assert_eq!(fault.fired(), 1);
    assert_eq!(
        read_row(cmt_key.clone()).await,
        Some((Some("req-cmt-2".to_owned()), 2))
    );

    let lifted_2 =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-cmt-2", None)
            .await
            .unwrap();
    assert!(lifted_2, "lifting req-cmt-2 must succeed cleanly");
    assert_eq!(
        read_row(cmt_key.clone()).await,
        Some((Some("req-cmt-1".to_owned()), 1))
    );

    let lifted_1 =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-cmt-1", None)
            .await
            .unwrap();
    assert!(lifted_1, "retrying req-cmt-1 must still lift the ban");
    assert_eq!(read_row(cmt_key).await, None);

    record("dev-rebase-retry", "req-rb-1", 1_700_000_025_000).await;
    record("dev-rebase-retry", "req-rb-2", 1_700_000_026_000).await;
    let rb_key = key_for("req-rb-2").await;
    fault.arm("UPDATE 1", Cut::Unsent);
    assert!(
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-rb-1", None)
            .await
            .is_err()
    );
    assert_eq!(
        read_row(rb_key.clone()).await,
        Some((Some("req-rb-2".to_owned()), 2))
    );
    assert!(
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-rb-1", None)
            .await
            .unwrap()
    );
    assert_eq!(
        read_row(rb_key.clone()).await,
        Some((Some("req-rb-2".to_owned()), 1))
    );
    assert!(
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-rb-2", None)
            .await
            .unwrap()
    );
    assert_eq!(read_row(rb_key).await, None);

    record("dev-unack-fault", "req-unack-1", 1_700_000_030_000).await;
    let unack_key = key_for("req-unack-1").await;
    fault.arm("DELETE 1", Cut::Unacknowledged);
    let unack_err =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-unack-1", None)
            .await;
    assert!(
        unack_err.is_err(),
        "expected unacknowledged COMMIT error: {unack_err:?}"
    );
    assert_eq!(read_row(unack_key).await, None);
    let retry_unack =
        crate::traits::RiskDataStore::lift_refusal_penalties(risk.as_ref(), "req-unack-1", None)
            .await
            .unwrap();
    assert!(
        !retry_unack,
        "retry after committed DELETE must be a clean no-op"
    );
    pool_answers(&pool).await;

    risk.close();
    pg.cleanup().await;
}

#[tokio::test]
async fn stuck_key_lookup_is_an_error_and_its_followers_read_again() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    let hash = auth.hash_api_key("sk-lookup");
    let db = pg.pool.get().await.unwrap();
    db.execute("UPDATE api_keys SET key_hash=$1 WHERE id='k'", &[&hash])
        .await
        .unwrap();
    drop(db);
    let pool = auth.db.pool();
    let mut busy = Vec::new();
    for _ in 0..pool.status().max_size {
        busy.push(pool.get().await.unwrap());
    }
    let mut first = Box::pin(auth.authenticate_api_key("sk-lookup"));
    let mut second = Box::pin(auth.authenticate_api_key("sk-lookup"));
    {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(pool.status().waiting, 1);
    fault.stick("WHERE k.key_hash IN");
    drop(busy);
    let (first, second) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(first, second)
    })
    .await
    .expect("the lookup never ended");
    assert_eq!(fault.stuck.load(Ordering::SeqCst), 1);
    assert!(matches!(first, Err(StoreError::Database(_))), "{first:?}");
    assert_eq!(second.unwrap().unwrap().id.as_str(), "k");
    assert!(!auth.cache.is_neg_cached(&hash));
    pool_answers(pool).await;
    assert!(auth.pending_reads.lock().is_empty());
    pg.cleanup().await;
}

async fn refund_during_outage(auth: &Arc<GatewayAuthStore>, fault: &Fault, outage: Duration) {
    let held = auth.reserve_request_quota("k", "a").await.unwrap().unwrap();
    fault.down.store(true, Ordering::SeqCst);
    drop(held);
    tokio::time::sleep(outage).await;
    fault.down.store(false, Ordering::SeqCst);
}

#[tokio::test]
async fn refund_after_a_long_outage_frees_the_unit_without_a_charge() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    let (stop, flushing) = flusher(&auth);
    refund_during_outage(&auth, &fault, Duration::from_secs(10)).await;
    let freed = tokio::time::timeout(Duration::from_secs(12), async {
        while ledger(&pg).await[4] != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(freed.is_ok(), "never refunded: {:?}", ledger(&pg).await);
    assert_eq!(ledger(&pg).await, [0, 0, 0, 0, 0, 0]);
    stop.send_replace(true);
    flushing.await.unwrap();
    pg.cleanup().await;
}

#[tokio::test]
async fn failed_refund_is_repeated_on_exit() {
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, 1).await;
    let (url, fault) = relay(&pg).await;
    let auth = gateway(&url);
    refund_during_outage(&auth, &fault, Duration::from_secs(3)).await;
    assert_eq!(ledger(&pg).await, [0, 0, 0, 0, 1, 1]);
    auth.drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(ledger(&pg).await, [0, 0, 0, 0, 0, 0]);
    pg.cleanup().await;
}

const PEER: &str = "VM2_TEST_HOT_KEY_PEER_PORT";
const TEST: &str =
    "auth::request_quota_tests::faults::two_processes_share_one_hot_key_to_the_last_unit";
const QUOTA: i64 = 60;
const ROUNDS: u8 = 3;
const CALLERS: u64 = 40;

async fn contend(url: &str, mut peer: TcpStream) -> (i64, i64) {
    let auth = gateway(url);
    let (mut settled, mut failed) = (0, 0);
    for round in 0..ROUNDS {
        assert_eq!(barrier(&mut peer, round).await, round);
        let mut calls = tokio::task::JoinSet::new();
        for i in 0..CALLERS {
            let auth = auth.clone();
            calls.spawn(async move {
                let id = format!("{}-{round}-{i}", std::process::id());
                let call = auth.reserve_for_dispatch("k", "same", &id, true);
                let result = if i % 5 == 0 {
                    match tokio::time::timeout(Duration::from_millis(i % 7), call).await {
                        Ok(result) => result,
                        Err(_) => return (0, 0),
                    }
                } else {
                    call.await
                };
                let held = match result {
                    Ok(Some(held)) => held,
                    Ok(None) => return (0, 0),
                    Err(_) => return (0, 1),
                };
                if i % 5 == 1 {
                    return (0, 0);
                }
                held.record_billing_delta(usage()).await.unwrap();
                if i % 5 == 2 {
                    held.record_billing_delta(usage()).await.unwrap();
                }
                (1, 0)
            });
        }
        while let Some(done) = calls.join_next().await {
            let (s, f) = done.unwrap();
            settled += s;
            failed += f;
        }
    }
    loop {
        let mut all = Vec::new();
        for _ in 0..auth.db.pool().status().max_size {
            all.push(auth.db.pool().get().await.unwrap());
        }
        let left: i64 = all[0]
            .query_one(
                "SELECT count(*) FROM request_quota_holds WHERE owner_id=$1",
                &[&auth.instance_id],
            )
            .await
            .unwrap()
            .get(0);
        drop(all);
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (settled, failed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_processes_share_one_hot_key_to_the_last_unit() {
    if let Ok(p) = std::env::var(PEER) {
        let url = crate::db::test_pg::test_pg_url().unwrap();
        assert!(url.contains("search_path%3Dt_reqhold_"));
        let peer = TcpStream::connect(("127.0.0.1", p.parse::<u16>().unwrap()))
            .await
            .unwrap();
        let (settled, failed) = contend(&url, peer).await;
        println!("\nhot-key settled={settled} failed={failed}");
        return;
    }
    let Some(pg) = fixture().await else { return };
    set_quota(&pg, QUOTA).await;
    let peak = std::sync::atomic::AtomicI64::new(0);
    let server = listen().await;
    let child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(PEER, port(&server).to_string())
        .env("VM2API_TEST_PG_URL", &pg.url)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let watch = async {
        let db = pg.pool.get().await.unwrap();
        loop {
            let spent: i64 = db
                .query_one(
                    "SELECT quota_requests_used+(SELECT count(*) FROM request_quota_holds
                      WHERE api_key_id='k') FROM api_keys WHERE id='k'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert!(spent <= QUOTA, "overdraft: {spent} of {QUOTA}");
            peak.fetch_max(spent, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let run = async {
        let (peer, _) = server.accept().await.unwrap();
        let own = contend(&pg.url, peer).await;
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix("hot-key settled="))
            .expect("peer report");
        let (settled, failed) = line.split_once(" failed=").unwrap();
        (
            own,
            (
                settled.parse::<i64>().unwrap(),
                failed.parse::<i64>().unwrap(),
            ),
        )
    };
    let (own, other) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            done = run => done,
            () = watch => unreachable!(),
        }
    })
    .await
    .expect("two gateways did not finish");
    let total = own.0 + other.0;
    eprintln!("hot key own={own:?} peer={other:?} peak={peak:?} quota={QUOTA}");
    assert!(own.0 > 0 && other.0 > 0, "both processes must win units");
    assert_eq!(ledger(&pg).await, [total, total, 42 * total, total, 0, 0]);
    let auth = store(&pg);
    let mut rest = Vec::new();
    while let Some(hold) = auth.reserve_request_quota("k", "rest").await.unwrap() {
        rest.push(hold);
        assert!(rest.len() as i64 <= QUOTA);
    }
    assert_eq!(total + rest.len() as i64, QUOTA);
    for hold in &rest {
        hold.record_billing_delta(usage()).await.unwrap();
    }
    assert_eq!(ledger(&pg).await, [QUOTA, QUOTA, 42 * QUOTA, QUOTA, 0, 0]);
    pg.cleanup().await;
}
