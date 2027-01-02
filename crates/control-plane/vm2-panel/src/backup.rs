use crate::jscompat_local::iso_from_ms;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use vm2_store::Store;
use vm2_store::repos::scheduler_pools::valid_stored_service_tier_policy;

mod dump;
mod restore;

pub use dump::dump_pg_logical_ndjson_gz;
pub use restore::restore_pg_logical_ndjson_gz;

pub const SCHEDULE_KEY: &str = "backup_schedule";

pub fn default_schedule() -> Map<String, Value> {
    let Value::Object(m) = json!({ "enabled": true, "interval_hours": 24, "retention": 7 }) else {
        unreachable!()
    };
    m
}

#[derive(Clone, Debug, PartialEq)]
pub struct BackupError {
    pub code: Option<String>,
    pub message: String,
}

impl BackupError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.to_owned()),
            message: message.into(),
        }
    }
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<vm2_store::StoreError> for BackupError {
    fn from(e: vm2_store::StoreError) -> Self {
        BackupError::plain(e.to_string())
    }
}

impl From<std::io::Error> for BackupError {
    fn from(e: std::io::Error) -> Self {
        BackupError::plain(e.to_string())
    }
}

impl From<tokio_postgres::Error> for BackupError {
    fn from(e: tokio_postgres::Error) -> Self {
        BackupError::plain(e.to_string())
    }
}

type Result<T> = std::result::Result<T, BackupError>;

#[derive(Clone, Debug)]
pub struct BackupTools {
    pub pg_dump_bin: Option<String>,
    pub pg_restore_bin: Option<String>,
    pub pg_container: Option<String>,
    pub tmp_override: Option<PathBuf>,
    pub throttle: bool,
    pub read_bytes_per_sec: u64,
    pub env_disabled: bool,
    pub env_interval_hours: Option<String>,
    pub env_retention: Option<String>,
}

impl Default for BackupTools {
    fn default() -> Self {
        Self {
            pg_dump_bin: None,
            pg_restore_bin: None,
            pg_container: None,
            tmp_override: None,
            throttle: true,
            read_bytes_per_sec: 32 * 1024 * 1024,
            env_disabled: false,
            env_interval_hours: None,
            env_retention: None,
        }
    }
}

impl BackupTools {
    pub fn from_env(env: &crate::config::Env) -> Self {
        let get = |k: &str| {
            env.get(k)
                .map(str::to_owned)
                .filter(|v| !v.trim().is_empty())
        };
        Self {
            pg_dump_bin: get("KIN_PG_DUMP_BIN"),
            pg_restore_bin: get("KIN_PG_RESTORE_BIN"),
            pg_container: env.get("VM2API_PG_CONTAINER").map(|v| v.trim().to_owned()),
            tmp_override: get("KIN_BACKUP_TMPDIR").map(PathBuf::from),
            env_disabled: env.get("KIN_BACKUP_DISABLED") == Some("1"),
            env_interval_hours: get("KIN_BACKUP_INTERVAL_HOURS"),
            env_retention: get("KIN_BACKUP_RETENTION"),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PgRunner {
    Binary {
        bin: String,
        major: Option<u32>,
    },
    Docker {
        container: String,
        tool: String,
        major: Option<u32>,
    },
}

pub fn parse_pg_major_version(text: &str) -> Option<u32> {
    let re1 = regex::Regex::new(r"(?i)\(PostgreSQL\)\s+(\d+)").ok()?;
    if let Some(c) = re1.captures(text) {
        return c[1].parse().ok();
    }
    let re2 = regex::Regex::new(r"\b(\d+)\.\d+").ok()?;
    re2.captures(text).and_then(|c| c[1].parse().ok())
}

pub fn is_pg_version_mismatch(stderr: &str) -> bool {
    stderr
        .to_ascii_lowercase()
        .contains("server version mismatch")
}

fn version_satisfies(client: Option<u32>, server: Option<u32>) -> bool {
    match server {
        None => true,
        Some(s) => client.is_some_and(|c| c >= s),
    }
}

pub fn build_pg_tool_invocation(dsn: &str) -> (String, Option<String>) {
    if dsn.is_empty() {
        return (String::new(), None);
    }
    let Ok(mut u) = url::Url::parse(dsn) else {
        return (dsn.to_owned(), None);
    };
    let mut password = None;
    if let Some(p) = u.password() {
        if !p.is_empty() {
            password = Some(
                percent_encoding::percent_decode_str(p)
                    .decode_utf8_lossy()
                    .into_owned(),
            );
        }
        let _ = u.set_password(None);
    }
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    u.set_query(None);
    let base = u.to_string();
    if pairs.is_empty() {
        return (base, password);
    }
    let search = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter())
        .finish()
        .replace('+', "%20");
    (format!("{base}?{search}"), password)
}

fn is_local_pg_dsn(dsn: &str) -> bool {
    url::Url::parse(dsn)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_lowercase())
        })
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1")
}

