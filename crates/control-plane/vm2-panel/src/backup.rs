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

    async fn exec_pg_dump(
        &self,
        runner: &PgRunner,
        dump_args: &[String],
        out_file: &Path,
    ) -> Result<ChildOut> {
        match runner {
            PgRunner::Docker { container, .. } => {
                let (uri, pw) = build_docker_pg_uri(&self.dsn);
                let mut args: Vec<String> = vec!["exec".into()];
                if pw.is_some() {
                    args.extend(["-e".into(), "PGPASSWORD".into()]);
                }
                args.push(container.clone());
                args.push("pg_dump".into());
                args.extend(dump_args.iter().cloned());
                args.push(uri);
                let mut c = command(&self.tools, "docker", &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                let out = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode_0600()
                    .open(out_file)?;
                c.stdin(Stdio::null())
                    .stdout(Stdio::from(out))
                    .stderr(Stdio::piped());
                wait_child(c).await
            }
            PgRunner::Binary { bin, .. } => {
                let (uri, pw) = build_pg_tool_invocation(&self.dsn);
                let mut args: Vec<String> = dump_args.to_vec();
                args.push(format!("--file={}", out_file.to_string_lossy()));
                args.push(uri);
                let mut c = command(&self.tools, bin, &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                run_child(c).await
            }
        }
    }

    async fn check_pool_archive(&self, runner: &PgRunner, db_file: &Path) -> Result<()> {
        let mut cmd = match runner {
            PgRunner::Docker { container, .. } => command(
                &self.tools,
                "docker",
                &[
                    "exec".into(),
                    "-i".into(),
                    container.clone(),
                    "pg_restore".into(),
                ],
            ),
            PgRunner::Binary { bin, .. } => command(&self.tools, bin, &[]),
        };
        cmd.args(["--data-only", "--table=scheduler_pools", "--file=-"]);
        if let Some(schema) = self.current_schema().await {
            cmd.arg(format!("--schema={schema}"));
        }
        let mut child = cmd
            .stdin(Stdio::from(std::fs::File::open(db_file)?))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let out = child.stdout.take().ok_or_else(incompatible_pool_policy)?;
        check_pool_copy(tokio::io::BufReader::new(out)).await?;
        if !child.wait().await?.success() {
            return Err(coded("backup_incompatible", "无法检查备份中的分组池"));
        }
        Ok(())
    }

    async fn exec_pg_restore(
        &self,
        runner: &PgRunner,
        restore_args: &[String],
        db_file: &Path,
    ) -> Result<ChildOut> {
        match runner {
            PgRunner::Docker { container, .. } => {
                let (uri, pw) = build_docker_pg_uri(&self.dsn);
                let mut args: Vec<String> = vec!["exec".into(), "-i".into()];
                if pw.is_some() {
                    args.extend(["-e".into(), "PGPASSWORD".into()]);
                }
                args.push(container.clone());
                args.push("pg_restore".into());
                args.extend(restore_args.iter().cloned());
                args.push(format!("--dbname={uri}"));
                let mut c = command(&self.tools, "docker", &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                let input = std::fs::File::open(db_file)?;
                c.stdin(Stdio::from(input))
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                wait_child(c).await
            }
            PgRunner::Binary { bin, .. } => {
                let (uri, pw) = build_pg_tool_invocation(&self.dsn);
                let mut args: Vec<String> = restore_args.to_vec();
                args.push(format!("--dbname={uri}"));
                args.push(db_file.to_string_lossy().into_owned());
                let mut c = command(&self.tools, bin, &args);
                if let Some(p) = pw {
                    c.env("PGPASSWORD", p);
                }
                run_child(c).await
            }
        }
    }

    async fn stage_vms_and_config(
        &self,
        tmp: &Path,
        includes: &mut Value,
        sha256s: &mut Map<String, Value>,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let rate = self.tools.read_bytes_per_sec;
        let bump = |includes: &mut Value, key: &str| {
            if let Some(n) = includes.get(key).and_then(Value::as_i64) {
                includes[key] = json!(n + 1);
            }
        };
        if let Some(root) = &self.project_root {
            let vms = root.join("vms");
            if vms.is_dir() {
                let out = tmp.join("vms");
                let _ = tokio::fs::create_dir_all(&out).await;
                for f in sorted_names(&vms) {
                    if !f.ends_with(".json") {
                        continue;
                    }
                    let src = vms.join(&f);
                    if !src.is_file() {
                        continue;
                    }
                    if tokio::fs::copy(&src, out.join(&f)).await.is_err() {
                        continue;
                    }
                    let _ = tokio::fs::set_permissions(
                        out.join(&f),
                        std::fs::Permissions::from_mode(0o600),
                    )
                    .await;
                    if let Ok(h) = sha256_file(&src, rate).await {
                        sha256s.insert(format!("vms/{f}"), Value::String(h));
                        bump(includes, "vms");
                    }
                }
            }
        }
        if let Some(cfg) = &self.config_dir {
            if cfg.is_dir() {
                let out = tmp.join("config");
                let _ = tokio::fs::create_dir_all(&out).await;
                for f in sorted_names(cfg) {
                    if !f.ends_with(".json") {
                        continue;
                    }
                    let src = cfg.join(&f);
                    if !src.is_file() {
                        continue;
                    }
                    if tokio::fs::copy(&src, out.join(&f)).await.is_err() {
                        continue;
                    }
                    if let Ok(h) = sha256_file(&src, rate).await {
                        sha256s.insert(format!("config/{f}"), Value::String(h));
                        bump(includes, "config");
                    }
                }
            }
        }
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

    async fn pg_restore_available(&self) -> bool {
        let major = self.server_major().await;
        resolve_pg_tool(&self.tools, "pg_restore", major, &self.dsn)
            .await
            .is_some()
    }

    async fn prepare_restore_archive(
        &self,
        rec: &Map<String, Value>,
    ) -> Result<(Option<PathBuf>, PathBuf)> {
        let file_path = PathBuf::from(rec_str(rec, "file_path").unwrap_or(""));
        let file_name = rec_str(rec, "file_name")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                file_path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        if let Some(engine) = rec
            .get("includes")
            .and_then(|i| i.get("engine"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if engine != "postgres" {
                return Err(coded(
                    "backup_incompatible",
                    format!(
                        "backup engine ({engine}) is incompatible with current database (postgres)"
                    ),
                ));
            }
        }
        let rate = self.tools.read_bytes_per_sec;
        if file_name.ends_with(".tar.gz") {
            let tmp = self.mkdtemp("kin-restore-").await?;
            let r: Result<PathBuf> = async {
                let args: Vec<String> = vec![
                    "-xzf".into(),
                    file_path.to_string_lossy().into_owned(),
                    "-C".into(),
                    tmp.to_string_lossy().into_owned(),
                ];
                let out = match run_child(command(&self.tools, "tar", &args)).await {
                    Ok(o) => o,
                    Err(e) => {
                        return Err(BackupError::plain(format!(
                            "tar extract failed: {}",
                            truncate300(&e.message)
                        )));
                    }
                };
                if !out.ok {
                    return Err(coded(
                        "backup_corrupt",
                        format!("tar extract failed: {}", truncate300(&out.stderr)),
                    ));
                }
                let manifest: Option<Value> = tokio::fs::read_to_string(tmp.join("manifest.json"))
                    .await
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok());
                if let Some(engine) = manifest
                    .as_ref()
                    .and_then(|m| m.get("engine"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if engine != "postgres" {
                        return Err(coded(
                            "backup_incompatible",
                            format!("backup engine ({engine}) is incompatible with current database (postgres)"),
                        ));
                    }
                }
                let want = |k: &str| {
                    manifest
                        .as_ref()
                        .and_then(|m| m.get("sha256s"))
                        .and_then(|s| s.get(k))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                let dump = tmp.join("db").join("kin.pgdump");
                let ndjson = tmp.join("db").join("kin.pg.ndjson.gz");
                if dump.exists() {
                    if let Some(w) = want("db/kin.pgdump") {
                        if sha256_file(&dump, rate).await? != w {
                            return Err(coded("backup_corrupt", "pg dump sha256 mismatch inside archive"));
                        }
                    }
                    if !self.pg_restore_available().await {
                        return Err(coded(
                            "pg_restore_missing",
                            "pg_restore binary is required to restore custom PostgreSQL dumps",
                        ));
                    }
                    return Ok(dump);
                }
                if ndjson.exists() {
                    if let Some(w) = want("db/kin.pg.ndjson.gz") {
                        if sha256_file(&ndjson, rate).await? != w {
                            return Err(coded("backup_corrupt", "pg snapshot sha256 mismatch inside archive"));
                        }
                    }
                    return Ok(ndjson);
                }
                Err(coded("backup_incompatible", "no PostgreSQL snapshot inside backup archive"))
            }
            .await;
            return match r {
                Ok(db) => Ok((Some(tmp), db)),
                Err(e) => {
                    let _ = tokio::fs::remove_dir_all(&tmp).await;
                    Err(e)
                }
            };
        }
        if file_name.ends_with(".pgdump") {
            if !self.pg_restore_available().await {
                return Err(coded(
                    "pg_restore_missing",
                    "pg_restore binary is required to restore custom PostgreSQL dumps",
                ));
            }
            return Ok((None, file_path));
        }
        if file_name.ends_with(".pg.ndjson.gz") {
            return Ok((None, file_path));
        }
        Err(coded(
            "backup_incompatible",
            format!("unsupported backup format for PostgreSQL: {file_name}"),
        ))
    }

    /// Restores a backup while holding `restoring = true` (429 `restore_in_progress` on inference).
    pub async fn restore_backup(&self, id: &str) -> Result<Value> {
        let Some(rec) = self.get(id).await? else {
            return Err(coded("backup_not_found", "backup not found"));
        };
        if rec_str(&rec, "status") != Some("ok") {
            return Err(coded("backup_not_ok", "backup record is not restorable"));
        }
        let file_path = rec_str(&rec, "file_path").map(PathBuf::from);
        let Some(file_path) = file_path.filter(|p| p.exists()) else {
            return Err(coded("backup_file_missing", "backup file missing on disk"));
        };
        if self.is_restoring() {
            return Err(coded("restore_in_progress", "restore already in progress"));
        }
        if self.is_running() {
            return Err(coded("backup_in_progress", "backup already in progress"));
        }
        let actual = sha256_file(&file_path, self.tools.read_bytes_per_sec).await?;
        if rec_str(&rec, "sha256").is_some_and(|s| s != actual) {
            return Err(coded("backup_corrupt", "backup archive sha256 mismatch"));
        }
        if self
            .restoring
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(coded("restore_in_progress", "restore already in progress"));
        }
        let mut tmp: Option<PathBuf> = None;
        let out: Result<Value> = async {
            let (t, db_file) = self.prepare_restore_archive(&rec).await?;
            tmp = t.clone();
            let pre = self
                .create_backup("pre_restore", Some(format!("before restore of {id}")))
                .await?;
            self.restore_postgres_snapshot(&db_file).await?;
            self.store.cache().clear_all_local("backup_restore");
            if let (Some(root), Some(t)) = (&self.project_root, &t) {
                let src = t.join("vms");
                if src.is_dir() {
                    let dst = root.join("vms");
                    let _ = tokio::fs::create_dir_all(&dst).await;
                    for f in sorted_names(&dst) {
                        if is_vm_record_file(&f) || f == "active.json" {
                            let _ = tokio::fs::remove_file(dst.join(&f)).await;
                        }
                    }
                    for f in sorted_names(&src) {
                        tokio::fs::copy(src.join(&f), dst.join(&f)).await?;
                        use std::os::unix::fs::PermissionsExt as _;
                        let _ = tokio::fs::set_permissions(
                            dst.join(&f),
                            std::fs::Permissions::from_mode(0o600),
                        )
                        .await;
                    }
                }
            }
            if let (Some(cfg), Some(t)) = (&self.config_dir, &t) {
                let src = t.join("config");
                if src.is_dir() {
                    let _ = tokio::fs::create_dir_all(cfg).await;
                    for f in sorted_names(&src) {
                        tokio::fs::copy(src.join(&f), cfg.join(&f)).await?;
                    }
                }
            }
            let _ = self
                .register_orphan_archives(&[pre.clone(), rec.clone()])
                .await;
            let hook = self.on_restored.read().clone();
            if let Some(h) = hook {
                h.restored().await.map_err(BackupError::plain)?;
            }
            Ok(json!({
                "ok": true,
                "restored": id,
                "pre_restore": pre.get("id").cloned().unwrap_or(Value::Null),
            }))
        }
        .await;
        self.restoring.store(false, Ordering::Release);
        if let Some(t) = tmp {
            let _ = tokio::fs::remove_dir_all(&t).await;
        }
        out
    }

    async fn restore_postgres_snapshot(&self, db_file: &Path) -> Result<()> {
        let name = db_file.to_string_lossy();
        if name.ends_with(".pgdump") {
            let major = self.server_major().await;
            let Some(runner) = resolve_pg_tool(&self.tools, "pg_restore", major, &self.dsn).await
            else {
                let hint = major.map(|m| format!(" (>= {m})")).unwrap_or_default();
                return Err(coded(
                    "pg_restore_missing",
                    format!(
                        "compatible pg_restore binary{hint} is required to restore custom PostgreSQL dumps"
                    ),
                ));
            };
            self.check_pool_archive(&runner, db_file).await?;
            let mut args: Vec<String> = [
                "--clean",
                "--if-exists",
                "--no-owner",
                "--no-privileges",
                "--single-transaction",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            if let Some(sc) = self.current_schema().await {
                args.push(format!("--schema={sc}"));
            }
            let r = self.exec_pg_restore(&runner, &args, db_file).await?;
            if !r.ok {
                return Err(BackupError::plain(format!(
                    "pg_restore failed: {}",
                    truncate300(&r.stderr)
                )));
            }
            return Ok(());
        }
        if !name.ends_with(".pg.ndjson.gz") {
            return Err(coded(
                "backup_incompatible",
                format!(
                    "unsupported PostgreSQL backup file: {}",
                    db_file
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
            ));
        }
        restore_pg_logical_ndjson_gz(&self.store, db_file).await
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

pub async fn dump_pg_logical_ndjson_gz(store: &Store, out_file: &Path, now_ms: i64) -> Result<()> {
    use std::io::Write as _;
    if let Some(dir) = out_file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(out_file)?
    };
    let mut gz =
        flate2::write::GzEncoder::new(std::io::BufWriter::new(file), flate2::Compression::new(6));
    let mut c = store.db().heavy().await?;
    let tx = c
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let tables: Vec<String> = tx
        .query(TABLES_SQL, &[])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|t| ident_ok(t))
        .collect();
    let ordered = order_tables_by_fk(tx.client(), &tables).await?;
    let meta = json!({
        "type": "meta",
        "engine": "postgres",
        "format": "pg_logical_ndjson_gz",
        "fk_ordered": true,
        "tables": ordered,
        "created_at": iso_from_ms(now_ms),
    });
    writeln!(gz, "{}", meta)?;
    for table in &ordered {
        let cols: Vec<String> = tx
            .query(
                "SELECT column_name::text FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = $1 ORDER BY ordinal_position",
                &[table],
            )
            .await?
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect();
        writeln!(
            gz,
            "{}",
            json!({ "type": "table", "name": table, "columns": cols })
        )?;
        tx.batch_execute(&format!(
            "DECLARE \"vm2api_dump_cur\" NO SCROLL CURSOR FOR SELECT * FROM \"{table}\""
        ))
        .await?;
        loop {
            let rows = tx.query("FETCH 1000 FROM \"vm2api_dump_cur\"", &[]).await?;
            if rows.is_empty() {
                break;
            }
            let out: Vec<Value> = rows.iter().map(crate::pgrow::row_json).collect();
            writeln!(
                gz,
                "{}",
                json!({ "type": "rows", "table": table, "rows": out })
            )?;
            if rows.len() < 1000 {
                break;
            }
            tokio::task::yield_now().await;
        }
        tx.batch_execute("CLOSE \"vm2api_dump_cur\"").await?;
    }
    tx.commit().await?;
    let mut inner = gz.finish()?;
    inner.flush()?;
    Ok(())
}

fn restore_param(v: &Value, data_type: &str) -> Option<String> {
    match v {
        Value::Null => None,
        _ if data_type == "json" || data_type == "jsonb" => Some(v.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(crate::jscompat_local::js_number_string(n)),
        Value::Array(a) => Some(pg_array_literal(a)),
        Value::Object(o) => {
            if data_type == "bytea" && o.get("type").and_then(Value::as_str) == Some("Buffer") {
                let bytes: Vec<u8> = o
                    .get("data")
                    .and_then(Value::as_array)
                    .map(|d| {
                        d.iter()
                            .filter_map(|x| x.as_u64())
                            .map(|x| x as u8)
                            .collect()
                    })
                    .unwrap_or_default();
                return Some(format!("\\x{}", hex::encode(bytes)));
            }
            Some(v.to_string())
        }
    }
}

fn pg_array_literal(a: &[Value]) -> String {
    let mut out = String::from("{");
    for (i, v) in a.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v {
            Value::Null => out.push_str("NULL"),
            Value::Array(inner) => out.push_str(&pg_array_literal(inner)),
            other => {
                let s = match other {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => crate::jscompat_local::js_number_string(n),
                    Value::Bool(b) => b.to_string(),
                    o => o.to_string(),
                };
                out.push('"');
                out.push_str(&s.replace('\\', "\\\\").replace('"', "\\\""));
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

fn incompatible_pool_policy() -> BackupError {
    coded("backup_incompatible", "备份中的分组池推理速度策略无效")
}

// pg_restore commits its own transaction. Check the COPY stream before --clean.
async fn check_pool_copy(reader: impl tokio::io::AsyncBufRead + Unpin) -> Result<()> {
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.starts_with("INSERT INTO ") {
            return Err(coded("backup_incompatible", "分组池备份必须使用 COPY 格式"));
        }
        if !line.starts_with("COPY ") {
            continue;
        }
        let columns = line
            .strip_suffix(") FROM stdin;")
            .and_then(|s| s.rsplit_once(" ("))
            .ok_or_else(incompatible_pool_policy)?
            .1;
        let index = |name| {
            columns
                .split(',')
                .position(|c| c.trim().trim_matches('"') == name)
        };
        let tier = index("service_tier_policy");
        let scope = index("provider_scope");
        loop {
            let row = lines
                .next_line()
                .await?
                .ok_or_else(incompatible_pool_policy)?;
            if row == r"\." {
                break;
            }
            if let Some(tier) = tier {
                let field = |i| row.split('\t').nth(i).unwrap_or_default();
                if !valid_stored_service_tier_policy(
                    scope.map(field).unwrap_or_default(),
                    field(tier),
                ) {
                    return Err(incompatible_pool_policy());
                }
            }
        }
    }
    Ok(())
}

async fn insert_restore_rows(
    tx: &tokio_postgres::Transaction<'_>,
    table: &str,
    cols: &[String],
    rows: &[Value],
    deferred_jump: &mut Vec<(Value, Value)>,
    live: &std::collections::HashMap<String, Vec<(String, String)>>,
) -> Result<()> {
    let Some(live_cols) = live.get(table) else {
        return Ok(());
    };
    let type_of = |c: &str| {
        live_cols
            .iter()
            .find(|(n, _)| n == c)
            .map(|(_, t)| t.as_str())
    };
    let active: Vec<&String> = cols.iter().filter(|c| type_of(c).is_some()).collect();
    if rows.is_empty() || active.is_empty() {
        return Ok(());
    }
    if table == "scheduler_pools" && active.iter().any(|c| c.as_str() == "service_tier_policy") {
        let has_scope = active.iter().any(|c| c.as_str() == "provider_scope");
        for row in rows {
            let scope = row
                .get("provider_scope")
                .and_then(Value::as_str)
                .filter(|_| has_scope);
            let policy = row.get("service_tier_policy").and_then(Value::as_str);
            if !valid_stored_service_tier_policy(
                scope.unwrap_or_default(),
                policy.unwrap_or_default(),
            ) {
                return Err(incompatible_pool_policy());
            }
        }
    }
    let batch = (30_000 / active.len().max(1)).clamp(1, 200);
    let is_cluster = table == "cluster_nodes"
        && active.iter().any(|c| *c == "jump_node_id")
        && active.iter().any(|c| *c == "id");
    let col_list = active
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    for chunk in rows.chunks(batch) {
        let mut params: Vec<Option<String>> = Vec::new();
        let mut tuples: Vec<String> = Vec::new();
        let mut idx = 1;
        for row in chunk {
            if is_cluster {
                if let Some(j) = row.get("jump_node_id").filter(|v| !v.is_null()) {
                    deferred_jump.push((j.clone(), row.get("id").cloned().unwrap_or(Value::Null)));
                }
            }
            let mut ph = Vec::new();
            for c in &active {
                let ty = type_of(c).unwrap_or("text");
                ph.push(format!("${idx}::text::{}", cast_name(ty)));
                idx += 1;
                let raw = if is_cluster && c.as_str() == "jump_node_id" {
                    Value::Null
                } else {
                    row.get(c.as_str()).cloned().unwrap_or(Value::Null)
                };
                params.push(restore_param(&raw, ty));
            }
            tuples.push(format!("({})", ph.join(", ")));
        }
        let sql = format!(
            "INSERT INTO \"{table}\" ({col_list}) VALUES {} ON CONFLICT DO NOTHING",
            tuples.join(", ")
        );
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        tx.execute(sql.as_str(), &refs).await?;
    }
    Ok(())
}

/// Cast text-bound restore params to the column's exact `format_type` in PG.
fn cast_name(data_type: &str) -> &str {
    data_type
}

pub async fn restore_pg_logical_ndjson_gz(store: &Store, db_file: &Path) -> Result<()> {
    use std::collections::HashMap;
    let mut c = store.db().heavy().await?;
    let tx = c.transaction().await?;
    tx.batch_execute("SET LOCAL lock_timeout = '30s'; SET LOCAL synchronous_commit = off; SET LOCAL statement_timeout = 0")
        .await?;
    // Unresolved request holds are restored as they were, not admitted again (migration 067).
    tx.batch_execute("SET LOCAL vm2api.restore = 'on'").await?;
    let live_tables: Vec<String> = tx
        .query(TABLES_SQL, &[])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|t| ident_ok(t))
        .collect();
    let live_set: std::collections::HashSet<&str> =
        live_tables.iter().map(String::as_str).collect();
    let mut live_cols: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for r in tx
        .query(
            "SELECT c.table_name::text, c.column_name::text, c.data_type::text,
             format_type(a.atttypid, a.atttypmod)
      FROM information_schema.columns c
      JOIN pg_catalog.pg_attribute a
        ON a.attrelid = format('%I.%I', c.table_schema, c.table_name)::regclass
       AND a.attname = c.column_name
      WHERE c.table_schema = current_schema()
        AND c.table_name <> 'schema_migrations'
      ORDER BY c.table_name, c.ordinal_position",
            &[],
        )
        .await?
    {
        let (t, col, dt, ft): (String, String, String, String) =
            (r.get(0), r.get(1), r.get(2), r.get(3));
        let dt = match dt.as_str() {
            "json" | "jsonb" | "bytea" => dt,
            _ => ft,
        };
        if !live_set.contains(t.as_str()) || !ident_ok(&col) {
            continue;
        }
        live_cols.entry(t).or_default().push((col, dt));
    }
    if !live_tables.is_empty() {
        tx.batch_execute(&format!(
            "TRUNCATE TABLE {} RESTART IDENTITY CASCADE",
            live_tables
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .await?;
    }
    let file = tokio::fs::File::open(db_file).await?;
    let dec = async_gunzip(file);
    let mut lines = tokio::io::BufReader::new(dec).lines();
    let mut table_cols: HashMap<String, Vec<String>> = HashMap::new();
    let mut table_rows: Vec<(String, Vec<Value>)> = Vec::new();
    let mut deferred: Vec<(Value, Value)> = Vec::new();
    let mut streaming = false;
    while let Some(line) = lines.next_line().await? {
        if line.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(&line)
            .map_err(|e| BackupError::plain(format!("invalid snapshot line: {e}")))?;
        match rec.get("type").and_then(Value::as_str) {
            Some("meta")
                if rec.get("fk_ordered") == Some(&Value::Bool(true))
                    && rec.get("tables").is_some_and(Value::is_array) =>
            {
                streaming = true;
            }
            Some("table") => {
                let Some(name) = rec
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| ident_ok(n))
                else {
                    continue;
                };
                let cols: Vec<String> = rec
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                table_cols.insert(name.to_owned(), cols);
                if !streaming && !table_rows.iter().any(|(t, _)| t == name) {
                    table_rows.push((name.to_owned(), Vec::new()));
                }
            }
            Some("rows") => {
                let Some(rows) = rec
                    .get("rows")
                    .and_then(Value::as_array)
                    .filter(|r| !r.is_empty())
                else {
                    continue;
                };
                let table = rec.get("table").and_then(Value::as_str).unwrap_or("");
                if table == "schema_migrations" || !live_set.contains(table) {
                    continue;
                }
                if streaming {
                    let cols = table_cols.get(table).cloned().unwrap_or_default();
                    insert_restore_rows(&tx, table, &cols, rows, &mut deferred, &live_cols).await?;
                } else {
                    match table_rows.iter_mut().find(|(t, _)| t == table) {
                        Some((_, list)) => list.extend(rows.iter().cloned()),
                        None => table_rows.push((table.to_owned(), rows.clone())),
                    }
                }
            }
            _ => {}
        }
    }
    if !streaming {
        let tables: Vec<String> = table_cols
            .keys()
            .filter(|t| t.as_str() != "schema_migrations" && live_set.contains(t.as_str()))
            .cloned()
            .collect();
        let mut tables = tables;
        tables.sort();
        let ordered = order_tables_by_fk(tx.client(), &tables).await?;
        for t in ordered {
            let rows = table_rows
                .iter()
                .find(|(n, _)| *n == t)
                .map(|(_, r)| r.clone())
                .unwrap_or_default();
            let cols = table_cols.get(&t).cloned().unwrap_or_default();
            insert_restore_rows(&tx, &t, &cols, &rows, &mut deferred, &live_cols).await?;
        }
    }
    if live_set.contains("cluster_nodes") {
        for (jump, id) in &deferred {
            let j = restore_param(jump, "text");
            let i = restore_param(id, "text");
            tx.execute(
                "UPDATE \"cluster_nodes\" SET \"jump_node_id\" = $1::text WHERE \"id\"::text = $2::text",
                &[&j, &i],
            )
            .await?;
        }
    }
    let seqs = tx
        .query(
            "SELECT
        table_name::text,
        column_name::text,
        pg_get_serial_sequence(format('%I.%I', table_schema, table_name), column_name) AS seq_name
      FROM information_schema.columns
      WHERE table_schema = current_schema()
        AND column_default LIKE 'nextval(%'",
            &[],
        )
        .await?;
    for r in seqs {
        let (t, col, seq): (String, String, Option<String>) = (r.get(0), r.get(1), r.get(2));
        let Some(seq) = seq else { continue };
        if !ident_ok(&t) || !ident_ok(&col) {
            continue;
        }
        let row = tx
            .query_one(
                &format!(
                    "SELECT MAX(\"{col}\")::text AS max_id, COUNT(*)::bigint AS cnt FROM \"{t}\""
                ),
                &[],
            )
            .await?;
        let max: Option<String> = row.get(0);
        let cnt: i64 = row.get(1);
        if cnt > 0 {
            let n = max
                .and_then(|m| m.parse::<f64>().ok())
                .unwrap_or(1.0)
                .max(1.0) as i64;
            tx.execute(
                "SELECT setval($1::text::regclass, $2::bigint, true)",
                &[&seq, &n],
            )
            .await?;
        } else {
            tx.execute("SELECT setval($1::text::regclass, 1, false)", &[&seq])
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn async_gunzip(file: tokio::fs::File) -> impl tokio::io::AsyncRead + Unpin {
    let (mut w, r) = tokio::io::duplex(1 << 20);
    let std_file = file.try_into_std();
    tokio::task::spawn_blocking(move || {
        let Ok(f) = std_file else { return };
        let mut dec = flate2::read::MultiGzDecoder::new(std::io::BufReader::new(f));
        let rt = tokio::runtime::Handle::current();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = match std::io::Read::read(&mut dec, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if rt.block_on(w.write_all(&buf[..n])).is_err() {
                break;
            }
        }
        let _ = rt.block_on(w.shutdown());
    });
    r
}

#[tokio::test]
async fn service_tier_policy_checks_custom_dump_before_restore() {
    let header =
        "COPY public.scheduler_pools (name, service_tier_policy, provider_scope) FROM stdin;\n";
    for (row, valid) in [
        ("a\\tb\tforce_fast\topenai", true),
        ("b\tfollow_client\tmixed", true),
        ("b\tforce_standard\tgoogle", false),
        ("b\tinvalid\topenai", false),
    ] {
        let copy = format!("{header}{row}\n\\.\n");
        assert_eq!(check_pool_copy(copy.as_bytes()).await.is_ok(), valid);
    }
    let old = "COPY public.scheduler_pools (name) FROM stdin;\np\n\\.\n";
    check_pool_copy(old.as_bytes()).await.unwrap();
    assert!(check_pool_copy(header.as_bytes()).await.is_err());
}

#[tokio::test]
async fn service_tier_policy_rejects_invalid_pool_writes_and_rolls_back_restore() {
    let Some(url) = gateway_store::test_pg_url() else {
        return;
    };
    let schema = format!(
        "pool_tier_{}",
        std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
    );
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
    let pool = gateway_store::build_pg_pool(&url, 4).unwrap();
    let db = pool.get().await.unwrap();
    db.batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    vm2_store::migrations::apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(url),
            ..Default::default()
        },
        &vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let store = Store::new(
        vm2_store::pool::Db::from_pool(pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let repo = store.scheduler_pools();
    let mut row = json!({"id":"p", "name":"P", "provider_scope":"openai", "service_tier_policy":["force_fast"]});
    let err = repo.insert(row.as_object().unwrap()).await.err().unwrap();
    assert_eq!(err.code(), Some("invalid_service_tier_policy"));
    row["service_tier_policy"] = json!("force_fast");
    repo.insert(row.as_object().unwrap())
        .await
        .unwrap()
        .publish(store.cache().as_ref());
    let patch = json!({"service_tier_policy":"invalid"});
    let err = repo
        .update("p", patch.as_object().unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some("invalid_service_tier_policy"));
    db.execute(
        "UPDATE scheduler_pools SET service_tier_policy='invalid' WHERE id='p'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        repo.get("p").await.unwrap().unwrap().service_tier_policy,
        "follow_client"
    );
    let path = std::env::temp_dir().join(format!("{schema}.pg.ndjson.gz"));
    dump_pg_logical_ndjson_gz(&store, &path, 0).await.unwrap();
    db.execute(
        "UPDATE scheduler_pools SET service_tier_policy='force_standard' WHERE id='p'",
        &[],
    )
    .await
    .unwrap();
    let result = restore_pg_logical_ndjson_gz(&store, &path).await;
    std::fs::remove_file(path).unwrap();
    let current = repo.get("p").await.unwrap().unwrap();
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    assert_eq!(
        result.unwrap_err().code.as_deref(),
        Some("backup_incompatible")
    );
    assert_eq!(current.service_tier_policy, "force_standard");
}
