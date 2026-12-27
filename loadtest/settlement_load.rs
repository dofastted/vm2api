//! 结算压测程序。工作流把本文件原样复制成改前、改后两份源码里的
//! `crates/gateway/gateway-store/examples/settlement_load.rs`，只用两边都有的公开接口。
//!
//! 跑一次 = 一个全新的数据库 + 一个场景 + 一个到达速率。结果写成 `$LT_OUT.json`，
//! 逐笔时间写成 `$LT_OUT.ops.csv.gz`，逐批耗时写成 `$LT_OUT.batches.csv.gz`。
#![recursion_limit = "512"]

use flate2::{Compression, write::GzEncoder};
use gateway_store::{
    AuthStore, AuthStoreConfig, BillingDelta, GatewayAuthStore, GatewayCache, GatewayCacheConfig,
    RemoteInvalidationPayload, StoreConfig, StoreDatabase, spawn_redis_invalidation_subscriber,
    spawn_redis_reconnect_supervisor,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Handle = Arc<dyn AuthStore>;

/// 场景 C 里一直被数据库拒绝的密钥，场景 B 里的热点密钥，都是 0 号。
const SPECIAL: u16 = 0;
/// PG 后端空闲时最多攒 10 秒才上报统计，读数前要等过这段时间。
const STATS_LAG: Duration = Duration::from_secs(11);

const OK: u8 = 1;
const FAILED: u8 = 2;
/// 积压已满，没有放行。
const REFUSED: u8 = 3;
/// 预占因为别的原因失败，例如等不到连接。
const UNHELD: u8 = 4;

// ---------------------------------------------------------------- 配置

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Uniform,
    Hot,
    Bad,
    Flow,
}

struct Config {
    scenario: Scenario,
    name: String,
    rate: f64,
    secs: u64,
    seed: u64,
    /// 活跃密钥数，最多 10,000。
    keys: usize,
    drain: Duration,
    /// 每隔多少笔抽一笔，在返回成功后立刻查账本。0 表示不抽。
    verify: usize,
    pg: String,
    redis: String,
    state: String,
    out: String,
}

fn env(name: &str) -> Res<String> {
    std::env::var(name).map_err(|_| format!("缺少环境变量 {name}").into())
}

impl Config {
    fn load() -> Res<Self> {
        let name = env("LT_SCENARIO")?;
        Ok(Self {
            scenario: match name.as_str() {
                "uniform" => Scenario::Uniform,
                "hot" => Scenario::Hot,
                "bad" => Scenario::Bad,
                "flow" => Scenario::Flow,
                other => return Err(format!("未知场景 {other}").into()),
            },
            name,
            rate: env("LT_RATE")?.parse()?,
            secs: env("LT_SECS")?.parse()?,
            seed: env("LT_SEED")?.parse()?,
            keys: env("LT_KEYS")?.parse()?,
            drain: Duration::from_secs(env("LT_DRAIN_SECS")?.parse()?),
            verify: env("LT_VERIFY")?.parse()?,
            pg: env("LT_PG_URL")?,
            redis: env("LT_REDIS_URL")?,
            state: env("LT_STATE_URL")?,
            out: env("LT_OUT")?,
        })
    }
}

// ---------------------------------------------------------------- 时间表

struct Op {
    at_us: u64,
    key: u16,
    /// 金额 = units / 1024，双精度下可以精确相加。
    units: u32,
    tokens_in: u32,
    tokens_out: u32,
    /// 场景 D 里预占之后、结算之前模拟的上游耗时。
    think_us: u64,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// 泊松到达。同一个种子给两个版本完全相同的时间表、密钥和金额。
fn schedule(cfg: &Config) -> Vec<Op> {
    let mut rng = Rng(cfg.seed);
    let end = cfg.secs as f64 * 1e6;
    let mut at = 0.0;
    let mut ops = Vec::new();
    loop {
        at += -(1.0 - rng.unit()).ln() * 1e6 / cfg.rate;
        if at >= end {
            return ops;
        }
        let key = match cfg.scenario {
            Scenario::Hot if rng.unit() < 0.5 => SPECIAL,
            Scenario::Hot => 1 + rng.below(cfg.keys as u64 - 1) as u16,
            _ => rng.below(cfg.keys as u64) as u16,
        };
        ops.push(Op {
            at_us: at as u64,
            key,
            units: 1 + rng.below(4096) as u32,
            tokens_in: rng.below(20_000) as u32,
            tokens_out: 1 + rng.below(4_000) as u32,
            think_us: 500_000 + rng.below(1_000_000),
        });
    }
}

// ---------------------------------------------------------------- 逐批耗时

struct Open {
    start: Instant,
    wait_us: Option<u64>,
    size: u64,
}

struct Batch {
    end: Instant,
    /// 证据和实扣两个事务合计。
    write_us: u64,
    /// 等连接。
    wait_us: u64,
    commit_us: u64,
    size: u64,
}

/// 只收三个结算事件和告警。放开全部 debug 会改变产品代码走的分支。
#[derive(Default)]
struct Probe {
    open: Mutex<HashMap<tokio::task::Id, Open>>,
    batches: Mutex<Vec<Batch>>,
    notes: Mutex<BTreeMap<String, (u64, String)>>,
}

struct Tap(Arc<Probe>);

#[derive(Default)]
struct Fields {
    wait_us: u64,
    size: u64,
    commit_us: u64,
    message: String,
    detail: String,
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "wait_us" => self.wait_us = value,
            "size" => self.size = value,
            "commit_us" => self.commit_us = value,
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = clip(&format!("{value:?}")),
            "error" | "err" => self.detail = clip(&format!("{value:?}")),
            _ => {}
        }
    }
}

fn clip(text: &str) -> String {
    text.chars().take(200).collect()
}

fn wanted(meta: &Metadata<'_>) -> bool {
    meta.is_event()
        && (*meta.level() <= Level::WARN
            || matches!(
                meta.target(),
                "gateway_dispatch::settlement_batch"
                    | "gateway_dispatch::settlement_pool"
                    | "gateway_dispatch::settlement_pg"
            ))
}