pub fn build_docker_pg_uri(dsn: &str) -> (String, Option<String>) {
    let (uri, pw) = build_pg_tool_invocation(dsn);
    if uri.is_empty() {
        return (uri, pw);
    }
    match url::Url::parse(&uri) {
        Ok(mut u) => {
            let _ = u.set_host(Some("127.0.0.1"));
            let _ = u.set_port(Some(5432));
            (u.to_string(), pw)
        }
        Err(_) => (uri, pw),
    }
}

async fn probe_version(cmd: &str, args: &[&str]) -> Option<Option<u32>> {
    let out = tokio::process::Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = if out.stdout.is_empty() {
        String::from_utf8_lossy(&out.stderr).into_owned()
    } else {
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    Some(parse_pg_major_version(&text))
}

pub async fn resolve_pg_tool(
    tools: &BackupTools,
    tool: &str,
    server_major: Option<u32>,
    dsn: &str,
) -> Option<PgRunner> {
    let explicit = if tool == "pg_dump" {
        tools.pg_dump_bin.clone()
    } else {
        tools.pg_restore_bin.clone()
    };
    if let Some(bin) = explicit {
        if let Some(m) = probe_version(&bin, &["--version"]).await {
            if version_satisfies(m, server_major) {
                return Some(PgRunner::Binary { bin, major: m });
            }
        }
    }
    if let Some(m) = probe_version(tool, &["--version"]).await {
        if version_satisfies(m, server_major) {
            return Some(PgRunner::Binary {
                bin: tool.to_owned(),
                major: m,
            });
        }
    }
    if let Ok(rd) = std::fs::read_dir("/usr/lib/postgresql") {
        let mut vers: Vec<u32> = rd
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .collect();
        vers.sort_unstable_by(|a, b| b.cmp(a));
        for v in vers {
            if server_major.is_some_and(|s| v < s) {
                break;
            }
            let cand = format!("/usr/lib/postgresql/{v}/bin/{tool}");
            if let Some(m) = probe_version(&cand, &["--version"]).await {
                if version_satisfies(m, server_major) {
                    return Some(PgRunner::Binary {
                        bin: cand,
                        major: m,
                    });
                }
            }
        }
    }
    if is_local_pg_dsn(dsn) {
        let container = tools
            .pg_container
            .clone()
            .unwrap_or_else(|| "vm2api-postgres".to_owned());
        if !container.is_empty() {
            if let Some(m) = probe_version("docker", &["exec", &container, tool, "--version"]).await
            {
                if version_satisfies(m, server_major) {
                    return Some(PgRunner::Docker {
                        container,
                        tool: tool.to_owned(),
                        major: m,
                    });
                }
            }
        }
    }
    None
}

pub fn stamp(ms: i64) -> String {
    iso_from_ms(ms).replace([':', '.'], "-")
}

pub async fn sha256_file(path: &Path, rate: u64) -> std::io::Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let started = std::time::Instant::now();
    let mut total: u64 = 0;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
        pace(started, total, rate).await;
    }
    Ok(hex::encode(h.finalize()))
}

pub async fn pace(started: std::time::Instant, total: u64, rate: u64) {
    if rate == 0 {
        return;
    }
    let want = std::time::Duration::from_secs_f64(total as f64 / rate as f64);
    let el = started.elapsed();
    if want > el {
        tokio::time::sleep(want - el).await;
    }
}

