//! Experimental shared admission in front of the wired gateway, never a production flag.
//! PG hard quota and local scheduler leases stay mandatory on both arms.
use super::*;
use gateway_store::PgPool;
use redis::{aio::MultiplexedConnection, streams::StreamRangeReply};
use std::{
    error::Error,
    time::{SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const DDL: &str = "CREATE TABLE IF NOT EXISTS dispatch_events(
 op text NOT NULL, rid text NOT NULL, phase text NOT NULL,
 slot integer NOT NULL, body text NOT NULL, PRIMARY KEY(op,phase))";
const PROJECT: &str = "INSERT INTO dispatch_events(op,rid,phase,slot,body)
 SELECT op,rid,phase,slot,body FROM jsonb_to_recordset($1::text::jsonb)
 AS e(op text,rid text,phase text,slot integer,body text)
 ON CONFLICT(op,phase) DO NOTHING";

#[derive(Clone)]
pub(super) struct Board {
    pg: PgPool,
    conn: MultiplexedConnection,
    script: redis::Script,
    owners: String,
    inbox: String,
    log: String,
    queues: [String; 3],
    mode: String,
    pub on_eof: bool,
    // Per-event projection latency, in us, keyed by synthetic request ID.
    lag: Arc<Mutex<HashMap<String, u64>>>,
}

pub(super) struct Permit {
    pub op: String,
    pub slot: i64,
    pub receipt: u64,
    pub wait: u64,
    pub matching: u64,
    pub backlog: u64,
}

impl Board {
    pub async fn open(pg: PgPool, prefix: &str, mode: &str) -> Result<Self> {
        assert!(matches!(mode, "pg" | "redis"));
        let client = redis::Client::open(env::var("VM2API_TEST_REDIS_STATE_URL")?)?;
        let mut conn = timeout(
            Duration::from_secs(1),
            client.get_multiplexed_async_connection(),
        )
        .await??;
        let config: HashMap<String, String> = redis::cmd("CONFIG")
            .arg("GET")
            .arg("appendonly")
            .arg("appendfsync")
            .arg("maxmemory-policy")
            .query_async(&mut conn)
            .await?;
        assert_eq!(config["appendonly"], "yes");
        assert_eq!(config["appendfsync"], "always");
        assert_eq!(config["maxmemory-policy"], "noeviction");
        Ok(Self {
            pg,
            conn,
            mode: mode.into(),
            script: redis::Script::new(include_str!("board.lua")),
            on_eof: env::var("DISPATCH_RELEASE").as_deref() == Ok("eof"),
            owners: format!("{{{prefix}}}:owners"),
            inbox: format!("{{{prefix}}}:inbox"),
            log: format!("{{{prefix}}}:events"),
            lag: Default::default(),
            queues: ["normal", "special", "tickets"].map(|q| format!("{{{prefix}}}:{q}")),
        })
    }
    pub async fn init(&self) -> Result<()> {
        let db = self.pg.get().await?;
        for setting in ["fsync", "synchronous_commit", "full_page_writes"] {
            let value: String = db
                .query_one("SELECT current_setting($1)", &[&setting])
                .await?
                .get(0);
            assert_eq!(value, "on");
        }
        db.batch_execute(DDL).await?;
        Ok(())
    }
    async fn step(
        &self,
        action: &str,
        op: &str,
        rid: &str,
        restricted: bool,
        body: &str,
    ) -> Result<(i64, u64, u64)> {
        let mut c = self.conn.clone();
        Ok(self
            .script
            .key(&self.owners)
            .key(&self.inbox)
            .key(&self.log)
            .key(&self.queues[0])
            .key(&self.queues[1])
            .key(&self.queues[2])
            .arg(action)
            .arg(op)
            .arg(rid)
            .arg(u8::from(restricted))
            .arg(body)
            .invoke_async(&mut c)
            .await?)
    }
    async fn receipt(&self, op: &str, rid: &str, body: &str) -> Result<()> {
        let db = self.pg.get().await?;
        let stmt = db
            .prepare_cached(
                "INSERT INTO dispatch_events VALUES($1,$2,'accepted',0,$3)
            ON CONFLICT(op,phase) DO NOTHING",
            )
            .await?;
        let n = db.execute(&stmt, &[&op, &rid, &body]).await?;
        if n == 0 {
            db.query_one("SELECT 1 FROM dispatch_events WHERE op=$1 AND rid=$2 AND phase='accepted' AND body=$3",
                &[&op,&rid,&body]).await?;
        }
        Ok(())
    }
    pub async fn admit(
        &self,
        op: String,
        rid: &str,
        restricted: bool,
        body: &str,
    ) -> Result<Permit> {
        let start = Instant::now();
        if self.mode == "pg" {
            self.receipt(&op, rid, body).await?;
        }
        let mut receipt = if self.mode == "pg" {
            us(Instant::now(), start)
        } else {
            0
        };
        let mut backlog = 0;
        let mut queued = None;
        for attempt in 0..500 {
            let before = Instant::now();
            let (slot, pending, free) = self.step(&self.mode, &op, rid, restricted, body).await?;
            let after = Instant::now();
            // Redis receipt and first match share a single script round trip.
            if attempt == 0 && self.mode == "redis" {
                receipt = us(after, start);
            }
            backlog = backlog.max(pending);
            if slot < 0 {
                return Err(format!("duplicate or backpressure ({slot})").into());
            }
            let expected = [83, 29, 66, 14]
                .into_iter()
                .enumerate()
                .find(|(i, s)| free & (1 << i) != 0 && (!restricted || matches!(s, 29 | 14)))
                .map_or(0, |(_, s)| s);
            assert_eq!(slot, expected, "priority/compatibility mismatch");
            if slot > 0 {
                return Ok(Permit {
                    op,
                    slot,
                    receipt,
                    matching: us(after, before),
                    backlog,
                    wait: queued.map_or(0, |t| us(before, t)),
                });
            }
            queued.get_or_insert(after);
            sleep(Duration::from_millis(1)).await;
        }
        Err("board wait exhausted".into())
    }
    pub async fn release(&self, p: &Permit, rid: &str) -> Result<u64> {
        let (status, backlog, _) = self
            .step("release", &p.op, rid, false, &p.slot.to_string())
            .await?;
        assert_eq!(status, 1);
        Ok(backlog)
    }
    pub async fn terminal(&self, p: &Permit, rid: &str, rejected: bool) -> Result<u64> {
        let (status, backlog, _) = self
            .step(
                if rejected { "reject" } else { "return" },
                &p.op,
                rid,
                false,
                &p.slot.to_string(),
            )
            .await?;
        assert_eq!(status, 1);
        Ok(backlog)
    }
    pub async fn await_rejection(&self, p: &Permit) -> Result<()> {
        for _ in 0..100 {
            let count: i64 = self
                .pg
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM dispatch_events WHERE op=$1
                AND phase IN ('accepted','matched','released','rejected')",
                    &[&p.op],
                )
                .await?
                .get(0);
            if count == 4 {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
        Err("rejection not projected".into())
    }
    // Single consumer. PG autocommit must finish before XDEL. Starting a fresh
    // consumer after a crash repeats the same immutable (op, phase) rows.
    pub async fn project(&self, ack: bool) -> Result<usize> {
        let mut c = self.conn.clone();
        let batch: StreamRangeReply = redis::cmd("XRANGE")
            .arg(&self.log)
            .arg("-")
            .arg("+")
            .arg("COUNT")
            .arg(64)
            .query_async(&mut c)
            .await?;
        if batch.ids.is_empty() {
            return Ok(0);
        }
        let mut data = Vec::new();
        let mut ids = Vec::new();
        for item in &batch.ids {
            let mut row = HashMap::new();
            for field in ["op", "rid", "phase", "slot", "body"] {
                row.insert(
                    field,
                    item.get::<String>(field).ok_or("missing stream field")?,
                );
            }
            data.push(row);
            ids.push(item.id.as_str());
        }
        let db = self.pg.get().await?;
        let stmt = db.prepare_cached(PROJECT).await?;
        let payload = serde_json::to_string(&data)?;
        let inserted = db.execute(&stmt, &[&payload]).await?;
        if inserted != ids.len() as u64 {
            // A key collision is safe to acknowledge only for the same immutable event.
            let identical: i64 = db
                .query_one(
                    "SELECT count(*) FROM jsonb_to_recordset($1::text::jsonb)
                AS e(op text,rid text,phase text,slot integer,body text)
                JOIN dispatch_events USING(op,rid,phase,slot,body)",
                    &[&payload],
                )
                .await?
                .get(0);
            if identical != ids.len() as i64 {
                return Err("conflicting event replay".into());
            }
        }
        drop(db);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
        for (row, id) in data.iter().zip(&ids) {
            let created = id
                .split_once('-')
                .ok_or("invalid stream ID")?
                .0
                .parse::<u64>()?
                * 1000;
            let lag = now.saturating_sub(created);
            self.lag
                .lock()
                .entry(row["rid"].clone())
                .and_modify(|v| *v = (*v).max(lag))
                .or_insert(lag);
        }
        if ack {
            let deleted: usize = redis::cmd("XDEL")
                .arg(&self.log)
                .arg(&ids)
                .query_async(&mut c)
                .await?;
            assert_eq!(deleted, ids.len());
        }
        Ok(ids.len())
    }
    pub fn projector(&self) -> tokio::task::JoinHandle<()> {
        let b = self.clone();
        tokio::spawn(async move {
            loop {
                if b.project(true).await.unwrap() == 0 {
                    sleep(Duration::from_millis(4)).await;
                }
            }
        })
    }
    pub async fn verify(&self, n: usize, rows: &mut [serde_json::Value]) -> Result<()> {
        let mut c = self.conn.clone();
        for _ in 0..300 {
            if redis::cmd("XLEN")
                .arg(&self.log)
                .query_async::<usize>(&mut c)
                .await?
                == 0
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            redis::cmd("XLEN")
                .arg(&self.log)
                .query_async::<usize>(&mut c)
                .await?,
            0
        );
        assert_eq!(
            redis::cmd("HLEN")
                .arg(&self.owners)
                .query_async::<usize>(&mut c)
                .await?,
            0
        );
        for q in &self.queues[..2] {
            assert_eq!(
                redis::cmd("ZCARD")
                    .arg(q)
                    .query_async::<usize>(&mut c)
                    .await?,
                0
            );
        }
        let states: Vec<String> = redis::cmd("HVALS")
            .arg(&self.inbox)
            .query_async(&mut c)
            .await?;
        assert_eq!(states.len(), n);
        assert!(states.iter().all(|s| s == "done"));
        let db = self.pg.get().await?;
        let good = db
            .query_one(
                "SELECT count(*) FROM dispatch_events a
              JOIN dispatch_events m USING (op,rid) JOIN dispatch_events r USING (op,rid)
              JOIN dispatch_events f USING (op,rid)
              WHERE a.phase='accepted' AND m.phase='matched' AND r.phase='returned'
                AND f.phase='released' AND f.slot=m.slot
                AND a.slot=0 AND m.slot=r.slot AND m.slot IN (83,29,66,14)
                AND position(a.rid in a.body)>0",
                &[],
            )
            .await?;
        assert_eq!(good.get::<_, i64>(0), n as i64);
        let count: i64 = db
            .query_one("SELECT count(*) FROM dispatch_events", &[])
            .await?
            .get(0);
        assert_eq!(count, 4 * n as i64);
        if !rows.is_empty() {
            // The pre-gateway event carries the workload ID. Bind it to the
            // independent Rust ingress returned by that exact HTTP response.
            let links = serde_json::to_string(rows)?;
            let joined = db
                .query_one(
                    "SELECT count(DISTINCT e.rid), count(DISTINCT u.request_id)
                 FROM jsonb_to_recordset($1::text::jsonb) AS link(id text, ingress_id text)
                 JOIN dispatch_events e ON e.rid=link.id AND e.phase='accepted'
                 JOIN usage_logs u ON u.request_id=link.ingress_id AND u.status=200
                 JOIN request_attempts t ON t.request_id=u.request_id",
                    &[&links],
                )
                .await?;
            assert_eq!(joined.get::<_, i64>(0), rows.len() as i64);
            assert_eq!(joined.get::<_, i64>(1), rows.len() as i64);
        }
        for r in rows {
            r["projection"] = json!(self.lag.lock()[r["id"].as_str().unwrap()]);
        }
        Ok(())
    }
    pub async fn cleanup(&self) -> Result<()> {
        let mut c = self.conn.clone();
        redis::cmd("DEL")
            .arg(&self.inbox)
            .arg(&self.log)
            .arg(&self.queues[..])
            .query_async::<usize>(&mut c)
            .await?;
        Ok(())
    }
}

// Each phase is a new OS process. The runner controls only its own two
// disposable containers, and preserves their volumes across SIGKILL.
#[tokio::test]
#[ignore = "run-dispatch.sh controls PG and Redis restarts"]
async fn recovery() -> Result<()> {
    let mode = env::var("DISPATCH_MODE")?;
    let phase = env::var("DISPATCH_STEP")?;
    if phase == "seed" {
        let pg = TestPg::open("dispatchfault").await.unwrap();
        println!("SCHEMA {}", pg.schema);
        let b = Board::open(pg.pool.clone(), &pg.schema, &mode).await?;
        b.init().await?;
        for (op, restricted, want) in [
            ("a", false, 83),
            ("b", true, 29),
            ("c", true, 14),
            ("d", true, 0),
            ("e", false, 66),
        ] {
            if mode == "pg" {
                b.receipt(op, op, op).await?;
            }
            // Older d needs a compatible slot. It must not block e on 66.
            assert_eq!(b.step(&mode, op, op, restricted, op).await?.0, want);
        }
        if mode == "pg" {
            b.receipt("f", "f", "f").await?;
        }
        assert_eq!(b.step("release", "a", "a", false, "29").await?.0, -2);
        assert_eq!(b.step("return", "a", "a", false, "83").await?.0, -2);
        let n = b.project(false).await?;
        assert_eq!(n, if mode == "pg" { 4 } else { 9 });
        println!("COMMITTED_UNACKED {n}");
        return Ok(());
    }
    let schema = env::var("DISPATCH_SCHEMA")?;
    assert!(
        schema.starts_with("e2e_dispatchfault_")
            && schema
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    );
    let url = env::var("VM2API_TEST_PG_URL")?;
    let db = gateway_store::build_pg_pool(&format!("{url}?options=-csearch_path%3D{schema}"), 2)?;
    if phase == "redis_down" {
        assert!(Board::open(db.clone(), &schema, &mode).await.is_err());
        let n: i64 = db
            .get()
            .await?
            .query_one("SELECT count(*) FROM dispatch_events", &[])
            .await?
            .get(0);
        assert_eq!(n, if mode == "pg" { 10 } else { 9 });
        return Ok(());
    }
    let b = Board::open(db.clone(), &schema, &mode).await?;
    if phase == "pg_down" {
        assert!(!matches!(
            timeout(Duration::from_secs(1), b.project(true)).await,
            Ok(Ok(_))
        ));
        if mode == "pg" {
            assert!(!matches!(
                timeout(Duration::from_secs(1), b.receipt("f", "f", "f")).await,
                Ok(Ok(_))
            ));
        } else {
            assert_eq!(b.step("redis", "f", "f", true, "f").await?.0, 0);
        }
        let mut c = b.conn.clone();
        let pending: usize = redis::cmd("XLEN").arg(&b.log).query_async(&mut c).await?;
        assert_eq!(pending, if mode == "pg" { 4 } else { 10 });
        println!("PENDING {pending}");
        return Ok(());
    }
    assert_eq!(phase, "restore");
    let start = Instant::now();
    let n = b.project(true).await?;
    assert_eq!(n, if mode == "pg" { 4 } else { 10 });
    assert_eq!(b.project(true).await?, 0);
    let replay = us(Instant::now(), start);
    // An ambiguous side effect stays quarantined. A retry is not permission
    // to send it again; only the simulated owner's terminal evidence releases.
    assert_eq!(b.step(&mode, "a", "a", false, "a").await?.0, -1);
    if mode == "pg" {
        b.receipt("f", "f", "f").await?;
    }
    assert_eq!(b.step(&mode, "f", "f", true, "f").await?.0, 0);
    for (op, slot) in [
        ("b", "29"),
        ("c", "14"),
        ("d", "29"),
        ("e", "66"),
        ("a", "83"),
        ("f", "14"),
    ] {
        assert_eq!(b.step("release", op, op, false, slot).await?.0, 1);
        if op == "b" {
            assert_eq!(b.step(&mode, "f", "f", true, "f").await?.0, 0);
            assert_eq!(b.step(&mode, "d", "d", true, "d").await?.0, 29);
        }
        if op == "c" {
            assert_eq!(b.step(&mode, "f", "f", true, "f").await?.0, 14);
        }
        assert_eq!(b.step("release", op, op, false, slot).await?.0, -1);
        assert_eq!(b.step("return", op, op, false, slot).await?.0, 1);
        assert_eq!(b.step("return", op, op, false, slot).await?.0, -1);
    }
    let final_batch = b.project(true).await?;
    assert_eq!(final_batch, 14);
    b.verify(6, &mut []).await?;
    println!(
        "RECOVERY {mode} replay_us={replay} complete_us={} rows=24 owners=0 pending=0",
        us(Instant::now(), start)
    );
    let rejected = b.admit("g".into(), "g", false, "g").await?;
    b.release(&rejected, "g").await?;
    b.terminal(&rejected, "g", true).await?;
    b.project(true).await?;
    b.await_rejection(&rejected).await?;
    assert_eq!(b.step("reject", "g", "g", false, "83").await?.0, -1);
    b.cleanup().await?;
    Ok(())
}