impl Subscriber for Tap {
    fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
        if wanted(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        wanted(meta)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let now = Instant::now();
        let mut fields = Fields::default();
        event.record(&mut fields);
        let task = tokio::task::try_id();
        match (event.metadata().target(), task) {
            // 改后：发出时已轮到本批、还没写证据。改前：发出时已拿到连接。
            ("gateway_dispatch::settlement_batch", Some(task)) => {
                let open = Open {
                    start: now,
                    wait_us: None,
                    size: 0,
                };
                self.0.open.lock().insert(task, open);
            }
            // 改前在写证据之前发出，改后在写证据之后发出。只在没有上一个事件时当起点。
            ("gateway_dispatch::settlement_pool", Some(task)) => {
                let mut all = self.0.open.lock();
                let open = all.entry(task).or_insert(Open {
                    start: now,
                    wait_us: None,
                    size: 0,
                });
                if open.wait_us.is_some() {
                    open.start = now; // 上一批失败，没有等到完成事件
                }
                open.wait_us = Some(fields.wait_us);
                open.size = fields.size;
            }
            ("gateway_dispatch::settlement_pg", Some(task)) => {
                if let Some(open) = self.0.open.lock().remove(&task) {
                    self.0.batches.lock().push(Batch {
                        end: now,
                        write_us: (now - open.start).as_micros() as u64,
                        wait_us: open.wait_us.unwrap_or_default(),
                        commit_us: fields.commit_us,
                        size: open.size,
                    });
                }
            }
            (target, _) => {
                let mut notes = self.0.notes.lock();
                let name = format!("{} {target}: {}", event.metadata().level(), fields.message);
                if notes.len() < 60 || notes.contains_key(&name) {
                    notes.entry(name).or_insert((0, fields.detail)).0 += 1;
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 系统计数

/// 单调递增的计数，两次相减就是区间用量。
fn rss_mb() -> f64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = text.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    let kb = line.and_then(|l| l.split_whitespace().next()?.parse::<f64>().ok());
    kb.unwrap_or(0.0) / 1024.0
}

fn counters() -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let stat = read("/proc/stat");
    let names = [
        "user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal",
    ];
    if let Some(line) = stat.lines().next() {
        for (name, value) in names.iter().zip(line.split_whitespace().skip(1)) {
            out.insert(format!("cpu_{name}_ticks"), value.parse().unwrap_or(0));
        }
    }
    // comm 里可能有空格，从右括号之后数。
    let me = read("/proc/self/stat");
    if let Some((_, rest)) = me.rsplit_once(')') {
        let cols: Vec<&str> = rest.split_whitespace().collect();
        let tick = |i: usize| cols.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        out.insert("loader_ticks".into(), tick(11) + tick(12));
    }
    for (name, var) in [
        ("pg", "LT_PG_CGROUP"),
        ("redis", "LT_REDIS_CGROUP"),
        ("state", "LT_STATE_CGROUP"),
    ] {
        let Ok(dir) = std::env::var(var) else {
            continue;
        };
        for line in read(&format!("{dir}/cpu.stat")).lines() {
            if let Some(value) = line.strip_prefix("usage_usec ") {
                out.insert(format!("{name}_cpu_us"), value.trim().parse().unwrap_or(0));
            }
        }
    }
    for line in read("/proc/diskstats").lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(dev) = cols.get(2) else { continue };
        let whole = (dev.starts_with("sd") && !dev.ends_with(|c: char| c.is_ascii_digit()))
            || (dev.starts_with("nvme") && !dev.contains('p'));
        if !whole {
            continue;
        }
        // 第 8、10、13、19 列：完成的写、写入扇区、忙碌毫秒、完成的刷盘请求。
        for (name, col) in [
            ("writes", 7),
            ("sectors", 9),
            ("busy_ms", 12),
            ("flushes", 18),
        ] {
            let value = cols.get(col).and_then(|v| v.parse().ok()).unwrap_or(0);
            out.insert(format!("disk_{dev}_{name}"), value);
        }
    }
    out
}

fn minus(b: &BTreeMap<String, u64>, a: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    b.iter()
        .map(|(k, v)| (k.clone(), v.saturating_sub(a.get(k).copied().unwrap_or(0))))
        .collect()
}

// ---------------------------------------------------------------- 数据库

async fn connect(url: &str) -> Res<tokio_postgres::Client> {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await?;
    tokio::spawn(conn);
    client
        .batch_execute("SET application_name='loadtest'")
        .await?;
    Ok(client)
}

async fn rows(db: &tokio_postgres::Client, sql: &str) -> Res<Value> {
    let sql = format!("SELECT COALESCE(json_agg(t),'[]')::text FROM ({sql}) t");
    let row = db.query_one(&sql, &[]).await?;
    Ok(serde_json::from_str(row.get(0))?)
}

async fn count(db: &tokio_postgres::Client, sql: &str) -> Res<i64> {
    Ok(db.query_one(sql, &[]).await?.get(0))
}

/// 两个版本的语句文本不同，用两边都有的片段归类。整张表也写进结果，便于复核。
const STATEMENTS: &str = "SELECT CASE
    WHEN query LIKE '%SET terminal_delta=%' THEN 'evidence'
    WHEN query LIKE '%INSERT INTO billing_applied_ops%' THEN 'charge'
    WHEN query LIKE '%INSERT INTO request_quota_holds%' THEN 'hold'
    WHEN query LIKE '%dispatch_intent_at=clock_timestamp()%' THEN 'intent'
    WHEN query LIKE '%pg_notify%' THEN 'notify'
    WHEN query = 'COMMIT' THEN 'commit'
    WHEN query = 'ROLLBACK' THEN 'rollback'
    ELSE 'other' END AS kind,
    left(regexp_replace(query,'\\s+',' ','g'),240) AS query,
    calls, rows, round(total_exec_time::numeric,1)::float8 AS exec_ms,
    wal_records, wal_fpi, wal_bytes::float8 AS wal_bytes
    FROM pg_stat_statements ORDER BY calls DESC LIMIT 80";

const IO: &str = "SELECT backend_type, object, context, writes, write_bytes::float8 AS write_bytes,
    fsyncs FROM pg_stat_io WHERE COALESCE(writes,0)+COALESCE(fsyncs,0) > 0";

const SETTINGS: &str = "SELECT name, setting, unit FROM pg_settings WHERE name IN
    ('server_version','fsync','synchronous_commit','full_page_writes','wal_sync_method',
     'shared_buffers','wal_buffers','wal_compression','max_wal_size','commit_delay','io_method',
     'io_workers','max_connections','checkpoint_completion_target','shared_preload_libraries')";

async fn set_fsync(db: &tokio_postgres::Client, on: bool) -> Res<()> {
    db.batch_execute(if on {
        "ALTER SYSTEM RESET fsync"
    } else {
        "ALTER SYSTEM SET fsync=off"
    })
    .await?;
    db.execute("SELECT pg_reload_conf()", &[]).await?;
    let want = if on { "on" } else { "off" };
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if db.query_one("SHOW fsync", &[]).await?.get::<_, &str>(0) == want {
            return Ok(());
        }
    }
    Err(format!("fsync 没有变成 {want}").into())
}

// ---------------------------------------------------------------- 一次压测

/// 时间都是距开始的微秒数，0 表示没发生。
#[derive(Default)]
struct Cell {
    /// 本该开始结算的时刻。延迟从这里算起，不从实际开始算。
    due: AtomicU64,
    staged: AtomicU64,
    done: AtomicU64,
    reserved: AtomicU64,
    state: AtomicU8,
}

struct Ctx {
    base: Instant,
    keys: Vec<String>,
    ops: Vec<Op>,
    cells: Vec<Cell>,
    finished: AtomicUsize,
    errors: Mutex<BTreeMap<String, u64>>,
    /// 返回失败、要另外查账本才知道何时扣费的笔。
    failed: Mutex<Vec<usize>>,
    verify: usize,
    verify_tx: tokio::sync::mpsc::UnboundedSender<usize>,
}

impl Ctx {
    fn now(&self) -> u64 {
        let us = Instant::now().saturating_duration_since(self.base);
        (us.as_micros() as u64).max(1)
    }