fn ident_ok(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn command(tools: &BackupTools, program: &str, args: &[String]) -> tokio::process::Command {
    let mut argv: Vec<String> = Vec::new();
    if tools.throttle {
        if which("ionice") {
            argv.extend(["ionice".into(), "-c3".into()]);
        }
        if which("nice") {
            argv.extend(["nice".into(), "-n".into(), "19".into()]);
        }
    }
    argv.push(program.to_owned());
    argv.extend(args.iter().cloned());
    let mut c = tokio::process::Command::new(&argv[0]);
    c.args(&argv[1..]);
    c.kill_on_drop(true);
    c
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|d| {
            let p = d.join(bin);
            p.is_file()
        })
    })
}

pub async fn tar_available() -> bool {
    tokio::process::Command::new("tar")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

struct ChildOut {
    ok: bool,
    stderr: String,
}

async fn run_child(mut c: tokio::process::Command) -> Result<ChildOut> {
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    wait_child(c).await
}

/// Spawn with preconfigured stdio (`Command::output` would override file redirects with a pipe).
async fn wait_child(mut c: tokio::process::Command) -> Result<ChildOut> {
    let child = c.spawn()?;
    let out = child.wait_with_output().await?;
    Ok(ChildOut {
        ok: out.status.success(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn truncate300(s: &str) -> String {
    s.chars().take(300).collect()
}

pub struct BackupService {
    pub store: Store,
    pub project_root: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub backup_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub dsn: String,
    pub tools: BackupTools,
    pub restoring: Arc<AtomicBool>,
    running: AtomicBool,
    pub on_restored: parking_lot::RwLock<Option<Arc<dyn RestoreHook>>>,
}

#[async_trait::async_trait]
pub trait RestoreHook: Send + Sync {
    async fn restored(&self) -> std::result::Result<(), String>;
}

struct RunningGuard<'a>(&'a AtomicBool);
impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn rec_str<'a>(r: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn coded(code: &str, msg: impl Into<String>) -> BackupError {
    BackupError::new(code, msg)
}

impl BackupService {
    pub fn new(store: Store, data_dir: &Path, dsn: String) -> Self {
        Self {
            store,
            project_root: None,
            config_dir: None,
            backup_dir: data_dir.join("backups"),
            tmp_dir: data_dir.join("tmp"),
            dsn,
            tools: BackupTools::default(),
            restoring: Arc::new(AtomicBool::new(false)),
            running: AtomicBool::new(false),
            on_restored: parking_lot::RwLock::new(None),
        }
    }

    pub fn is_restoring(&self) -> bool {
        self.restoring.load(Ordering::Acquire)
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn now_ms(&self) -> i64 {
        self.store.now_ms()
    }

    pub async fn get_schedule(&self) -> Result<Map<String, Value>> {
        let mut cfg = default_schedule();
        if let Some(Value::Object(stored)) = self.store.settings().get(SCHEDULE_KEY).await? {
            for (k, v) in stored {
                cfg.insert(k, v);
            }
        }
        if self.tools.env_disabled {
            cfg.insert("enabled".into(), Value::Bool(false));
        }
        if let Some(raw) = &self.tools.env_interval_hours {
            let n = crate::config::js_number(raw);
            if n.is_finite() && n > 0.0 {
                cfg.insert(
                    "interval_hours".into(),
                    vm2_store::jscompat_local::number_value(n),
                );
            }
        }
        if let Some(raw) = &self.tools.env_retention {
            let n = crate::config::js_number(raw);
            if n.is_finite() && n > 0.0 {
                cfg.insert(
                    "retention".into(),
                    vm2_store::jscompat_local::number_value(n),
                );
            }
        }
        Ok(cfg)
    }

    pub async fn update_schedule(&self, patch: &Value) -> Result<Map<String, Value>> {
        let mut cur = default_schedule();
        if let Some(Value::Object(stored)) = self.store.settings().get(SCHEDULE_KEY).await? {
            for (k, v) in stored {
                cur.insert(k, v);
            }
        }
        let get = |k: &str| patch.get(k).filter(|v| !v.is_null());
        if let Some(v) = get("enabled") {
            cur.insert(
                "enabled".into(),
                Value::Bool(crate::jscompat_local::truthy(Some(v))),
            );
        }
        if let Some(v) = get("interval_hours") {
            let n = crate::handlers::risk::js_to_number(Some(v));
            if !n.is_finite() || !(1.0..=720.0).contains(&n) {
                return Err(coded("invalid_interval", "interval_hours must be 1..720"));
            }
            cur.insert(
                "interval_hours".into(),
                vm2_store::jscompat_local::number_value(n),
            );
        }
        if let Some(v) = get("retention") {
            let n = crate::handlers::risk::js_to_number(Some(v)).floor();
            if !n.is_finite() || !(1.0..=100.0).contains(&n) {
                return Err(coded("invalid_retention", "retention must be 1..100"));
            }
            cur.insert(
                "retention".into(),
                vm2_store::jscompat_local::number_value(n),
            );
        }
        self.store
            .settings()
            .set(SCHEDULE_KEY, &Value::Object(cur))
            .await?;
        self.get_schedule().await
    }

    pub async fn next_auto_at(&self) -> Result<Value> {
        let cfg = self.get_schedule().await?;
        if !crate::jscompat_local::truthy(cfg.get("enabled")) {
            return Ok(Value::Null);
        }
        let last = self.store.backup_records().last_successful(None).await?;
        let base = last
            .as_ref()
            .and_then(|r| rec_str(r, "created_at"))
            .and_then(vm2_store::jscompat_local::parse_date_ms)
            .unwrap_or(0) as f64;
        let hours = crate::handlers::risk::js_to_number(cfg.get("interval_hours"));
        let t = (self.now_ms() as f64).max(base + hours * 3_600_000.0);
        Ok(if t.is_finite() {
            Value::String(iso_from_ms(t as i64))
        } else {
            Value::Null
        })
    }

    pub async fn should_run_scheduled(&self) -> Result<bool> {
        let cfg = self.get_schedule().await?;
        if !crate::jscompat_local::truthy(cfg.get("enabled"))
            || self.is_running()
            || self.is_restoring()
        {
            return Ok(false);
        }
        let Some(last) = self.store.backup_records().last_successful(None).await? else {
            return Ok(true);
        };
        let at = rec_str(&last, "created_at")
            .and_then(vm2_store::jscompat_local::parse_date_ms)
            .map_or(f64::NAN, |v| v as f64);
        let hours = crate::handlers::risk::js_to_number(cfg.get("interval_hours"));
        Ok(self.now_ms() as f64 - at >= hours * 3_600_000.0)
    }

    pub async fn list(&self) -> Result<Vec<Value>> {
        Ok(self
            .store
            .backup_records()
            .list(Some(100.0))
            .await?
            .into_iter()
            .map(|mut r| {
                let exists = rec_str(&r, "file_path").is_some_and(|p| Path::new(p).exists());
                r.insert("file_exists".into(), Value::Bool(exists));
                Value::Object(r)
            })
            .collect())
    }

    pub async fn get(&self, id: &str) -> Result<Option<Map<String, Value>>> {
        Ok(self.store.backup_records().get(id).await?)
    }

    pub async fn remove(&self, id: &str) -> Result<bool> {
        let Some(rec) = self.get(id).await? else {
            return Ok(false);
        };
        if let Some(p) = rec_str(&rec, "file_path") {
            let _ = tokio::fs::remove_file(p).await;
        }
        let c = self.store.backup_records().remove(id).await?;
        Ok(c.publish(self.store.cache().as_ref()))
    }

    async fn mkdtemp(&self, prefix: &str) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt as _;
        let base = self
            .tools
            .tmp_override
            .clone()
            .unwrap_or_else(|| self.tmp_dir.clone());
        tokio::fs::create_dir_all(&base).await?;
        let _ = tokio::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).await;
        for _ in 0..16 {
            let suffix: String = crate::jscompat_local::random_bytes::<6>()
                .iter()
                .map(|b| {
                    const A: &[u8] =
                        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
                    A[(*b as usize) % A.len()] as char
                })
                .collect();
            let dir = base.join(format!("{prefix}{suffix}"));
            match tokio::fs::create_dir(&dir).await {
                Ok(()) => {
                    let _ =
                        tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                            .await;
                    return Ok(dir);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(BackupError::plain("mkdtemp: no free name"))
    }

    async fn server_major(&self) -> Option<u32> {
        let c = self.store.db().heavy().await.ok()?;
        let row = c.query_one("SHOW server_version_num", &[]).await.ok()?;
        let s: String = row.try_get(0).ok()?;
        let n: f64 = s.parse().ok()?;
        (n.is_finite() && n >= 10000.0).then(|| (n / 10000.0).floor() as u32)
    }

    async fn current_schema(&self) -> Option<String> {
        let c = self.store.db().heavy().await.ok()?;
        let row = c
            .query_one("SELECT current_schema() AS s", &[])
            .await
            .ok()?;
        let s: Option<String> = row.try_get(0).ok()?;
        s.filter(|s| ident_ok(s))
    }

    pub async fn create_backup(
        &self,
        kind: &str,
        note: Option<String>,
    ) -> Result<Map<String, Value>> {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(coded("backup_in_progress", "backup already in progress"));
        }
        let _guard = RunningGuard(&self.running);
        self.create_backup_locked(kind, note).await
    }

    async fn create_backup_locked(
        &self,
        kind: &str,
        note: Option<String>,
    ) -> Result<Map<String, Value>> {
        let id = format!(
            "bak_{}",
            hex::encode(crate::jscompat_local::random_bytes::<6>())
        );
        let created_ms = self.now_ms();
        let created_at = iso_from_ms(created_ms);
        let retention = {
            let cfg = self.get_schedule().await?;
            crate::handlers::risk::js_to_number(cfg.get("retention"))
        };
        let res = self
            .run_pg_backup_job(&id, &created_at, created_ms, kind, note.clone(), retention)
            .await;
        if let Err(e) = &res {
            // The job records its own failure; this covers failures before the job row exists.
            if matches!(self.get(&id).await, Ok(None)) {
                let _ = self
                    .insert_rec(failed_rec(
                        &id,
                        &created_at,
                        kind,
                        &e.message,
                        note.as_deref(),
                    ))
                    .await;
            }
        }
        res
    }

    async fn insert_rec(&self, rec: Map<String, Value>) -> Result<Option<Map<String, Value>>> {
        let c = self.store.backup_records().insert(&rec).await?;
        Ok(c.publish(self.store.cache().as_ref()))
    }

    async fn run_pg_backup_job(
        &self,
        id: &str,
        created_at: &str,
        created_ms: i64,
        kind: &str,
        note: Option<String>,
        retention: f64,
    ) -> Result<Map<String, Value>> {
        let mut tmp: Option<PathBuf> = None;
        let out: Result<Map<String, Value>> = async {
            use std::os::unix::fs::PermissionsExt as _;
            tokio::fs::create_dir_all(&self.backup_dir).await?;
            let _ = tokio::fs::set_permissions(
                &self.backup_dir,
                std::fs::Permissions::from_mode(0o700),
            )
            .await;
            let t = self.mkdtemp("kin-backup-").await?;
            tmp = Some(t.clone());
            let db_dir = t.join("db");
            tokio::fs::create_dir_all(&db_dir).await?;

            let server_major = self.server_major().await;
            let runner = if self.dsn.is_empty() {
                None
            } else {
                resolve_pg_tool(&self.tools, "pg_dump", server_major, &self.dsn).await
            };
            let mut db_snap = db_dir.join("kin.pgdump");
            let mut db_rel = "db/kin.pgdump";
            let mut format = "pg_dump_custom";
            let mut dumped_custom = false;
            if let Some(runner) = &runner {
                let mut dump_args: Vec<String> = vec![
                    "--format=custom".into(),
                    "--no-owner".into(),
                    "--no-privileges".into(),
                ];
                if let Some(sc) = self.current_schema().await {
                    dump_args.push(format!("--schema={sc}"));
                }
                let r = self.exec_pg_dump(runner, &dump_args, &db_snap).await?;
                if r.ok {
                    dumped_custom = true;
                } else {
                    let _ = tokio::fs::remove_file(&db_snap).await;
                    let stderr = truncate300(&r.stderr);
                    if is_pg_version_mismatch(&stderr) {
                        tracing::warn!(%stderr, "pg_dump version mismatch, falling back to logical NDJSON dump");
                    } else {
                        return Err(BackupError::plain(format!("pg_dump failed: {stderr}")));
                    }
                }
            }
            if !dumped_custom {
                db_snap = db_dir.join("kin.pg.ndjson.gz");
                db_rel = "db/kin.pg.ndjson.gz";
                format = "pg_logical_ndjson_gz";
                dump_pg_logical_ndjson_gz(&self.store, &db_snap, created_ms).await?;
            }
            let rate = self.tools.read_bytes_per_sec;
            let db_bytes = tokio::fs::metadata(&db_snap).await?.len();
            let mut includes = json!({ "db": true, "engine": "postgres", "format": format, "vms": 0, "config": 0 });
            let mut sha256s = Map::new();
            sha256s.insert(db_rel.into(), Value::String(sha256_file(&db_snap, rate).await?));
            self.stage_vms_and_config(&t, &mut includes, &mut sha256s).await;
            let manifest = json!({
                "version": 2,
                "engine": "postgres",
                "format": format,
                "tool": "kin-gateway",
                "created_at": created_at,
                "kind": kind,
                "includes": includes,
                "sha256s": sha256s,
            });
            tokio::fs::write(t.join("manifest.json"), json_pretty2(&manifest)).await?;

            let mut note_out = note.clone();
            let (file_name, file_path) = if tar_available().await {
                let name = format!("kin-backup-{}.tar.gz", stamp(created_ms));
                let path = self.backup_dir.join(&name);
                let args: Vec<String> = vec![
                    "-czf".into(),
                    path.to_string_lossy().into_owned(),
                    "-C".into(),
                    t.to_string_lossy().into_owned(),
                    ".".into(),
                ];
                let r = run_child(command(&self.tools, "tar", &args)).await?;
                if !r.ok {
                    return Err(BackupError::plain(format!("tar failed: {}", truncate300(&r.stderr))));
                }
                (name, path)
            } else {
                let ext = if format == "pg_dump_custom" { "pgdump" } else { "pg.ndjson.gz" };
                let name = format!("kin-backup-{}.{ext}", stamp(created_ms));
                let path = self.backup_dir.join(&name);
                tokio::fs::copy(&db_snap, &path).await?;
                note_out = Some(
                    [note.clone(), Some("tar unavailable — db-only PostgreSQL snapshot".into())]
                        .into_iter()
                        .flatten()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" | "),
                );
                (name, path)
            };
            let _ = tokio::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).await;
            let size = tokio::fs::metadata(&file_path).await?.len();
            let sha = sha256_file(&file_path, rate).await?;
            let mut rec = Map::new();
            rec.insert("id".into(), json!(id));
            rec.insert("created_at".into(), json!(created_at));
            rec.insert("kind".into(), json!(kind));
            rec.insert("status".into(), json!("ok"));
            rec.insert("file_path".into(), json!(file_path.to_string_lossy()));
            rec.insert("file_name".into(), json!(file_name));
            rec.insert("size_bytes".into(), json!(size));
            rec.insert("sha256".into(), json!(sha));
            rec.insert("db_bytes".into(), json!(db_bytes));
            rec.insert("includes".into(), includes);
            rec.insert("error".into(), Value::Null);
            rec.insert("note".into(), note_out.map_or(Value::Null, Value::String));
            let stored = self.insert_rec(rec).await?.unwrap_or_default();
            self.apply_retention(retention).await;
            Ok(stored)
        }
        .await;
        if let Err(e) = &out {
            let _ = self
                .insert_rec(failed_rec(
                    id,
                    created_at,
                    kind,
                    &e.message,
                    note.as_deref(),
                ))
                .await;
        }
        if let Some(t) = tmp {
            let _ = tokio::fs::remove_dir_all(&t).await;
        }
        out
    }

    async fn apply_retention(&self, retention: f64) {
        let repo = self.store.backup_records();
        let keep = if retention.is_finite() {
            retention as i64
        } else {
            0
        };
        let mut drop = repo.beyond_retention(keep).await.unwrap_or_default();
        drop.extend(repo.pre_restore_beyond(3).await.unwrap_or_default());
        for rec in drop {
            if let Some(p) = rec_str(&rec, "file_path") {
                let _ = tokio::fs::remove_file(p).await;
            }
            if let Some(id) = rec_str(&rec, "id") {
                if let Ok(c) = repo.remove(id).await {
                    c.publish(self.store.cache().as_ref());
                }
            }
        }
    }

    async fn register_orphan_archives(&self, known: &[Map<String, Value>]) -> Result<()> {
        let repo = self.store.backup_records();
        let mut existing: std::collections::HashSet<String> = repo
            .list(Some(500.0))
            .await?
            .iter()
            .filter_map(|r| rec_str(r, "file_name").map(str::to_owned))
            .collect();
        for rec in known {
            let (Some(name), Some(path)) = (rec_str(rec, "file_name"), rec_str(rec, "file_path"))
            else {
                continue;
            };
            if !existing.contains(name) && Path::new(path).exists() {
                let mut r = rec.clone();
                r.remove("file_exists");
                if self.insert_rec(r).await.is_ok() {
                    existing.insert(name.to_owned());
                }
            }
        }
        if !self.backup_dir.exists() {
            return Ok(());
        }
        let re = regex::Regex::new(r"^kin-backup-.*\.(tar\.gz|db\.gz|pgdump|pg\.ndjson\.gz)$")
            .map_err(|e| BackupError::plain(e.to_string()))?;
        for f in sorted_names(&self.backup_dir) {
            if !re.is_match(&f) || existing.contains(&f) {
                continue;
            }
            let fp = self.backup_dir.join(&f);
            let Ok(meta) = tokio::fs::metadata(&fp).await else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            let Ok(sha) = sha256_file(&fp, self.tools.read_bytes_per_sec).await else {
                continue;
            };
            let mut r = Map::new();
            r.insert(
                "id".into(),
                json!(format!(
                    "bak_{}",
                    hex::encode(crate::jscompat_local::random_bytes::<6>())
                )),
            );
            r.insert("created_at".into(), json!(iso_from_ms(mtime)));
            r.insert("kind".into(), json!("imported"));
            r.insert("status".into(), json!("ok"));
            r.insert("file_path".into(), json!(fp.to_string_lossy()));
            r.insert("file_name".into(), json!(f));
            r.insert("size_bytes".into(), json!(meta.len()));
            r.insert("sha256".into(), json!(sha));
            r.insert("db_bytes".into(), Value::Null);
            r.insert("includes".into(), Value::Null);
            r.insert("error".into(), Value::Null);
            r.insert(
                "note".into(),
                json!("re-registered from disk after restore"),
            );
            if self.insert_rec(r).await.is_ok() {
                existing.insert(f);
            }
        }
        Ok(())
    }

    pub async fn clean_staging(&self) -> Vec<PathBuf> {
        let mut bases = vec![self.tmp_dir.clone()];
        if let Some(t) = &self.tools.tmp_override {
            if !bases.contains(t) {
                bases.insert(0, t.clone());
            }
        }
        let mut removed = Vec::new();
        for base in bases {
            for name in sorted_names(&base) {
                let ok = name.len() == "kin-backup-".len() + 6
                    && name.starts_with("kin-backup-")
                    && name["kin-backup-".len()..]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric());
                if !ok {
                    continue;
                }
                let dir = base.join(&name);
                if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
                    && tokio::fs::remove_dir_all(&dir).await.is_ok()
                {
                    removed.push(dir);
                }
            }
        }
        removed
    }
}

trait Mode0600 {
    fn mode_0600(&mut self) -> &mut Self;
}

impl Mode0600 for std::fs::OpenOptions {
    fn mode_0600(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt as _;
        self.mode(0o600)
    }
}

pub fn is_vm_record_file(name: &str) -> bool {
    if !name.ends_with(".json") || name.starts_with('.') {
        return false;
    }
    let id = name[..name.len() - 5].to_lowercase();
    !(id.is_empty()
        || ["active", "create", "create-options", "import", "package"].contains(&id.as_str())
        || id.ends_with("-chat"))
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn failed_rec(
    id: &str,
    created_at: &str,
    kind: &str,
    err: &str,
    note: Option<&str>,
) -> Map<String, Value> {
    let mut r = Map::new();
    r.insert("id".into(), json!(id));
    r.insert("created_at".into(), json!(created_at));
    r.insert("kind".into(), json!(kind));
    r.insert("status".into(), json!("failed"));
    for k in [
        "file_path",
        "file_name",
        "size_bytes",
        "sha256",
        "db_bytes",
        "includes",
    ] {
        r.insert(k.into(), Value::Null);
    }
    r.insert(
        "error".into(),
        json!(err.chars().take(500).collect::<String>()),
    );
    r.insert("note".into(), note.map_or(Value::Null, |n| json!(n)));
    r
}

pub fn json_pretty2(v: &Value) -> String {
    let buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b"  ");
    let mut ser = serde_json::Serializer::with_formatter(buf, fmt);
    serde::Serialize::serialize(v, &mut ser).ok();
    String::from_utf8(ser.into_inner()).unwrap_or_default()
}

const TABLES_SQL: &str = "SELECT table_name::text FROM information_schema.tables
      WHERE table_schema = current_schema()
        AND table_type = 'BASE TABLE'
        AND table_name <> 'schema_migrations'
      ORDER BY table_name";

async fn order_tables_by_fk(c: &tokio_postgres::Client, tables: &[String]) -> Result<Vec<String>> {
    let rows = c
        .query(
            "SELECT DISTINCT
      tc.table_name::text AS child_table,
      ccu.table_name::text AS parent_table
    FROM information_schema.table_constraints tc
    JOIN information_schema.constraint_column_usage ccu
      ON tc.constraint_name = ccu.constraint_name
     AND tc.table_schema = ccu.table_schema
    WHERE tc.constraint_type = 'FOREIGN KEY'
      AND tc.table_schema = current_schema()",
            &[],
        )
        .await?;
    use std::collections::{BTreeSet, HashMap};
    let set: BTreeSet<&str> = tables.iter().map(String::as_str).collect();
    let mut deps: HashMap<&str, Vec<String>> =
        tables.iter().map(|t| (t.as_str(), Vec::new())).collect();
    let mut children: HashMap<&str, Vec<String>> =
        tables.iter().map(|t| (t.as_str(), Vec::new())).collect();
    for r in &rows {
        let child: String = r.get(0);
        let parent: String = r.get(1);
        if child == parent || !set.contains(child.as_str()) || !set.contains(parent.as_str()) {
            continue;
        }
        let d = deps.get_mut(child.as_str()).expect("known");
        if !d.contains(&parent) {
            d.push(parent.clone());
        }
        let ch = children.get_mut(parent.as_str()).expect("known");
        if !ch.contains(&child) {
            ch.push(child.clone());
        }
    }
    let mut ordered: Vec<String> = Vec::new();
    let mut queue: std::collections::VecDeque<String> = tables
        .iter()
        .filter(|t| deps[t.as_str()].is_empty())
        .cloned()
        .collect();
    let mut seen: BTreeSet<String> = queue.iter().cloned().collect();
    while let Some(cur) = queue.pop_front() {
        ordered.push(cur.clone());
        let kids = children[cur.as_str()].clone();
        for ch in kids {
            let d = deps.get_mut(ch.as_str()).expect("known");
            d.retain(|p| p != &cur);
            if d.is_empty() && !seen.contains(&ch) {
                seen.insert(ch.clone());
                queue.push_back(ch);
            }
        }
    }
    for t in tables {
        if !seen.contains(t) {
            ordered.push(t.clone());
        }
    }
    Ok(ordered)
}
