use super::js_compat::{iso_from_ms, shanghai_usage_day};
use super::{Vm2Result, Vm2RiskStore, map_pg_err};
use crate::error::StoreError;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

pub const DETAIL_RETENTION_DAYS: i64 = 30;
const PRUNE_EVERY_MS: i64 = 60_000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JevUsageEvent {
    pub id: String,
    pub created_at: String,
    pub request_id: String,
    pub provider: String,
    pub model: String,
    pub key_fingerprint: String,
    pub phase: String,
    pub http_status: Option<i32>,
    pub outcome: String,
    pub duration_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub estimated_cost_nano_usd: Option<i64>,
    pub input_nano_usd_per_token: Option<i64>,
    pub output_nano_usd_per_token: Option<i64>,
    pub pricing_basis: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevTotals {
    pub requests: i64,
    pub successful: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub unknown_usage_requests: i64,
    pub estimated_cost_nano_usd: i64,
    pub unknown_cost_requests: i64,
}

impl JevTotals {
    pub fn of_event(e: &JevUsageEvent) -> Self {
        JevTotals {
            requests: 1,
            successful: i64::from(e.outcome == "success"),
            input_tokens: e.input_tokens.unwrap_or(0),
            output_tokens: e.output_tokens.unwrap_or(0),
            unknown_usage_requests: i64::from(
                e.input_tokens.is_none() || e.output_tokens.is_none(),
            ),
            estimated_cost_nano_usd: e.estimated_cost_nano_usd.unwrap_or(0),
            unknown_cost_requests: i64::from(e.estimated_cost_nano_usd.is_none()),
        }
    }
}

/// Lock totals rows `'all'` first, then by day, in every writer to prevent deadlocks.
const RECORD_SQL: &str = "WITH src AS (
  SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[],
    $7::text[], $8::int4[], $9::text[], $10::int8[], $11::int8[], $12::int8[], $13::int8[],
    $14::int8[], $15::int8[], $16::text[], $17::text[], $18::int8[], $19::int8[], $20::int8[],
    $21::int8[], $22::int8[], $23::int8[], $24::int8[])
  AS s(id, created_at, request_id, provider, model, key_fingerprint, phase, http_status, outcome,
    duration_ms, input_tokens, output_tokens, estimated_cost_nano_usd, input_nano_usd_per_token,
    output_nano_usd_per_token, pricing_basis, day, n_requests, n_successful, n_input, n_output,
    n_unknown_usage, n_cost, n_unknown_cost)
), ev AS (
  INSERT INTO jev_usage_events (id, created_at, request_id, provider, model, key_fingerprint, phase,
    http_status, outcome, duration_ms, input_tokens, output_tokens, estimated_cost_nano_usd,
    input_nano_usd_per_token, output_nano_usd_per_token, pricing_basis)
  SELECT id, created_at, request_id, provider, model, key_fingerprint, phase, http_status, outcome,
    duration_ms, input_tokens, output_tokens, estimated_cost_nano_usd, input_nano_usd_per_token,
    output_nano_usd_per_token, pricing_basis
  FROM src ORDER BY id
  ON CONFLICT (id) DO NOTHING
  RETURNING id
)
INSERT INTO jev_usage_totals AS t (period, requests, successful, input_tokens, output_tokens,
  unknown_usage_requests, estimated_cost_nano_usd, unknown_cost_requests)
SELECT p.period, sum(n_requests)::int8, sum(n_successful)::int8, sum(n_input)::int8,
  sum(n_output)::int8, sum(n_unknown_usage)::int8, sum(n_cost)::int8, sum(n_unknown_cost)::int8
FROM src JOIN ev USING (id) CROSS JOIN LATERAL (VALUES ('all'), (src.day)) AS p(period)
GROUP BY p.period
ORDER BY p.period <> 'all', p.period
ON CONFLICT (period) DO UPDATE SET
  requests = t.requests + excluded.requests,
  successful = t.successful + excluded.successful,
  input_tokens = t.input_tokens + excluded.input_tokens,
  output_tokens = t.output_tokens + excluded.output_tokens,
  unknown_usage_requests = t.unknown_usage_requests + excluded.unknown_usage_requests,
  estimated_cost_nano_usd = t.estimated_cost_nano_usd + excluded.estimated_cost_nano_usd,
  unknown_cost_requests = t.unknown_cost_requests + excluded.unknown_cost_requests";