    fn at(&self, us: u64) -> Instant {
        self.base + Duration::from_micros(us)
    }

    fn end(&self, i: usize, state: u8, error: Option<String>) {
        if let Some(error) = error {
            *self.errors.lock().entry(clip(&error)).or_default() += 1;
        }
        self.cells[i].state.store(state, Ordering::Release);
        self.finished.fetch_add(1, Ordering::AcqRel);
    }
}

fn delta(key: &str, op: &Op) -> BillingDelta {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    BillingDelta {
        api_key_id: key.into(),
        requests: 1,
        tokens_in: u64::from(op.tokens_in),
        tokens_out: u64::from(op.tokens_out),
        cache_read: 0,
        cache_write: 0,
        cost_usd: f64::from(op.units) / 1024.0,
        now_ms: now.map(|d| d.as_millis() as u64).unwrap_or(0),
        force_sync_flush: false,
    }
}

/// 和生产一样：先同步登记到内存，再等落库。
async fn settle(ctx: &Ctx, i: usize, store: Handle) {
    let (op, cell) = (&ctx.ops[i], &ctx.cells[i]);
    let delta = delta(&ctx.keys[op.key as usize], op);
    cell.staged.store(ctx.now(), Ordering::Release);
    let staged = store.stage_billing_overlay(&delta);
    let result = store.record_billing_delta_with_stage(delta, staged).await;
    let now = ctx.now();
    match result {
        Ok(()) if staged => {
            cell.done.store(now, Ordering::Release);
            ctx.end(i, OK, None);
            if ctx.verify > 0 && i % ctx.verify == 0 {
                let _ = ctx.verify_tx.send(i);
            }
        }
        Ok(()) => ctx.end(i, FAILED, Some("没有登记成功".into())),
        Err(err) => {
            ctx.failed.lock().push(i);
            ctx.end(i, FAILED, Some(err.to_string()));
        }
    }
}

async fn full_flow(ctx: &Ctx, i: usize, auth: &GatewayAuthStore) {
    let (op, cell) = (&ctx.ops[i], &ctx.cells[i]);
    let key = &ctx.keys[op.key as usize];
    let held = auth
        .reserve_for_dispatch(key, &format!("r{i}"), &format!("s{i}"), true)
        .await;
    let now = ctx.now();
    cell.reserved.store(now, Ordering::Release);
    match held {
        Ok(Some(store)) => {
            let due = now + op.think_us;
            cell.due.store(due, Ordering::Release);
            tokio::time::sleep_until(ctx.at(due).into()).await;
            settle(ctx, i, store).await;
        }
        Ok(None) => ctx.end(i, UNHELD, Some("预占：没有额度".into())),
        Err(err) => {
            let text = format!("预占：{err}");
            let full = text.contains("settlement backlog full");
            ctx.end(i, if full { REFUSED } else { UNHELD }, Some(text));
        }
    }
}

/// 独立线程按时间表发出，不等前面的笔完成。
fn dispatch(
    ctx: &Arc<Ctx>,
    rt: &tokio::runtime::Handle,
    auth: &Arc<GatewayAuthStore>,
    mut stores: Vec<Option<Handle>>,
) {
    for (i, op) in ctx.ops.iter().enumerate() {
        let at = ctx.at(op.at_us);
        loop {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.max(Duration::from_micros(500)));
        }
        let ctx = ctx.clone();
        match stores.get_mut(i).and_then(Option::take) {
            Some(store) => {
                ctx.cells[i].due.store(op.at_us.max(1), Ordering::Release);
                rt.spawn(async move { settle(&ctx, i, store).await });
            }
            None => {
                let auth = auth.clone();
                rt.spawn(async move { full_flow(&ctx, i, &auth).await });
            }
        }
    }
}

/// 建好全部预占，不计时。
async fn prepare(
    auth: &Arc<GatewayAuthStore>,
    keys: &[String],
    ops: &[Op],
) -> Res<Vec<Option<Handle>>> {
    let plan: Arc<Vec<String>> =
        Arc::new(ops.iter().map(|op| keys[op.key as usize].clone()).collect());
    let next = Arc::new(AtomicUsize::new(0));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..1024 {
        let (auth, plan, next) = (auth.clone(), plan.clone(), next.clone());
        workers.spawn(async move {
            let mut held: Vec<(usize, Handle)> = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(key) = plan.get(i) else {
                    return Ok(held);
                };
                let mut tries = 0;
                loop {
                    tries += 1;
                    match auth
                        .reserve_for_dispatch(key, &format!("r{i}"), &format!("s{i}"), true)
                        .await
                    {
                        Ok(Some(store)) => break held.push((i, store)),
                        Err(_) if tries < 10 => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        Ok(None) => return Err("建预占：没有额度".to_string()),
                        Err(err) => return Err(format!("建预占：{err}")),
                    }
                }
            }
        });
    }
    let mut out: Vec<Option<Handle>> = ops.iter().map(|_| None).collect();
    while let Some(done) = workers.join_next().await {
        for (i, store) in done?? {
            out[i] = Some(store);
        }
    }
    Ok(out)
}

/// 让 24 个连接都连上，并且缓存好语句。
async fn warm_up(auth: &Arc<GatewayAuthStore>) -> Res<()> {
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..480usize {
        let auth = auth.clone();
        tasks.spawn(async move {
            let key = format!("w{:03}", i % 48);
            let store = auth
                .reserve_for_dispatch(&key, &format!("warm{i}"), &format!("warm{i}"), true)
                .await?
                .ok_or("预热：没有额度")?;
            let op = Op {
                at_us: 0,
                key: 0,
                units: 1,
                tokens_in: 1,
                tokens_out: 1,
                think_us: 0,
            };
            let delta = delta(&key, &op);
            let staged = store.stage_billing_overlay(&delta);
            store.record_billing_delta_with_stage(delta, staged).await?;
            Res::Ok(())
        });
    }
    while let Some(done) = tasks.join_next().await {
        done??;
    }
    Ok(())
}

// ---------------------------------------------------------------- 统计

fn quantiles(mut values: Vec<u64>) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_unstable();
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
    let mean = values.iter().sum::<u64>() as f64 / values.len() as f64 / 1000.0;
    json!({"n": values.len(), "mean_ms": mean, "p50_ms": at(0.5), "p90_ms": at(0.9),
           "p99_ms": at(0.99), "p999_ms": at(0.999), "max_ms": at(1.0)})
}

/// 同时未完成的最大笔数：合计，以及单个密钥。
fn peaks(mut events: Vec<(u64, i8, u16)>, keys: usize) -> Value {
    // 同一时刻先加后减，宁可多算。
    events.sort_unstable_by_key(|(t, sign, _)| (*t, -*sign));
    let (mut total, mut total_max) = (0i64, 0i64);
    let mut by_key = vec![(0i64, 0i64); keys];
    for (_, sign, key) in events {
        total += i64::from(sign);
        total_max = total_max.max(total);
        let slot = &mut by_key[key as usize];
        slot.0 += i64::from(sign);
        slot.1 = slot.1.max(slot.0);
    }
    let max = |skip: Option<usize>| {
        by_key
            .iter()
            .enumerate()
            .filter(|(k, _)| Some(*k) != skip)
            .map(|(_, v)| v.1)
            .max()
            .unwrap_or(0)
    };
    json!({"total": total_max, "key": max(None), "special_key": by_key[SPECIAL as usize].1,
           "other_key": max(Some(SPECIAL as usize)), "left_over": total,
           "by_key": by_key.iter().map(|v| v.1).collect::<Vec<_>>()})
}

fn slope(points: &[(f64, f64)]) -> f64 {
    let n = points.len() as f64;
    let (mx, my) = (
        points.iter().map(|p| p.0).sum::<f64>() / n,
        points.iter().map(|p| p.1).sum::<f64>() / n,
    );
    let cov: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let var: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if var > 0.0 { cov / var } else { 0.0 }
}

// ---------------------------------------------------------------- 主流程

#[derive(Default)]
struct Samples {
    n: u64,
    pool_waiting: Vec<u64>,
    pool_busy: Vec<u64>,
    waits: BTreeMap<String, u64>,
    /// 压测进程的常驻内存，含发压程序自己的记录。
    rss_mb: Vec<f64>,
}