const WRITE_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_millis(100);

fn usage_day(e: &JevUsageEvent) -> Option<String> {
    shanghai_usage_day(&e.created_at).filter(|d| !d.is_empty() && d != "all")
}

fn is_bad_row(err: &StoreError) -> bool {
    matches!(err, StoreError::Database(msg)
        if msg.contains("(sqlstate=22") || msg.contains("(sqlstate=23"))
}

#[derive(Clone)]
pub struct JevUsageRepo {
    store: Vm2RiskStore,
}

impl JevUsageRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    /// Retries preserve ids so lost COMMIT replies never double-count; bad rows are isolated.
    pub async fn record_batch(&self, events: &[JevUsageEvent]) -> usize {
        let mut seen = HashSet::with_capacity(events.len());
        let mut failed = 0;
        let mut rows = Vec::with_capacity(events.len());
        for e in events {
            match usage_day(e) {
                None => failed += 1,
                Some(day) if seen.insert(e.id.as_str()) => rows.push((e, day)),
                Some(_) => {}
            }
        }
        match self.write_with_retry(&rows).await {
            Ok(()) => {}
            Err(e) if is_bad_row(&e) && rows.len() > 1 => {
                for (i, row) in rows.iter().enumerate() {
                    match self.write_with_retry(std::slice::from_ref(row)).await {
                        Ok(()) => {}
                        Err(e) if is_bad_row(&e) => failed += 1,
                        Err(e) => {
                            tracing::warn!(error = %e, rows = rows.len() - i, "jev usage rows lost");
                            failed += rows.len() - i;
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, rows = rows.len(), "jev usage batch lost");
                failed += rows.len();
            }
        }
        if failed < events.len()
            && let Err(e) = self.maybe_prune().await
        {
            tracing::warn!(error = %e, "jev usage prune failed");
        }
        failed
    }

    async fn write_with_retry(&self, rows: &[(&JevUsageEvent, String)]) -> Vm2Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut attempt = 1;
        loop {
            match self.write(rows).await {
                Err(e) if !is_bad_row(&e) && attempt < WRITE_ATTEMPTS => {
                    tokio::time::sleep(RETRY_DELAY * attempt).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    async fn write(&self, rows: &[(&JevUsageEvent, String)]) -> Vm2Result<()> {
        let c = self.store.get_conn().await?;
        Self::write_rows(&c, rows).await
    }

    pub async fn probe_once(
        &self,
        fingerprint: &str,
        scope: &str,
        since: &str,
        attempt: impl Future<Output = Option<JevUsageEvent>> + Send,
    ) -> Vm2Result<Option<JevUsageEvent>> {
        let pooled = tokio::time::timeout(Duration::from_millis(250), self.store.get_conn())
            .await
            .map_err(|_| StoreError::Timeout("JEV probe pool checkout timed out".into()))??;
        let session = deadpool_postgres::Object::take(pooled);
        let locked: bool = session
            .query_one(
                "SELECT pg_try_advisory_lock(hashtextextended('jev:probe:' || $1::text, 0))",
                &[&fingerprint],
            )
            .await
            .map_err(map_pg_err)?
            .get(0);
        if !locked {
            return Ok(None);
        }
        let prior = session
            .query_opt(
                "SELECT created_at, request_id, http_status, outcome, duration_ms FROM jev_usage_events
             WHERE key_fingerprint = $1 AND created_at > $2 AND starts_with(request_id, $3)
               AND substr(id, 15, 1) = '8'
             ORDER BY created_at DESC, id DESC LIMIT 1",
                &[&fingerprint, &since, &scope],
            )
            .await
            .map_err(map_pg_err)?;
        if let Some(row) = prior {
            return Ok(Some(JevUsageEvent {
                created_at: row.get(0),
                request_id: row.get(1),
                http_status: row.get(2),
                outcome: row.get(3),
                duration_ms: row.get(4),
                ..Default::default()
            }));
        }
        let Some(event) = attempt.await else {
            return Ok(None);
        };
        let day = usage_day(&event)
            .ok_or_else(|| StoreError::Database("invalid JEV probe timestamp".into()))?;
        Self::write_rows(&session, &[(&event, day)]).await?;
        Ok(Some(event))
    }

    async fn write_rows(
        c: &tokio_postgres::Client,
        rows: &[(&JevUsageEvent, String)],
    ) -> Vm2Result<()> {
        fn col<'a, T>(
            rows: &'a [(&'a JevUsageEvent, String)],
            f: impl Fn(&'a JevUsageEvent) -> T,
        ) -> Vec<T> {
            rows.iter().map(|(e, _)| f(e)).collect()
        }
        let days: Vec<&str> = rows.iter().map(|(_, day)| day.as_str()).collect();
        let amounts = col(rows, JevTotals::of_event);
        let sum = |f: fn(&JevTotals) -> i64| amounts.iter().map(f).collect::<Vec<i64>>();
        c.execute(
            RECORD_SQL,
            &[
                &col(rows, |e| e.id.as_str()),
                &col(rows, |e| e.created_at.as_str()),
                &col(rows, |e| e.request_id.as_str()),
                &col(rows, |e| e.provider.as_str()),
                &col(rows, |e| e.model.as_str()),
                &col(rows, |e| e.key_fingerprint.as_str()),
                &col(rows, |e| match e.phase.as_str() {
                    "shadow" => "shadow",
                    _ => "primary",
                }),
                &col(rows, |e| e.http_status),
                &col(rows, |e| e.outcome.as_str()),
                &col(rows, |e| e.duration_ms),
                &col(rows, |e| e.input_tokens),
                &col(rows, |e| e.output_tokens),
                &col(rows, |e| e.estimated_cost_nano_usd),
                &col(rows, |e| e.input_nano_usd_per_token),
                &col(rows, |e| e.output_nano_usd_per_token),
                &col(rows, |e| e.pricing_basis.as_str()),
                &days,
                &sum(|t| t.requests),
                &sum(|t| t.successful),
                &sum(|t| t.input_tokens),
                &sum(|t| t.output_tokens),
                &sum(|t| t.unknown_usage_requests),
                &sum(|t| t.estimated_cost_nano_usd),
                &sum(|t| t.unknown_cost_requests),
            ],
        )
        .await
        .map_err(map_pg_err)?;
        Ok(())
    }

    pub async fn maybe_prune(&self) -> Vm2Result<()> {
        let now = self.store.now_ms();
        let next = self.store.jev_next_prune_at();
        let due = next.load(Ordering::SeqCst);
        if now >= due
            && next
                .compare_exchange(
                    due,
                    now + PRUNE_EVERY_MS,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
        {
            self.prune(now).await?;
        }
        Ok(())
    }

    pub async fn prune(&self, now_ms: i64) -> Vm2Result<(u64, u64)> {
        let c = self.store.get_conn().await?;
        let a = c
            .execute(
                "DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < $1 ORDER BY created_at, id LIMIT 500)",
                &[&iso_from_ms(now_ms - DETAIL_RETENTION_DAYS * 86_400_000)],
            )
            .await
            .map_err(map_pg_err)?;
        let cutoff_day =
            shanghai_usage_day(&iso_from_ms(now_ms - 90 * 86_400_000)).unwrap_or_default();
        let b = c
            .execute(
                "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < $1 LIMIT 32)",
                &[&cutoff_day],
            )
            .await
            .map_err(map_pg_err)?;
        Ok((a, b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{GatewayCache, GatewayCacheConfig};
    use crate::db::test_pg::IsolatedPgSchema;
    use std::sync::Arc;

    const DDL: &str = "CREATE TABLE jev_usage_events (
        id TEXT PRIMARY KEY, created_at TEXT NOT NULL, request_id TEXT NOT NULL DEFAULT '',
        provider TEXT NOT NULL, model TEXT NOT NULL, key_fingerprint TEXT NOT NULL,
        http_status INTEGER, outcome TEXT NOT NULL, duration_ms BIGINT NOT NULL,
        input_tokens BIGINT, output_tokens BIGINT, estimated_cost_nano_usd BIGINT,
        input_nano_usd_per_token BIGINT, output_nano_usd_per_token BIGINT,
        pricing_basis TEXT NOT NULL,
        phase TEXT NOT NULL DEFAULT 'primary' CHECK (phase IN ('primary', 'shadow')));
      CREATE TABLE jev_usage_totals (
        period TEXT PRIMARY KEY, requests BIGINT NOT NULL DEFAULT 0,
        successful BIGINT NOT NULL DEFAULT 0, input_tokens BIGINT NOT NULL DEFAULT 0,
        output_tokens BIGINT NOT NULL DEFAULT 0, unknown_usage_requests BIGINT NOT NULL DEFAULT 0,
        estimated_cost_nano_usd BIGINT NOT NULL DEFAULT 0,
        unknown_cost_requests BIGINT NOT NULL DEFAULT 0)";

    async fn open(tag: &str) -> Option<(IsolatedPgSchema, JevUsageRepo)> {
        let pg = IsolatedPgSchema::open(tag, 2).await?;
        pg.pool
            .get()
            .await
            .unwrap()
            .batch_execute(DDL)
            .await
            .unwrap();
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let repo = JevUsageRepo::new(Vm2RiskStore::new(pg.db(), cache));
        Some((pg, repo))
    }

    async fn dump(pg: &IsolatedPgSchema) -> Vec<String> {
        let c = pg.pool.get().await.unwrap();
        c.query(
            "SELECT line FROM (
               SELECT 1 AS part, id AS key, row_to_json(e)::text AS line FROM jev_usage_events e
               UNION ALL
               SELECT 2, period, row_to_json(t)::text FROM jev_usage_totals t
             ) x ORDER BY part, key",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
    }

    async fn totals(pg: &IsolatedPgSchema, period: &str) -> Vec<i64> {
        let c = pg.pool.get().await.unwrap();
        let r = c
            .query_one(
                "SELECT requests, successful, input_tokens, output_tokens, unknown_usage_requests,
                   estimated_cost_nano_usd, unknown_cost_requests
                 FROM jev_usage_totals WHERE period = $1",
                &[&period],
            )
            .await
            .unwrap();
        (0..7).map(|i| r.get(i)).collect()
    }

    fn event(id: &str, created_at: &str) -> JevUsageEvent {
        JevUsageEvent {
            id: id.into(),
            created_at: created_at.into(),
            request_id: format!("req-{id}"),
            provider: "custom".into(),
            model: "judge".into(),
            phase: "primary".into(),
            http_status: Some(200),
            outcome: "success".into(),
            duration_ms: 12,
            input_tokens: Some(100),
            output_tokens: Some(7),
            estimated_cost_nano_usd: Some(900),
            pricing_basis: "configured".into(),
            ..Default::default()
        }
    }

    fn two_days() -> [String; 2] {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        [iso_from_ms(now - 86_400_000), iso_from_ms(now)]
    }

    #[tokio::test]
    async fn recovery_slow_probe_leaves_pool_capacity_for_business() {
        let Some((pg, repo)) = open("jev_capacity").await else {
            return;
        };
        let [since, now] = two_days();
        let held = pg.pool.get().await.unwrap();
        let attempt = async {
            let business = tokio::time::timeout(Duration::from_millis(500), pg.pool.get()).await;
            assert!(
                business.is_ok(),
                "a slow probe monopolized the last pool slot"
            );
            let available = business.unwrap().unwrap();
            assert_eq!(
                available
                    .query_one("SELECT 1::int", &[])
                    .await
                    .unwrap()
                    .get::<_, i32>(0),
                1
            );
            let in_tx: bool = held.query_one(
                "SELECT a.xact_start IS NOT NULL FROM pg_stat_activity a JOIN pg_locks l USING (pid)
                 WHERE a.datname=current_database() AND l.locktype='advisory' AND l.granted
                   AND l.objid=(hashtextextended('jev:probe:capacitykey',0) & 4294967295)::oid",
                &[],
            ).await.unwrap().get(0);
            assert!(!in_tx, "HTTP must not hold an idle transaction");
            Some(event("probe-capacity", &now))
        };
        let result = repo
            .probe_once("capacitykey", "auto-probe:capacity:", &since, attempt)
            .await
            .unwrap();
        assert!(result.is_some());
        drop(held);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn recovery_pool_exhaustion_and_cancellation_never_leak_a_probe_lock() {
        let Some((pg, repo)) = open("jev_cancel").await else {
            return;
        };
        let [since, _] = two_days();
        let held = (pg.pool.get().await.unwrap(), pg.pool.get().await.unwrap());
        let fp = "cancelkey";
        let scope = "auto-probe:cancel:";
        let blocked = repo.probe_once(fp, scope, &since, async { panic!("uncoordinated probe") });
        let err = tokio::time::timeout(Duration::from_secs(1), blocked)
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, StoreError::Timeout(_)));
        drop(held);
        let started = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let task = tokio::spawn(async move {
            repo.probe_once(fp, scope, &since, async {
                signal.notify_one();
                std::future::pending().await
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let business = pg.pool.get().await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            business.query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended('jev:probe:' || $1::text,0))",
                &[&fp],
            ),
        )
        .await
        .unwrap()
        .unwrap();
        drop(business);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn concurrent_probes_share_one_attempt_and_committed_result() {
        let Some((pg, repo)) = open("jev_probe").await else {
            return;
        };
        let [since, now] = two_days();
        let fp = "abcdef123456";
        let scope = "auto-probe:example:";
        let notification = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let winner = repo.probe_once(fp, scope, &since, async {
            notification.notify_one();
            release.notified().await;
            Some(JevUsageEvent {
                key_fingerprint: fp.into(),
                request_id: format!("{scope}-1"),
                ..event("00000000-0000-8000-8000-000000000001", &now)
            })
        });
        let loser = async {
            notification.notified().await;
            let other = repo
                .probe_once(fp, scope, &since, async { panic!("duplicate attempt") })
                .await
                .unwrap();
            assert!(other.is_none());
            release.notify_one();
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(winner, loser)
        })
        .await
        .unwrap();
        let result = result.unwrap().unwrap();
        assert_eq!(result.outcome, "success");
        let reused = repo
            .probe_once(fp, scope, &since, async { panic!("jitter duplicate") })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reused.outcome, "success");
        assert_eq!(reused.created_at, result.created_at);
        assert_eq!(reused.duration_ms, result.duration_ms);
        assert_eq!(totals(&pg, "all").await[0], 1);
        pg.cleanup().await;
    }

    #[tokio::test]
    async fn a_batch_equals_single_writes_and_a_replay_adds_nothing() {
        let Some((pg, repo)) = open("jev_batch").await else {
            return;
        };
        let (single_pg, single) = open("jev_single").await.unwrap();
        let [yesterday, today] = two_days();
        let events = [
            event("a", &yesterday),
            event("b", &today),
            JevUsageEvent {
                phase: "shadow".into(),
                http_status: None,
                outcome: "network_error".into(),
                input_tokens: None,
                output_tokens: None,
                estimated_cost_nano_usd: None,
                ..event("c", &today)
            },
        ];
        for e in &events {
            assert_eq!(single.record_batch(std::slice::from_ref(e)).await, 0);
        }
        assert_eq!(repo.record_batch(&events).await, 0);
        let written = dump(&pg).await;
        assert_eq!(written, dump(&single_pg).await);
        assert_eq!(totals(&pg, "all").await, [3, 2, 200, 14, 1, 1800, 1]);
        let day = shanghai_usage_day(&today).unwrap();
        assert_eq!(totals(&pg, &day).await, [2, 1, 100, 7, 1, 900, 1]);

        assert_eq!(repo.record_batch(&events).await, 0);
        assert_eq!(dump(&pg).await, written);
        let mixed = [event("b", &today), event("d", &today), event("d", &today)];
        assert_eq!(repo.record_batch(&mixed).await, 0);
        assert_eq!(totals(&pg, "all").await, [4, 3, 300, 21, 1, 2700, 1]);
        assert_eq!(totals(&pg, &day).await, [3, 2, 200, 14, 1, 1800, 1]);
        pg.cleanup().await;
        single_pg.cleanup().await;
    }

    #[tokio::test]
    async fn bad_rows_do_not_take_the_batch_down() {
        let Some((pg, repo)) = open("jev_bad").await else {
            return;
        };
        let [_, today] = two_days();
        let events = [
            event("a", &today),
            event("no-day", "not a date"),
            JevUsageEvent {
                request_id: "req\0".into(),
                ..event("nul", &today)
            },
            event("b", &today),
        ];
        assert_eq!(repo.record_batch(&events).await, 2);
        assert_eq!(totals(&pg, "all").await, [2, 2, 200, 14, 0, 1800, 0]);
        assert_eq!(dump(&pg).await.len(), 4, "two events, 'all' and one day");
        pg.cleanup().await;
    }
}