async fn run(cfg: Config, probe: Arc<Probe>) -> Res<bool> {
    let ops = schedule(&cfg);
    let total = ops.len();
    let keys: Vec<String> = (0..cfg.keys).map(|k| format!("k{k:04}")).collect();
    let db = connect(&cfg.pg).await?;
    if !(2..=10_000).contains(&cfg.keys) {
        return Err("密钥数要在 2 到 10,000 之间".into());
    }
    let last_key = cfg.keys - 1;
    db.batch_execute(&format!(
        "CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
         INSERT INTO api_keys(id,name,key,key_hash,status,quota_requests,created_at)
         SELECT id,id,'lt-'||id,md5(id)||md5('x'||id),'active',0,now()::text FROM (
             SELECT 'k'||lpad(i::text,4,'0') FROM generate_series(0,{last_key}) i
             UNION ALL SELECT 'w'||lpad(i::text,3,'0') FROM generate_series(0,47) i) AS s(id)",
    ))
    .await?;

    // 与 GatewayStore::open 相同的接法和默认值。
    let store_cfg = StoreConfig {
        database_url: Some(cfg.pg.clone()),
        redis_url: Some(cfg.redis.clone()),
        redis_state_url: Some(cfg.state.clone()),
        ..StoreConfig::default()
    };
    let database = StoreDatabase::open(&store_cfg)?;
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: store_cfg.redis_key_prefix.clone(),
            redis_url: store_cfg.redis_url.clone(),
            redis_state_url: store_cfg.redis_state_url.clone(),
            command_timeout: Duration::from_millis(store_cfg.redis_command_timeout_ms),
            connect_timeout: Duration::from_millis(store_cfg.redis_connect_timeout_ms),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    if !(cache.has_redis() && cache.has_state_redis() && cache.has_separate_state_redis()) {
        return Err("两个 Redis 没有都连上".into());
    }
    let auth = GatewayAuthStore::new(database.clone(), cache.clone(), AuthStoreConfig::default());
    let (stop, _) = tokio::sync::watch::channel(false);
    let flusher =
        auth.spawn_billing_flusher_with_shutdown(Duration::from_millis(250), 256, stop.subscribe());
    let listener =
        spawn_redis_invalidation_subscriber(cfg.redis.clone(), cache.clone(), stop.subscribe());
    let supervisor = spawn_redis_reconnect_supervisor(cache.clone(), stop.subscribe());

    // 建预占。
    let began = Instant::now();
    let mut stores = Vec::new();
    let mut op_ids: Vec<String> = Vec::new();
    if cfg.scenario != Scenario::Flow {
        set_fsync(&db, false).await?;
        stores = prepare(&auth, &keys, &ops).await?;
        set_fsync(&db, true).await?;
        let found = db
            .query(
                "SELECT request_id, op_id FROM request_quota_holds
                 WHERE dispatch_intent_at IS NOT NULL AND terminal_delta IS NULL",
                &[],
            )
            .await?;
        op_ids = vec![String::new(); total];
        for row in &found {
            let i: usize = row.get::<_, &str>(0).trim_start_matches('r').parse()?;
            op_ids[i] = row.get(1);
        }
        let all = count(&db, "SELECT count(*) FROM request_quota_holds").await?;
        if found.len() != total || all != total as i64 || op_ids.iter().any(String::is_empty) {
            return Err(format!("预占 {all} 条，应为 {total} 条").into());
        }
        db.batch_execute(
            "CREATE TABLE lt_ops AS SELECT op_id, api_key_id FROM request_quota_holds",
        )
        .await?;
    }
    let prepare_secs = began.elapsed().as_secs_f64();

    warm_up(&auth).await?;
    let warmed = Instant::now();
    if cfg.scenario == Scenario::Bad {
        // 证据照常写入，实扣时违反约束（23514）。
        db.batch_execute(
            "ALTER TABLE api_keys ADD CONSTRAINT lt_bad CHECK (id<>'k0000' OR requests=0) NOT VALID",
        )
        .await?;
    }
    for sql in [
        "VACUUM ANALYZE request_quota_holds",
        "VACUUM ANALYZE api_keys",
        "CHECKPOINT",
    ] {
        db.batch_execute(sql).await?;
    }
    std::process::Command::new("sync").status()?;
    tokio::time::sleep((STATS_LAG + Duration::from_secs(1)).saturating_sub(warmed.elapsed())).await;

    // 连接池里的连接也必须已经读到新设置。
    let mut pooled_fsync = Vec::new();
    {
        let mut held = Vec::new();
        for _ in 0..database.pool().status().max_size {
            held.push(database.pool().get().await?);
        }
        for client in &held {
            let row = client.query_one("SHOW fsync", &[]).await?;
            pooled_fsync.push(row.get::<_, String>(0));
        }
    }
    let settings = rows(&db, SETTINGS).await?;
    let shown: String = db.query_one("SHOW fsync", &[]).await?.get(0);
    if shown != "on" || pooled_fsync.iter().any(|v| v != "on") {
        return Err("计时前 fsync 没有打开".into());
    }

    // 旁路订阅失效消息：账单从内存里清掉之前会带着操作号发一条。
    // 2,048 的上限数的就是还没清掉的账单。
    let retired: Arc<Mutex<Vec<(Instant, String)>>> = Arc::default();
    {
        let client = redis::Client::open(cfg.redis.as_str())?;
        let (channel, sink) = (cache.invalidation_channel(), retired.clone());
        let ready = Arc::new(AtomicBool::new(false));
        let signal = ready.clone();
        std::thread::spawn(move || -> redis::RedisResult<()> {
            let mut conn = client.get_connection()?;
            let mut sub = conn.as_pubsub();
            sub.subscribe(channel)?;
            signal.store(true, Ordering::Release);
            let mut seen = HashSet::new();
            loop {
                let text: String = sub.get_message()?.get_payload()?;
                let now = Instant::now();
                let Ok(payload) = serde_json::from_str::<RemoteInvalidationPayload>(&text) else {
                    continue;
                };
                let mut sink = sink.lock();
                for (key, op) in payload.committed_billing_ops {
                    if seen.insert(op) {
                        sink.push((now, key));
                    }
                }
            }
        });
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if ready.load(Ordering::Acquire) {
                break;
            }
        }
        if !ready.load(Ordering::Acquire) {
            return Err("旁路订阅没有连上".into());
        }
    }

    let sampler_db = connect(&cfg.pg).await?;
    let checker_db = connect(&cfg.pg).await?;
    let verify_db = connect(&cfg.pg).await?;
    db.batch_execute(
        "SELECT pg_stat_reset(); SELECT pg_stat_reset_shared('io'); SELECT pg_stat_reset_shared('wal');
         SELECT pg_stat_reset_shared('checkpointer'); SELECT pg_stat_statements_reset()",
    )
    .await?;

    let (verify_tx, mut verify_rx) = tokio::sync::mpsc::unbounded_channel();
    probe.batches.lock().clear();
    probe.notes.lock().clear();
    let ctx = Arc::new(Ctx {
        base: Instant::now() + Duration::from_millis(300),
        cells: ops.iter().map(|_| Cell::default()).collect(),
        keys,
        ops,
        finished: AtomicUsize::new(0),
        errors: Mutex::default(),
        failed: Mutex::default(),
        verify: if op_ids.is_empty() { 0 } else { cfg.verify },
        verify_tx,
    });
    let op_ids = Arc::new(op_ids);
    let window_us = cfg.secs * 1_000_000;

    // 每 100 毫秒看一次连接池，以及数据库里的连接在等什么。
    let samples: Arc<Mutex<Samples>> = Arc::default();
    let sampler = tokio::spawn({
        let (samples, pool, base) = (samples.clone(), database.pool().clone(), ctx.base);
        async move {
            let mut tick = tokio::time::interval_at(base.into(), Duration::from_millis(100));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let status = pool.status();
                let found = sampler_db
                    .query(
                        "SELECT CASE WHEN state='idle' THEN 'idle'
                                ELSE COALESCE(wait_event_type||':'||wait_event,'on_cpu') END, count(*)
                         FROM pg_stat_activity WHERE application_name='vm2api-gateway' GROUP BY 1",
                        &[],
                    )
                    .await
                    .unwrap_or_default();
                let mut all = samples.lock();
                all.n += 1;
                all.pool_waiting.push(status.waiting as u64);
                all.rss_mb.push(rss_mb());
                all.pool_busy
                    .push(status.size.saturating_sub(status.available) as u64);
                for row in found {
                    *all.waits.entry(row.get(0)).or_default() += row.get::<_, i64>(1) as u64;
                }
            }
        }
    });
    // 返回失败的笔由后台任务补扣，定期查账本记下扣费时刻。
    let checker = tokio::spawn({
        let (ctx, op_ids) = (ctx.clone(), op_ids.clone());
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let open: Vec<usize> = ctx.failed.lock().iter().copied().take(5_000).collect();
                if open.is_empty() || op_ids.is_empty() {
                    continue;
                }
                let ids: Vec<&str> = open.iter().map(|i| op_ids[*i].as_str()).collect();
                let Ok(found) = checker_db
                    .query(
                        "SELECT op_id FROM billing_applied_ops WHERE op_id=ANY($1::text[])",
                        &[&ids],
                    )
                    .await
                else {
                    continue;
                };
                let now = ctx.now();
                let charged: HashSet<&str> = found.iter().map(|row| row.get(0)).collect();
                for i in open
                    .iter()
                    .filter(|i| charged.contains(op_ids[**i].as_str()))
                {
                    ctx.cells[*i].done.store(now, Ordering::Release);
                }
                ctx.failed
                    .lock()
                    .retain(|i| ctx.cells[*i].done.load(Ordering::Acquire) == 0);
            }
        }
    });
    // 返回成功时，账本里必须已经有这一笔。
    let verified = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    tokio::spawn({
        let (op_ids, verified) = (op_ids.clone(), verified.clone());
        async move {
            while let Some(i) = verify_rx.recv().await {
                let sql = "SELECT EXISTS(SELECT 1 FROM billing_applied_ops WHERE op_id=$1)";
                if let Ok(row) = verify_db.query_one(sql, &[&op_ids[i]]).await {
                    verified.0.fetch_add(1, Ordering::Relaxed);
                    if !row.get::<_, bool>(0) {
                        verified.1.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    });

    // 计时开始。
    tokio::time::sleep_until(ctx.base.into()).await;
    let before = counters();
    let sender = std::thread::spawn({
        let (ctx, auth, rt) = (ctx.clone(), auth.clone(), tokio::runtime::Handle::current());
        move || dispatch(&ctx, &rt, &auth, stores)
    });
    tokio::time::sleep_until(ctx.at(window_us).into()).await;
    let in_window = minus(&counters(), &before);
    let window_statements = rows(&db, STATEMENTS).await?;
    let limit = ctx.at(window_us) + cfg.drain;
    while ctx.finished.load(Ordering::Acquire) < total && Instant::now() < limit {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let returned_us = ctx.now();
    let until_returned = minus(&counters(), &before);
    let unreturned = total - ctx.finished.load(Ordering::Acquire);
    sampler.abort();
    let _ = sender.join();

    tokio::time::sleep(STATS_LAG).await;
    let statements = rows(&db, STATEMENTS).await?;
    let io = rows(&db, IO).await?;
    let wal = rows(&db, "SELECT wal_records, wal_fpi, wal_bytes::float8 AS wal_bytes, wal_buffers_full FROM pg_stat_wal").await?;
    let checkpoints = rows(
        &db,
        "SELECT num_timed, num_requested, num_done FROM pg_stat_checkpointer",
    )
    .await?;
    let xacts = rows(&db, "SELECT xact_commit, xact_rollback, deadlocks FROM pg_stat_database WHERE datname=current_database()").await?;
    let stats_us = ctx.now();
    let batches: Vec<Batch> = std::mem::take(&mut *probe.batches.lock());
    let notes = probe.notes.lock().clone();

    // 收尾：C 先去掉约束，看后台任务自己能不能结清。
    let pending_sql = "SELECT count(*) FROM request_quota_holds";
    let pending_before_heal = count(&db, pending_sql).await?;
    if cfg.scenario == Scenario::Bad {
        for attempt in 0.. {
            let sql = "SET lock_timeout='500ms'; ALTER TABLE api_keys DROP CONSTRAINT lt_bad";
            match db.batch_execute(sql).await {
                Ok(()) => break,
                Err(err) if attempt >= 40 => return Err(err.into()),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
    let heal = Instant::now();
    let mut pending = count(&db, pending_sql).await?;
    while pending > 0 && heal.elapsed() < Duration::from_secs(120) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        pending = count(&db, pending_sql).await?;
    }
    let heal_secs = heal.elapsed().as_secs_f64();
    let drained = auth
        .drain_billing_with_timeout(Duration::from_secs(120))
        .await
        .map_err(|e| e.to_string());
    tokio::time::sleep(Duration::from_millis(500)).await;
    checker.abort();
    let _ = stop.send(true);

    // 对账。金额是 1/1024 的倍数，必须完全相等。
    let mut expected = vec![(0i64, 0i64, 0i64, 0u64); cfg.keys];
    let mut expected_total = 0i64;
    for (op, cell) in ctx.ops.iter().zip(&ctx.cells) {
        if matches!(cell.state.load(Ordering::Acquire), REFUSED | UNHELD) {
            continue;
        }
        let slot = &mut expected[op.key as usize];
        slot.0 += 1;
        slot.1 += i64::from(op.tokens_in);
        slot.2 += i64::from(op.tokens_out);
        slot.3 += u64::from(op.units);
        expected_total += 1;
    }
    let mut wrong = Vec::new();
    let charged = db
        .query(
            "SELECT id, requests, quota_requests_used, tokens_in, tokens_out, quota_used, usage_5h,
                    usage_1d, usage_7d, status FROM api_keys WHERE id LIKE 'k%' ORDER BY id",
            &[],
        )
        .await?;
    for (row, (requests, tokens_in, tokens_out, units)) in charged.iter().zip(&expected) {
        let cost = *units as f64 / 1024.0;
        let ints = [1usize, 2, 3, 4].map(|c| row.get::<_, i64>(c));
        let money = [5usize, 6, 7, 8].map(|c| row.get::<_, f64>(c));
        let same = ints == [*requests, *requests, *tokens_in, *tokens_out]
            && money.iter().all(|m| *m == cost)
            && row.get::<_, &str>(9) == "active";
        if !same {
            wrong.push(json!({"key": row.get::<_, &str>(0), "got": ints, "money": money,
                              "want": [requests, requests, tokens_in, tokens_out], "want_money": cost}));
        }
    }
    let ledger = count(
        &db,
        "SELECT count(*) FROM billing_applied_ops WHERE api_key_id LIKE 'k%'",
    )
    .await?;
    let unmatched = if op_ids.is_empty() {
        0
    } else {
        count(
            &db,
            "SELECT count(*) FROM lt_ops o FULL JOIN
               (SELECT * FROM billing_applied_ops WHERE api_key_id LIKE 'k%') a
               ON a.op_id=o.op_id AND a.api_key_id=o.api_key_id
             WHERE a.op_id IS NULL OR o.op_id IS NULL",
        )
        .await?
    };
    // 同一个事务写入的账本行有相同的 xmin，独立验证实扣提交次数。
    let ledger_tx = rows(
        &db,
        "SELECT count(*) AS transactions, max(n) AS most_ops FROM
           (SELECT count(*) AS n FROM billing_applied_ops WHERE api_key_id LIKE 'k%'
            GROUP BY xmin::text) t",
    )
    .await?;
    let audit_ok = charged.len() == cfg.keys
        && wrong.is_empty()
        && ledger == expected_total
        && unmatched == 0
        && pending == 0
        && drained.is_ok();

    // 汇总。
    let load = |a: &AtomicU64| a.load(Ordering::Acquire);
    let is_bad = |key: u16| cfg.scenario == Scenario::Bad && key == SPECIAL;
    let mut latency = Vec::new();
    let mut lag = Vec::new();
    let mut reserve = Vec::new();
    let (mut unpaid, mut in_memory) = (Vec::new(), Vec::new());
    let (mut due, mut done) = (Vec::new(), Vec::new());
    let (mut ok, mut failed, mut failed_bad, mut refused, mut unheld) = (0, 0, 0, 0, 0);
    for (op, cell) in ctx.ops.iter().zip(&ctx.cells) {
        let (d, s, e) = (load(&cell.due), load(&cell.staged), load(&cell.done));
        match cell.state.load(Ordering::Acquire) {
            OK => ok += 1,
            FAILED if is_bad(op.key) => failed_bad += 1,
            FAILED => failed += 1,
            REFUSED => refused += 1,
            UNHELD => unheld += 1,
            _ => {}
        }
        if load(&cell.reserved) > 0 {
            reserve.push(load(&cell.reserved).saturating_sub(op.at_us));
        }
        if d > 0 && !is_bad(op.key) {
            due.push(d);
            if e > 0 {
                done.push(e);
                latency.push(e.saturating_sub(d));
            }
        }
        if s > 0 {
            lag.push(s.saturating_sub(d));
            unpaid.push((s, 1, op.key));
            in_memory.push((s, 1, op.key));
            if e > 0 {
                unpaid.push((e, -1, op.key));
            }
        }
    }
    let base = ctx.base;
    let mut cleared = Vec::new();
    for (at, key) in retired.lock().iter() {
        if let Some(key) = key.strip_prefix('k').and_then(|k| k.parse().ok()) {
            let us = at.saturating_duration_since(base).as_micros() as u64;
            in_memory.push((us, -1, key));
            cleared.push((us, key));
        }
    }
    // 内存积压每半秒一个点，用和未扣费积压相同的办法算增长。
    let mut staged: Vec<u64> = ctx
        .cells
        .iter()
        .map(|c| load(&c.staged))
        .filter(|t| *t > 0)
        .collect();
    staged.sort_unstable();
    let mut gone: Vec<u64> = cleared.iter().map(|c| c.0).collect();
    gone.sort_unstable();
    let memory: Vec<(f64, f64)> = (1..=cfg.secs * 2)
        .map(|h| {
            let us = h * 500_000;
            let held = staged.partition_point(|t| *t <= us) as f64
                - gone.partition_point(|t| *t <= us) as f64;
            (h as f64 / 2.0, held)
        })
        .collect();
    let first_refused = ctx
        .cells
        .iter()
        .filter(|c| c.state.load(Ordering::Acquire) == REFUSED)
        .map(|c| load(&c.reserved))
        .min();
    due.sort_unstable();
    done.sort_unstable();
    let backlog_at = |us: u64| {
        due.partition_point(|t| *t <= us) as f64 - done.partition_point(|t| *t <= us) as f64
    };
    let series: Vec<(f64, f64)> = (1..=cfg.secs * 2)
        .map(|h| (h as f64 / 2.0, backlog_at(h * 500_000)))
        .collect();
    let growth = slope(&series[series.len() / 3..]);
    let tail = &series[series.len() - series.len().min(10)..];
    let tail_mean = tail.iter().map(|p| p.1).sum::<f64>() / tail.len() as f64;
    // 事先定下的标准：积压不增长（每秒增幅不到到达速率的 1%）、
    // 末尾积压不到 1 秒的量、没有失败。C 里坏密钥自己的失败不算。
    let arrivals = due.len() as f64 / cfg.secs as f64;
    let sustained = growth <= 0.01 * arrivals
        && tail_mean <= arrivals
        && failed + refused + unheld == 0
        && unreturned == 0;
    let last_done_us = done.last().copied().unwrap_or(0);
    let done_in_window = done.partition_point(|t| *t <= window_us);

    let samples = std::mem::take(&mut *samples.lock());
    let mean = |v: &[u64]| v.iter().sum::<u64>() as f64 / v.len().max(1) as f64;
    let waits: BTreeMap<&String, f64> = samples
        .waits
        .iter()
        .map(|(k, v)| (k, *v as f64 / samples.n.max(1) as f64))
        .collect();
    let report = json!({
        "scenario": cfg.name, "rate": cfg.rate, "secs": cfg.secs, "seed": cfg.seed, "keys": cfg.keys,
        "total": total, "prepare_secs": prepare_secs,
        "settings": settings, "fsync": shown, "pool_size": pooled_fsync.len(),
        "worker_threads": tokio::runtime::Handle::current().metrics().num_workers(),
        "last_done_secs": last_done_us as f64 / 1e6,
        "returned_secs": returned_us as f64 / 1e6, "stats_secs": stats_us as f64 / 1e6,
        "ok": ok, "failed": failed, "failed_bad_key": failed_bad, "refused": refused, "unheld": unheld,
        "first_refused_secs": first_refused.map(|us| us as f64 / 1e6),
        "memory_growth_per_sec": slope(&memory[memory.len() / 3..]),
        "memory_series": memory.iter().map(|p| p.1).collect::<Vec<_>>(),
        "unreturned": unreturned, "errors": *ctx.errors.lock(),
        "done_in_window": done_in_window,
        "sustained": sustained, "backlog_growth_per_sec": growth, "backlog_tail_mean": tail_mean,
        "backlog_series": series.iter().map(|p| p.1).collect::<Vec<_>>(),
        "latency": quantiles(latency), "start_lag": quantiles(lag), "reserve": quantiles(reserve),
        "peak_unpaid": peaks(unpaid, cfg.keys), "peak_in_memory": peaks(in_memory, cfg.keys),
        "batches": {
            "n": batches.len(),
            "ops": batches.iter().map(|b| b.size).sum::<u64>(),
            "largest": batches.iter().map(|b| b.size).max(),
            "write": quantiles(batches.iter().map(|b| b.write_us).collect()),
            "wait": quantiles(batches.iter().map(|b| b.wait_us).collect()),
            "both": quantiles(batches.iter().map(|b| b.write_us + b.wait_us).collect()),
        },
        "statements": statements, "window_statements": window_statements,
        "io": io, "wal": wal, "checkpoints": checkpoints, "xacts": xacts,
        "window_counters": in_window, "counters": until_returned,
        "samples": {"n": samples.n, "pool_waiting_mean": mean(&samples.pool_waiting),
                    "pool_waiting_max": samples.pool_waiting.iter().max(),
                    "pool_busy_mean": mean(&samples.pool_busy), "pg_waits_mean": waits,
                    "rss_mb": samples.rss_mb},
        "redis_errors": [cache.l2_error_count(), cache.state_l2_error_count()],
        "notes": notes,
        "verified": {"checked": load(&verified.0), "missing": load(&verified.1)},
        "heal": {"pending_before": pending_before_heal, "secs": heal_secs},
        "audit": {"ok": audit_ok, "expected": expected_total, "ledger": ledger,
                  "unmatched": unmatched, "holds_left": pending, "wrong_keys": wrong,
                  "ledger_transactions": ledger_tx, "drain": drained.err()},
    });
    std::fs::write(
        format!("{}.json", cfg.out),
        serde_json::to_vec_pretty(&report)?,
    )?;
    let gz = |name: &str| -> Res<_> {
        let file = std::fs::File::create(format!("{}.{name}.csv.gz", cfg.out))?;
        Ok(std::io::BufWriter::new(GzEncoder::new(
            file,
            Compression::fast(),
        )))
    };
    let mut out = gz("ops")?;
    writeln!(
        out,
        "op,key,due_us,staged_us,done_us,state,at_us,reserved_us"
    )?;
    for (i, (op, cell)) in ctx.ops.iter().zip(&ctx.cells).enumerate() {
        let (d, s, e) = (load(&cell.due), load(&cell.staged), load(&cell.done));
        let state = cell.state.load(Ordering::Acquire);
        let held = load(&cell.reserved);
        writeln!(
            out,
            "{i},{},{d},{s},{e},{state},{},{held}",
            op.key, op.at_us
        )?;
    }
    out.into_inner().map_err(|e| e.into_error())?.finish()?;
    // 每笔账单从内存里清掉的时刻，用来看哪些密钥一直没轮到。
    let mut out = gz("cleared")?;
    writeln!(out, "cleared_us,key")?;
    for (us, key) in &cleared {
        writeln!(out, "{us},{key}")?;
    }
    out.into_inner().map_err(|e| e.into_error())?.finish()?;
    let mut out = gz("batches")?;
    writeln!(out, "end_us,size,wait_us,write_us,commit_us")?;
    for b in &batches {
        let end = b.end.saturating_duration_since(base).as_micros();
        writeln!(
            out,
            "{end},{},{},{},{}",
            b.size, b.wait_us, b.write_us, b.commit_us
        )?;
    }
    out.into_inner().map_err(|e| e.into_error())?.finish()?;

    for task in [flusher, listener, supervisor] {
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
    Ok(audit_ok)
}

fn main() -> Res<()> {
    let cfg = Config::load()?;
    let probe = Arc::new(Probe::default());
    tracing::subscriber::set_global_default(Tap(probe.clone()))?;
    // 与生产相同：工作线程数等于核数。
    let cores = std::thread::available_parallelism()?.get();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores)
        .enable_all()
        .build()?;
    let audit_ok = rt.block_on(async { tokio::spawn(run(cfg, probe)).await })??;
    rt.shutdown_background();
    // 3 = 跑完了，但对账不平。其他非零值 = 没跑完。
    std::process::exit(if audit_ok { 0 } else { 3 });
}
