//! The single writer of refreshed credentials.
//!
//! Ports transport/go-worker-client.mjs `ensureWorkerCredential` (:2752) and `repairLocalCredentialLink`
//! (:2730), oauth-credentials.mjs `withCredentialRefreshLock` (:208, singleflight + 10 s negative cache),
//! transport/slot-oauth.mjs `runSlotOauth`'s pre-refresh (:347-374), and server.mjs
//! `refreshWorkerCredentialForVm` (:1408).
//!
//! A refresh token is single-use: two parties refreshing the same grant revokes it. Gates, outermost first —
//! none may be skipped:
//! 1. only the leader runs the background monitor ([`crate::monitor`]);
//! 2. per-slot serializer in this process ([`SlotSerial`]; the slot actor can provide it);
//! 3. cross-process host lock `<project>/data/run/oauth-refresh/<slot>.lock` (flock): a second vm2d (blue/green
//!    overlap) waits here and then sees the rotated token;
//! 4. optional PG advisory lock ([`OauthStore::try_refresh_advisory_lock`]);
//! 5. re-read the credential and skip rotation if another caller already refreshed it;
//! 6. the in-process executor takes `credentials.json.lock` and keeps the Go-compatible
//!    `.refresh-attempt` journal. An unresolved earlier send is never repeated.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::credfile::{self, AdoptOfficial};
use crate::journal::{self, JournalState};
use crate::js::{self, truthy};
use crate::lifecycle::{LifecycleSink, TrackerCall};
use crate::mode;
use crate::revocation::{self, DeadSlotReapConfig, REFRESH_SKEW_MS};
use crate::serial::{KeyedSerializer, SlotSerial};
use crate::store::{NoStore, OauthStore};
use crate::worker::{EgressView, WorkerCall, WorkerExecutor, WorkerOp, WorkerTarget};

/// `Date.now()` source.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub const DEFAULT_NEGATIVE_CACHE_MS: u64 = 10_000;
pub const HOST_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_POLL: Duration = Duration::from_millis(25);
const PENDING_PUBLISH_FILE: &str = ".oauth-publish-pending";
const MIN_WORKER_TIMEOUT_MS: u64 = 10_000;

/// One slot as the refresh path needs it.
#[derive(Debug, Clone)]
pub struct SlotRef {
    pub vm_id: String,
    /// `<project>/vms/<id>/cli-home`.
    pub home_dir: PathBuf,
    pub egress: EgressView,
}

impl SlotRef {
    fn target(&self) -> WorkerTarget {
        WorkerTarget {
            vm_id: self.vm_id.clone(),
            home_dir: Some(self.home_dir.clone()),
            egress: self.egress.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnsureOptions {
    pub force: bool,
    /// Due window: 5 min for on-demand callers, 15 min for the monitor.
    pub skew_ms: f64,
    pub timeout_ms: Option<u64>,
    pub bypass_negative_cache: bool,
}

impl Default for EnsureOptions {
    fn default() -> Self {
        Self {
            force: false,
            skew_ms: REFRESH_SKEW_MS,
            timeout_ms: None,
            bypass_negative_cache: false,
        }
    }
}

/// `ensureWorkerCredential` result: `mapped` is Node's object; `raw` the worker answer when one ran.
#[derive(Debug, Clone)]
pub struct EnsureOutcome {
    pub mapped: Value,
    pub raw: Option<Value>,
    /// The guarded refresh executor ran for this call.
    pub spawned: bool,
}

impl EnsureOutcome {
    fn local(mapped: Value) -> Self {
        Self {
            mapped,
            raw: None,
            spawned: false,
        }
    }
    pub fn ok(&self) -> bool {
        truthy(self.mapped.get("ok"))
    }
}

/// A vm.json transform (`#[async_trait]` would otherwise pin the closure's argument lifetime).
pub type VmUpdate = Box<dyn for<'a> FnOnce(&'a mut Value) + Send>;

/// vm.json transforms go to the slot actor (the only vm.json writer).
#[async_trait::async_trait]
pub trait SlotRecordWriter: Send + Sync {
    async fn update_vm(&self, vm_id: &str, f: VmUpdate) -> Result<(), String>;
}

pub struct NoRecordWriter;

#[async_trait::async_trait]
impl SlotRecordWriter for NoRecordWriter {
    async fn update_vm(&self, _vm_id: &str, _f: VmUpdate) -> Result<(), String> {
        Ok(())
    }
}

/// Error code of a guarded import refused because the disk credential is newer (SAFEFIX M3).
pub const CREDENTIAL_NEWER_ON_DISK: &str = "credential_newer_on_disk";

/// Exclusive `flock` on a lock file, released on drop.
pub struct FileLock {
    _file: fs::File,
}

impl FileLock {
    /// Poll `LOCK_EX | LOCK_NB` every 25 ms until `timeout` (Go `Store.WithLock` style; never blocks a thread).
    pub async fn acquire(path: &Path, timeout: Duration) -> std::io::Result<Option<Self>> {
        if let Some(dir) = path.parent() {
            let mut b = fs::DirBuilder::new();
            b.recursive(true).mode(0o700);
            b.create(dir)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: valid fd owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(err);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    }
}

/// Go's `credentials.json.lock` (worker/internal/credential/store.go `Store.LockPath`).
pub(crate) fn go_lock_path(cred_file: &Path) -> PathBuf {
    let mut p = cred_file.as_os_str().to_os_string();
    p.push(credfile::LOCK_SUFFIX);
    PathBuf::from(p)
}

fn safe_name(vm_id: &str) -> String {
    let ok = !vm_id.is_empty()
        && vm_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && vm_id != "."
        && vm_id != "..";
    if ok {
        vm_id.to_string()
    } else {
        format!("x-{}", journal::token_digest(vm_id))
    }
}

struct NegativeEntry {
    mapped: Value,
    expires_at: Instant,
    /// Digest of the refresh token on disk when cached; a new token invalidates the entry.
    stamp: String,
}

type NegativeMap = Arc<Mutex<HashMap<String, NegativeEntry>>>;
type PendingPublishMap = Arc<Mutex<HashMap<String, String>>>;
/// In-process registry mapping `rt_digest -> (vm_id, home_dir)` so two distinct active slots
/// never race to refresh the exact same single-use refresh token (preventing self-inflicted
/// `invalid_grant` revocation). Storing `home_dir` lets `claim_rt_owner` revalidate on disk so
/// deleted, stopped/wiped, or migrated slots never leave a stale blocking entry behind.
type ActiveRtOwnersMap = Arc<Mutex<HashMap<String, (String, PathBuf)>>>;

pub const OAUTH_DUPLICATE_REFRESH_TOKEN: &str = "oauth_duplicate_refresh_token";

fn claim_rt_owner(
    map: &ActiveRtOwnersMap,
    rt_digest: &str,
    vm_id: &str,
    home_dir: &Path,
) -> Result<(), String> {
    if rt_digest.is_empty() {
        return Ok(());
    }
    let existing_owner = {
        let guard = map.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .get(rt_digest)
            .filter(|(owner_id, _)| owner_id != vm_id)
            .cloned()
    };
    if let Some((owner_id, owner_home)) = existing_owner {
        // Revalidate on disk outside the mutex: if the prior slot was deleted, wiped, or rotated
        // to a different token, evict the stale mapping instead of blocking the new slot.
        let still_holds_same_rt = credfile::read_worker_credential_file(&owner_home)
            .map(|c| rt_of(&c))
            .filter(|rt| !rt.is_empty())
            .is_some_and(|rt| journal::token_digest(&rt) == rt_digest);
        if still_holds_same_rt {
            return Err(owner_id);
        }
        let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .get(rt_digest)
            .is_some_and(|(cur_id, _)| cur_id == &owner_id)
        {
            guard.remove(rt_digest);
        }
    }
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((owner_id, _)) = guard.get(rt_digest)
        && owner_id != vm_id
    {
        return Err(owner_id.clone());
    }
    // Reclaim any prior digest registered exclusively to this slot before recording the new one.
    guard.retain(|k, (v, _)| v != vm_id || k == rt_digest);
    guard.insert(
        rt_digest.to_owned(),
        (vm_id.to_owned(), home_dir.to_path_buf()),
    );
    Ok(())
}

fn record_rt_owner(map: &ActiveRtOwnersMap, rt_digest: &str, vm_id: &str, home_dir: &Path) {
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    guard.retain(|_, (v, _)| v != vm_id);
    if !rt_digest.is_empty() {
        guard.insert(
            rt_digest.to_owned(),
            (vm_id.to_owned(), home_dir.to_path_buf()),
        );
    }
}

fn pending_publish_path(home_dir: &Path) -> PathBuf {
    home_dir.join(".claude").join(PENDING_PUBLISH_FILE)
}

/// Digest identifying the exact credential currently sealed on disk (access + refresh tokens),
/// so pending-publish markers distinguish a newly rotated/imported token from an older one.
fn cred_publish_digest(cred: &Value) -> String {
    let at = js::str_or_empty(cred.get("access_token"));
    let rt = rt_of(cred);
    journal::token_digest(&format!("{at}:{rt}"))
}

fn read_pending_publish_marker(home_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(pending_publish_path(home_dir)).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn mark_pending_publish(map: &PendingPublishMap, slot: &SlotRef, digest: &str) {
    if digest.is_empty() {
        return;
    }
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(slot.vm_id.clone(), digest.to_string());
    let path = pending_publish_path(&slot.home_dir);
    if let Some(dir) = path.parent() {
        let mut b = fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        let _ = b.create(dir);
    }
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    if let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
    {
        if f.write_all(format!("{digest}\n").as_bytes()).is_ok() {
            let _ = f.sync_all();
            drop(f);
            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn clear_pending_publish(map: &PendingPublishMap, slot: &SlotRef) {
    map.lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&slot.vm_id);
    let _ = fs::remove_file(pending_publish_path(&slot.home_dir));
}

fn pending_publish_active(map: &PendingPublishMap, slot: &SlotRef, live: &Value) -> bool {
    let recorded = {
        let g = map.lock().unwrap_or_else(|p| p.into_inner());
        g.get(&slot.vm_id).cloned()
    }
    .or_else(|| read_pending_publish_marker(&slot.home_dir));
    let Some(recorded) = recorded else {
        return false;
    };
    let live_digest = cred_publish_digest(live);
    if recorded == live_digest {
        true
    } else {
        // Credential on disk changed (e.g. re-authorized or rotated externally): drop stale marker.
        clear_pending_publish(map, slot);
        false
    }
}

fn negative_hit(map: &NegativeMap, key: &str, stamp: &str) -> Option<Value> {
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    let entry = map.get(key)?;
    if entry.expires_at > Instant::now() && entry.stamp == stamp {
        let mut v = entry.mapped.clone();
        if let Some(m) = v.as_object_mut() {
            m.insert("negative_cached".into(), json!(true));
        }
        return Some(v);
    }
    map.remove(key);
    None
}

fn remember(map: &NegativeMap, cache_ms: u64, key: &str, outcome: &EnsureOutcome, stamp: String) {
    let mut map = map.lock().unwrap_or_else(|p| p.into_inner());
    if outcome.ok() {
        map.remove(key);
    } else if cache_ms > 0 {
        if map.len() >= 1024 {
            let now = Instant::now();
            map.retain(|_, e| e.expires_at > now);
        }
        map.insert(
            key.to_string(),
            NegativeEntry {
                mapped: outcome.mapped.clone(),
                expires_at: Instant::now() + Duration::from_millis(cache_ms),
                stamp,
            },
        );
    }
}

/// The refresh single writer. One per vm2d process; cheap to share (`Arc`).
pub struct RefreshCoordinator {
    pub executor: Arc<WorkerExecutor>,
    serial: Arc<dyn SlotSerial>,
    host_lock_dir: PathBuf,
    store: Arc<dyn OauthStore>,
    negative: NegativeMap,
    /// Slots whose rotated credential was sealed on disk but failed to publish to the slot/guest:
    /// maps `vm_id -> cred_publish_digest` (mirrored durably in `<home>/.claude/.oauth-publish-pending`).
    pending_publish: PendingPublishMap,
    /// Cross-slot in-process ownership map (`rt_digest -> vm_id`) to block duplicate single-use RT refreshes.
    active_rt_owners: ActiveRtOwnersMap,
    /// Slots whose journal named the current token at startup: digest of that token.
    suspended: Mutex<HashMap<String, String>>,
    pub negative_cache_ms: u64,
    pub host_lock_timeout: Duration,
    spawned: Arc<AtomicU64>,
    /// `Date.now()` of the credential summaries and due checks (wall clock unless a test injects one).
    pub clock: Clock,
}

fn rt_of(cred: &Value) -> String {
    js::str_or_empty(cred.get("refresh_token"))
}

fn failure_mapped(status: i64, code: &str, message: &str) -> Value {
    json!({ "ok": false, "status": status, "refreshed": false, "error": { "code": code, "message": message } })
}

/// A lock we could not take is a local condition, never a verdict on the grant: the message says
/// "temporarily", which `classifyCredentialRefresh` reads as retryable, and nothing is written to vm.json.
fn lock_busy(key: &str) -> EnsureOutcome {
    EnsureOutcome::local(failure_mapped(
        0,
        "oauth_refresh_lock_busy",
        &format!("OAuth refresh lock busy for {key} (temporarily held by another refresh)"),
    ))
}

fn already_fresh(cred: &Value, now_ms: i64) -> EnsureOutcome {
    EnsureOutcome::local(json!({
        "ok": true,
        "status": 200,
        "refreshed": false,
        "refresh_class": "already_fresh",
        "credential": revocation::credential_summary(cred, now_ms as f64),
    }))
}

fn relink(home: &Path) -> credfile::LinkResult {
    credfile::ensure_official_credential_link(
        home,
        credfile::slot_uid_gid_from_home_dir(home),
        false,
        AdoptOfficial::No,
    )
}

/// What the detached refresh task owns (so a dropped caller never kills a refresh in flight).
#[derive(Clone)]
struct LockedCtx {
    executor: Arc<WorkerExecutor>,
    serial: Arc<dyn SlotSerial>,
    store: Arc<dyn OauthStore>,
    negative: NegativeMap,
    pending_publish: PendingPublishMap,
    active_rt_owners: ActiveRtOwnersMap,
    negative_cache_ms: u64,
    host_lock: PathBuf,
    host_lock_timeout: Duration,
    spawned: Arc<AtomicU64>,
    clock: Clock,
}

impl LockedCtx {
    /// Bound exchange timeout so `worker_elapsed + publish_budget` strictly fits inside
    /// `host_lock_timeout` with [`crate::worker::REFRESH_LOCK_SAFETY_MARGIN`] headroom.
    fn bounded_worker_timeout_ms(&self, requested: Option<u64>) -> Option<u64> {
        let reserved = self
            .executor
            .publish_budget
            .saturating_add(crate::worker::REFRESH_LOCK_SAFETY_MARGIN);
        let max_worker_ms = self
            .host_lock_timeout
            .saturating_sub(reserved)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
            .max(MIN_WORKER_TIMEOUT_MS);
        let req = requested
            .filter(|t| *t > 0)
            .unwrap_or(crate::worker::DEFAULT_TIMEOUT_MS);
        Some(req.min(max_worker_ms))
    }

    /// Remaining publish budget inside the current lock window.
    fn remaining_publish_budget(&self, lock_acquired_at: Instant) -> Duration {
        let hard_deadline = self
            .host_lock_timeout
            .saturating_sub(crate::worker::REFRESH_LOCK_SAFETY_MARGIN);
        let remaining = hard_deadline.saturating_sub(lock_acquired_at.elapsed());
        self.executor
            .publish_budget
            .min(remaining.max(Duration::from_secs(2)))
    }

    async fn run(
        self,
        slot: SlotRef,
        opts: EnsureOptions,
        snapshot: Value,
        snapshot_rt: String,
    ) -> EnsureOutcome {
        let key = slot.vm_id.clone();
        // Gate 2: one credential operation per slot in this process.
        let _turn = self.serial.acquire(&key).await;
        // Gate 3: one per slot across vm2d processes.
        let host_lock = match FileLock::acquire(&self.host_lock, self.host_lock_timeout).await {
            Ok(Some(l)) => l,
            Ok(None) => return lock_busy(&key),
            Err(e) => {
                return EnsureOutcome::local(failure_mapped(
                    0,
                    "oauth_refresh_lock_failed",
                    &format!("host refresh lock unavailable (temporarily): {e}"),
                ));
            }
        };
        let lock_acquired_at = Instant::now();
        // Gate 4: PG advisory lock (the other vm2d colour).
        let advisory = match self.store.try_refresh_advisory_lock(&key).await {
            Ok(Some(g)) => g,
            Ok(None) => return lock_busy(&key),
            Err(e) => {
                return EnsureOutcome::local(failure_mapped(
                    0,
                    "oauth_refresh_lock_failed",
                    &format!("advisory refresh lock unavailable (temporarily): {e}"),
                ));
            }
        };
        let outcome = self
            .locked(&slot, &opts, &snapshot, &snapshot_rt, lock_acquired_at)
            .await;
        drop(advisory);
        drop(host_lock);
        let stamp = credfile::read_worker_credential_file(&slot.home_dir)
            .map(|c| rt_of(&c))
            .unwrap_or_default();
        let publish_only_err = outcome
            .raw
            .as_ref()
            .is_some_and(|r| truthy(r.get("publish_failed")))
            || js::str_or_empty(js::get(outcome.mapped.get("error"), "code"))
                == "credential_sync_failed";
        if (outcome.spawned || outcome.ok()) && !publish_only_err {
            remember(
                &self.negative,
                self.negative_cache_ms,
                &key,
                &outcome,
                journal::token_digest(&stamp),
            );
        }
        if outcome.ok() && truthy(outcome.mapped.get("refreshed")) {
            self.refresh_subscription(&slot, &outcome, &snapshot).await;
        }
        outcome
    }

    // The grant is already sealed and published. Profile failures must never turn a successful
    // rotation into a retry, and this read cannot recursively refresh the same slot.
    async fn refresh_subscription(
        &self,
        slot: &SlotRef,
        outcome: &EnsureOutcome,
        snapshot: &Value,
    ) {
        let observed_at = (self.clock)();
        let body = outcome
            .raw
            .as_ref()
            .and_then(|r| r.get("body"))
            .unwrap_or(&Value::Null);
        let embedded = body
            .get("subscription_profile")
            .or_else(|| body.get("profile"))
            .unwrap_or(body);
        let mut profile =
            crate::usage_probe::oauth_subscription_from_profile(embedded, observed_at);
        if profile["subscription_type"].is_null() {
            let res = self
                .executor
                .run_read_only(
                    &slot.target(),
                    WorkerOp::Profile,
                    &WorkerCall {
                        timeout_ms: Some(5_000),
                        ..Default::default()
                    },
                )
                .await;
            if !truthy(res.get("ok")) {
                // Keep the previous verified subscription until the next periodic profile read.
                return;
            }
            profile =
                crate::usage_probe::oauth_subscription_from_profile(&res["body"], observed_at);
        } else {
            // Some refresh responses carry only the plan, without repeating the grant identity.
            for field in ["account_uuid", "org_uuid"] {
                if profile[field].is_null() {
                    profile[field] = snapshot[field].clone();
                }
            }
        }
        if !profile["subscription_type"].is_null() {
            self.executor
                .publisher
                .publish_subscription(&slot.vm_id, &profile);
        }
    }

    async fn retry_pending_publish_locked(
        &self,
        slot: &SlotRef,
        live: &Value,
        lock_acquired_at: Instant,
    ) -> EnsureOutcome {
        let budget = self.remaining_publish_budget(lock_acquired_at);
        match self
            .executor
            .publish_sealed(&slot.vm_id, &slot.home_dir, Some(budget))
            .await
        {
            Ok(()) => {
                clear_pending_publish(&self.pending_publish, slot);
                let mut out = already_fresh(live, (self.clock)());
                if let Some(m) = out.mapped.as_object_mut() {
                    m.insert("publish_repaired".into(), json!(true));
                }
                out
            }
            Err(e) => {
                mark_pending_publish(&self.pending_publish, slot, &cred_publish_digest(live));
                let mut mapped =
                    failure_mapped(0, "credential_sync_failed", &js::slice_utf16(&e, 300));
                let class = revocation::classify_credential_refresh(&mapped);
                if let Some(m) = mapped.as_object_mut() {
                    m.insert("refresh_class".into(), json!(class));
                }
                EnsureOutcome::local(mapped)
            }
        }
    }

    async fn locked(
        &self,
        slot: &SlotRef,
        opts: &EnsureOptions,
        snapshot: &Value,
        snapshot_rt: &str,
        lock_acquired_at: Instant,
    ) -> EnsureOutcome {
        relink(&slot.home_dir);
        let live = credfile::read_worker_credential_file(&slot.home_dir)
            .unwrap_or_else(|| snapshot.clone());
        let live_rt = rt_of(&live);
        let pending = pending_publish_active(&self.pending_publish, slot, &live);
        // Gate 5: someone rotated it while we queued.
        if !snapshot_rt.is_empty() && !live_rt.is_empty() && snapshot_rt != live_rt {
            if pending {
                return self
                    .retry_pending_publish_locked(slot, &live, lock_acquired_at)
                    .await;
            }
            return already_fresh(&live, (self.clock)());
        }
        let now = (self.clock)() as f64;
        let mode_raw = js::str_or_empty(js::or(&[live.get("type"), live.get("mode")]));
        if !opts.force
            && !revocation::needs_refresh(live.get("expires_at"), now, opts.skew_ms)
            && !mode::is_api_key_mode(&mode_raw)
        {
            if pending {
                return self
                    .retry_pending_publish_locked(slot, &live, lock_acquired_at)
                    .await;
            }
            return already_fresh(&live, now as i64);
        }
        // A failure recorded while we queued (same token) is the answer for us too.
        if !opts.bypass_negative_cache
            && let Some(hit) = negative_hit(
                &self.negative,
                &slot.vm_id,
                &journal::token_digest(&live_rt),
            )
        {
            return EnsureOutcome::local(hit);
        }
        // Cross-slot duplicate refresh_token guard: if another slot in this gateway already owns
        // the exact same refresh_token digest, refuse BEFORE hitting platform.claude.com so we
        // never burn a single-use grant in an intra-process dual-refresh race.
        let live_rt_digest = journal::token_digest(&live_rt);
        if let Err(other_vm_id) = claim_rt_owner(
            &self.active_rt_owners,
            &live_rt_digest,
            &slot.vm_id,
            &slot.home_dir,
        ) {
            tracing::warn!(
                vm_id = %slot.vm_id,
                conflict_slot_id = %other_vm_id,
                "refusing OAuth refresh: refresh_token digest already owned by another active slot"
            );
            let mut mapped = failure_mapped(
                409,
                OAUTH_DUPLICATE_REFRESH_TOKEN,
                &format!(
                    "OAuth refresh temporarily refused: refresh_token collides with active slot {other_vm_id}"
                ),
            );
            if let Some(m) = mapped.as_object_mut() {
                m.insert("conflict_slot_id".into(), json!(other_vm_id));
                m.insert("refresh_class".into(), json!("retryable"));
            }
            return EnsureOutcome::local(mapped);
        }
        // Gate 6: journal-guarded exchange. The executor only refreshes inside its own 5-minute window,
        // so an early (monitor) refresh has to force it. Timeout is capped inside the 60 s host lock.
        self.spawned.fetch_add(1, Ordering::SeqCst);
        let force = opts.force || opts.skew_ms > REFRESH_SKEW_MS;
        let worker_timeout_ms = self.bounded_worker_timeout_ms(opts.timeout_ms);
        let result = self
            .executor
            .run_refresh_guarded(&slot.target(), force, worker_timeout_ms)
            .await;
        let body = result.get("body").cloned().unwrap_or_else(|| json!({}));
        let ok = truthy(result.get("ok"));
        if ok {
            clear_pending_publish(&self.pending_publish, slot);
            if let Some(rotated) = credfile::read_worker_credential_file(&slot.home_dir) {
                let next_rt = rt_of(&rotated);
                if !next_rt.is_empty() {
                    record_rt_owner(
                        &self.active_rt_owners,
                        &journal::token_digest(&next_rt),
                        &slot.vm_id,
                        &slot.home_dir,
                    );
                }
            }
        } else if truthy(result.get("publish_failed")) {
            let sealed_cred = credfile::read_worker_credential_file(&slot.home_dir)
                .unwrap_or_else(|| live.clone());
            mark_pending_publish(
                &self.pending_publish,
                slot,
                &cred_publish_digest(&sealed_cred),
            );
        }
        let mut mapped = serde_json::Map::new();
        mapped.insert("ok".into(), json!(ok));
        mapped.insert(
            "status".into(),
            js::or(&[result.get("status"), Some(&json!(0))])
                .cloned()
                .unwrap_or(json!(0)),
        );
        mapped.insert("refreshed".into(), json!(truthy(body.get("refreshed"))));
        if ok {
            mapped.insert(
                "refresh_class".into(),
                json!(if truthy(body.get("refreshed")) {
                    "rotated"
                } else {
                    "already_fresh"
                }),
            );
            let mut merged =
                credfile::read_worker_credential_file(&slot.home_dir).unwrap_or_else(|| json!({}));
            if let (Some(m), Some(b)) = (merged.as_object_mut(), body.as_object()) {
                for (k, v) in b {
                    m.insert(k.clone(), v.clone());
                }
            }
            mapped.insert(
                "credential".into(),
                revocation::credential_summary(&merged, (self.clock)() as f64),
            );
        } else if body.get("grant_rejected") == Some(&Value::Bool(true)) {
            mapped.insert("grant_rejected".into(), Value::Bool(true));
            if let Some(up_err) = body
                .get("upstream_error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                mapped.insert("upstream_error".into(), json!(up_err));
            }
            if let Some(src) = live
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("go-slot-worker"))
            {
                mapped.insert("credential_source".into(), json!(src));
            }
            mapped.insert(
                "error".into(),
                json!({"code": "oauth_revoked", "message": "OAuth refresh grant was rejected"}),
            );
        } else if let Some(e) = body.get("error") {
            mapped.insert("error".into(), e.clone());
        }
        if let Some(g) = result.get("attempt_guard") {
            mapped.insert("attempt_guard".into(), g.clone());
        }
        let mut mapped = Value::Object(mapped);
        if !ok {
            let class = revocation::classify_credential_refresh(&mapped);
            if let Some(m) = mapped.as_object_mut() {
                m.insert("refresh_class".into(), json!(class));
            }
        }
        EnsureOutcome {
            mapped,
            raw: Some(result),
            spawned: true,
        }
    }
}

impl RefreshCoordinator {
    /// `project_root` holds `data/run/oauth-refresh/` (host locks) and `data/run/tmp/` (worker configs).
    pub fn new(project_root: &Path, executor: Arc<WorkerExecutor>) -> Self {
        Self::with_parts(
            project_root,
            executor,
            Arc::new(KeyedSerializer::new()),
            Arc::new(NoStore),
        )
    }

    pub fn with_parts(
        project_root: &Path,
        executor: Arc<WorkerExecutor>,
        serial: Arc<dyn SlotSerial>,
        store: Arc<dyn OauthStore>,
    ) -> Self {
        Self {
            executor,
            serial,
            host_lock_dir: project_root.join("data").join("run").join("oauth-refresh"),
            store,
            negative: Arc::new(Mutex::new(HashMap::new())),
            pending_publish: Arc::new(Mutex::new(HashMap::new())),
            active_rt_owners: Arc::new(Mutex::new(HashMap::new())),
            suspended: Mutex::new(HashMap::new()),
            negative_cache_ms: DEFAULT_NEGATIVE_CACHE_MS,
            host_lock_timeout: HOST_LOCK_TIMEOUT,
            spawned: Arc::new(AtomicU64::new(0)),
            clock: Arc::new(js::now_ms),
        }
    }

    /// Number of guarded refresh calls this coordinator started.
    pub fn spawned_refreshes(&self) -> u64 {
        self.spawned.load(Ordering::SeqCst)
    }

    pub fn host_lock_path(&self, vm_id: &str) -> PathBuf {
        self.host_lock_dir
            .join(format!("{}.lock", safe_name(vm_id)))
    }

    /// Startup self-check (architecture.md §4.3): a journal that names the current refresh token means an
    /// earlier send never resolved. Such slots are suspended — no refresh is attempted for them until the
    /// credential changes (re-authorization) — and returned for the alarm. The journal is read under Go's
    /// `credentials.json.lock` so an in-flight refresh by another process is never mistaken for a lost one.
    pub async fn startup_self_check(&self, slots: &[SlotRef]) -> Vec<(String, JournalState)> {
        let mut flagged = Vec::new();
        for slot in slots {
            if credfile::assert_safe_slot_credential_paths(&slot.home_dir).is_err() {
                continue;
            }
            let cred_file = credfile::slot_worker_credential_path(&slot.home_dir);
            if !cred_file.exists() {
                continue;
            }
            let guard = FileLock::acquire(&go_lock_path(&cred_file), Duration::from_secs(35)).await;
            let state = journal::slot_journal_state(&slot.home_dir);
            drop(guard);
            let state = match state {
                Ok(Some(s)) => s,
                Ok(None) => continue,
                Err(_) => JournalState::Unreadable,
            };
            if state.blocks_refresh() {
                let rt = credfile::read_worker_credential_file(&slot.home_dir)
                    .map(|c| rt_of(&c))
                    .unwrap_or_default();
                self.suspended
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(slot.vm_id.clone(), journal::token_digest(&rt));
                flagged.push((slot.vm_id.clone(), state));
            }
        }
        flagged
    }

    /// Suspended by the startup self-check and still on the same token.
    pub fn is_suspended(&self, slot: &SlotRef) -> bool {
        let digest = {
            let map = self.suspended.lock().unwrap_or_else(|p| p.into_inner());
            match map.get(&slot.vm_id) {
                Some(d) => d.clone(),
                None => return false,
            }
        };
        let now_rt = credfile::read_worker_credential_file(&slot.home_dir)
            .map(|c| rt_of(&c))
            .unwrap_or_default();
        if journal::token_digest(&now_rt) == digest {
            return true;
        }
        self.suspended
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&slot.vm_id);
        false
    }

    /// True when the slot's currently sealed credential failed its post-refresh projection
    /// (`RefreshPublisher::after_refresh`) and still needs an idempotent re-publish.
    pub fn has_pending_publish(&self, slot: &SlotRef) -> bool {
        let Some(live) = credfile::read_worker_credential_file(&slot.home_dir) else {
            clear_pending_publish(&self.pending_publish, slot);
            return false;
        };
        pending_publish_active(&self.pending_publish, slot, &live)
    }

    /// Idempotently retry publishing an already-sealed credential under the slot locks without
    /// requesting another rotation.
    pub async fn retry_pending_publish(&self, slot: &SlotRef) -> EnsureOutcome {
        let Some(credential) = credfile::read_worker_credential_file(&slot.home_dir) else {
            clear_pending_publish(&self.pending_publish, slot);
            return EnsureOutcome::local(failure_mapped(
                400,
                "credential_required",
                "slot has no credential file",
            ));
        };
        if !pending_publish_active(&self.pending_publish, slot, &credential) {
            return already_fresh(&credential, (self.clock)());
        }
        let ctx = self.locked_ctx(&slot.vm_id);
        let _turn = ctx.serial.acquire(&slot.vm_id).await;
        let host_lock = match FileLock::acquire(&ctx.host_lock, ctx.host_lock_timeout).await {
            Ok(Some(l)) => l,
            Ok(None) => return lock_busy(&slot.vm_id),
            Err(e) => {
                return EnsureOutcome::local(failure_mapped(
                    0,
                    "oauth_refresh_lock_failed",
                    &format!("host refresh lock unavailable (temporarily): {e}"),
                ));
            }
        };
        let lock_acquired_at = Instant::now();
        let advisory = match ctx.store.try_refresh_advisory_lock(&slot.vm_id).await {
            Ok(Some(g)) => g,
            Ok(None) => return lock_busy(&slot.vm_id),
            Err(e) => {
                return EnsureOutcome::local(failure_mapped(
                    0,
                    "oauth_refresh_lock_failed",
                    &format!("advisory refresh lock unavailable (temporarily): {e}"),
                ));
            }
        };
        let live = credfile::read_worker_credential_file(&slot.home_dir)
            .unwrap_or_else(|| credential.clone());
        let outcome = if pending_publish_active(&ctx.pending_publish, slot, &live) {
            ctx.retry_pending_publish_locked(slot, &live, lock_acquired_at)
                .await
        } else {
            already_fresh(&live, (ctx.clock)())
        };
        drop(advisory);
        drop(host_lock);
        outcome
    }

    fn locked_ctx(&self, vm_id: &str) -> LockedCtx {
        LockedCtx {
            executor: Arc::clone(&self.executor),
            serial: Arc::clone(&self.serial),
            store: Arc::clone(&self.store),
            negative: Arc::clone(&self.negative),
            pending_publish: Arc::clone(&self.pending_publish),
            active_rt_owners: Arc::clone(&self.active_rt_owners),
            negative_cache_ms: self.negative_cache_ms,
            host_lock: self.host_lock_path(vm_id),
            host_lock_timeout: self.host_lock_timeout,
            spawned: Arc::clone(&self.spawned),
            clock: Arc::clone(&self.clock),
        }
    }

    /// `ensureWorkerCredential(exec, { force, skewMs })`. The locked part runs as a detached task: if the caller
    /// goes away (HTTP client hung up, monitor timeout) the refresh in flight still finishes and is saved —
    /// cancelling between the token answer and the save would lose a rotated grant.
    pub async fn ensure(&self, slot: &SlotRef, opts: &EnsureOptions) -> EnsureOutcome {
        relink(&slot.home_dir);
        let Some(credential) = credfile::read_worker_credential_file(&slot.home_dir) else {
            clear_pending_publish(&self.pending_publish, slot);
            return EnsureOutcome::local(failure_mapped(
                400,
                "credential_required",
                "slot has no credential file",
            ));
        };
        let now = (self.clock)() as f64;
        let mode_raw = js::str_or_empty(js::or(&[credential.get("type"), credential.get("mode")]));
        let pending_pub = pending_publish_active(&self.pending_publish, slot, &credential);
        if !pending_pub
            && (mode::is_api_key_mode(&mode_raw)
                || (!opts.force
                    && !revocation::needs_refresh(credential.get("expires_at"), now, opts.skew_ms)))
        {
            return already_fresh(&credential, (self.clock)());
        }
        let snapshot_rt = rt_of(&credential);
        if !pending_pub
            && !opts.bypass_negative_cache
            && let Some(hit) = negative_hit(
                &self.negative,
                &slot.vm_id,
                &journal::token_digest(&snapshot_rt),
            )
        {
            return EnsureOutcome::local(hit);
        }
        if !pending_pub && self.is_suspended(slot) {
            return EnsureOutcome::local(failure_mapped(
                0,
                "refresh_outcome_unknown",
                "an earlier OAuth refresh has no recorded result; re-authorize the slot",
            ));
        }
        let ctx = self.locked_ctx(&slot.vm_id);
        let task = tokio::spawn(ctx.run(slot.clone(), opts.clone(), credential, snapshot_rt));
        match task.await {
            Ok(outcome) => outcome,
            Err(e) => EnsureOutcome::local(failure_mapped(
                0,
                "worker_exec_failed",
                &format!("refresh task failed: {e}"),
            )),
        }
    }

    /// A worker operation other than refresh, refreshing first when the grant is due (`runSlotOauth`).
    pub async fn run_oauth_op(
        &self,
        slot: &SlotRef,
        op: WorkerOp,
        call: &WorkerCall,
        auto_refresh: bool,
    ) -> Value {
        if op == WorkerOp::Refresh {
            let r = self
                .ensure(
                    slot,
                    &EnsureOptions {
                        force: call.force,
                        timeout_ms: call.timeout_ms,
                        ..Default::default()
                    },
                )
                .await;
            return r.raw.unwrap_or(r.mapped);
        }
        if op != WorkerOp::GuardProbe && auto_refresh {
            if let Err(e) = credfile::assert_safe_slot_credential_paths(&slot.home_dir) {
                return crate::worker::failure(&e.code, Some(&e.message));
            }
            if let Some(cred) = credfile::read_worker_credential_file(&slot.home_dir) {
                let mode_raw = js::str_or_empty(js::or(&[cred.get("type"), cred.get("mode")]));
                if mode::can_refresh_credential(&mode_raw)
                    && truthy(cred.get("refresh_token"))
                    && revocation::needs_refresh(
                        cred.get("expires_at"),
                        (self.clock)() as f64,
                        REFRESH_SKEW_MS,
                    )
                {
                    let r = self
                        .ensure(
                            slot,
                            &EnsureOptions {
                                timeout_ms: call.timeout_ms,
                                ..Default::default()
                            },
                        )
                        .await;
                    if !r.ok() {
                        return r.raw.unwrap_or_else(|| {
                            let code = js::str_or_empty(js::get(r.mapped.get("error"), "code"));
                            let message =
                                js::str_or_empty(js::get(r.mapped.get("error"), "message"));
                            crate::worker::failure(&code, Some(&message))
                        });
                    }
                }
            }
        }
        self.executor.run_read_only(&slot.target(), op, call).await
    }

    /// `refreshWorkerCredentialForVm` (server.mjs:1408): ensure, then write the verdict onto vm.json through the
    /// slot actor. Returns `publicCredentialRefreshResult`.
    pub async fn refresh_for_vm(
        &self,
        slot: &SlotRef,
        opts: &EnsureOptions,
        records: &dyn SlotRecordWriter,
        lifecycle: &dyn LifecycleSink,
        reap: DeadSlotReapConfig,
    ) -> Value {
        self.refresh_for_vm_with(
            slot,
            opts,
            records,
            lifecycle,
            reap,
            &RefreshVmHooks::default(),
        )
        .await
    }

    /// [`Self::refresh_for_vm`] with the `persistOauthToVm` machine-profile hook (`ensureVmSlotMachineProfile`,
    /// which Node's `mirrorWorkerCredentialsToVm` runs) and the clock of the vm.json stamps (panel route).
    pub async fn refresh_for_vm_with(
        &self,
        slot: &SlotRef,
        opts: &EnsureOptions,
        records: &dyn SlotRecordWriter,
        lifecycle: &dyn LifecycleSink,
        reap: DeadSlotReapConfig,
        hooks: &RefreshVmHooks,
    ) -> Value {
        let now = hooks
            .now_ms
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.clock));
        let profile_hook = hooks.machine_profile.clone();
        let result = self.ensure(slot, opts).await;
        let published =
            revocation::public_credential_refresh_result(&slot.vm_id, &result.mapped, opts.force);
        if result.ok() {
            let home = slot.home_dir.clone();
            let refreshed = truthy(result.mapped.get("refreshed"));
            // rev69 SLOTS-1: `persistOauthToVm` records `auto_close_cancelled` through
            // `activeLifecycleTracker` when it clears a pending auto-close
            // (oauth-credentials.mjs:1376-1398); the tracker calls it returns go to `lifecycle`
            // like the error branch's.
            let calls: Arc<Mutex<Vec<TrackerCall>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&calls);
            let _ = records
                .update_vm(
                    &slot.vm_id,
                    Box::new(move |vm| {
                        if let Some(cred) = credfile::read_worker_credential_file(&home) {
                            let made = crate::import::persist_oauth_to_vm(
                                vm,
                                &cred,
                                &crate::import::PersistOptions {
                                    accept_live_grant: refreshed,
                                    machine_profile: profile_hook,
                                    ..Default::default()
                                },
                                now(),
                            );
                            sink.lock().unwrap_or_else(|p| p.into_inner()).extend(made);
                        }
                    }),
                )
                .await;
            let drained: Vec<TrackerCall> =
                std::mem::take(&mut *calls.lock().unwrap_or_else(|p| p.into_inner()));
            for call in drained {
                lifecycle.call(call);
            }
        } else if published.get("refresh_class") != Some(&json!("retryable")) {
            let mapped = result.mapped.clone();
            let vm_id = slot.vm_id.clone();
            let now = Arc::clone(&now);
            let calls: Arc<Mutex<Vec<TrackerCall>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&calls);
            let _ = records
                .update_vm(
                    &slot.vm_id,
                    Box::new(move |vm| {
                        let mark =
                            revocation::mark_vm_refresh_error(vm, &vm_id, &mapped, &reap, now());
                        sink.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .extend(mark.lifecycle);
                    }),
                )
                .await;
            let drained: Vec<TrackerCall> =
                std::mem::take(&mut *calls.lock().unwrap_or_else(|p| p.into_inner()));
            for call in drained {
                lifecycle.call(call);
            }
        }
        published
    }

    /// `repairLocalCredentialLink`: keep `.credentials.json` a symlink onto the panel file, under the slot turn.
    pub async fn repair_local_link(&self, slot: &SlotRef) -> credfile::LinkResult {
        let _turn = self.serial.acquire(&slot.vm_id).await;
        credfile::ensure_official_credential_link(
            &slot.home_dir,
            credfile::slot_uid_gid_from_home_dir(&slot.home_dir),
            false,
            AdoptOfficial::No,
        )
    }

    /// Run `f` under the slot's credential turn (the file steps of
    /// [`crate::client_sync::reconcile_client_credentials`]).
    pub async fn with_slot_turn<R>(&self, vm_id: &str, f: impl FnOnce() -> R) -> R {
        let _turn = self.serial.acquire(vm_id).await;
        f()
    }

    /// The credential half of `startRustKernel` (rust-kernel-supervisor.mjs:1225-1233) under the slot
    /// turn and both file locks: `ensureOfficialCredentialLink(home, { adoptOfficial: false })`, then
    /// `ensureSlotSubscriptionType(home, tier, { source })` — the only credential write of a kernel
    /// start goes through this single writer. A lock that cannot be taken skips the step (Node's
    /// `try {} catch {}`): the start goes on with the file as it is.
    pub async fn prepare_kernel_start(
        &self,
        slot: &SlotRef,
        account_tier: Option<&Value>,
        source: Option<&str>,
    ) -> Value {
        let _turn = self.serial.acquire(&slot.vm_id).await;
        let _ = credfile::ensure_official_credential_link(
            &slot.home_dir,
            credfile::slot_uid_gid_from_home_dir(&slot.home_dir),
            false,
            AdoptOfficial::No,
        );
        let Ok(Some(host)) =
            FileLock::acquire(&self.host_lock_path(&slot.vm_id), self.host_lock_timeout).await
        else {
            return json!({ "wrote": false, "reason": "lock_busy" });
        };
        let cred_file = credfile::slot_worker_credential_path(&slot.home_dir);
        let go = if slot.home_dir.join(".claude").is_dir() {
            match FileLock::acquire(&go_lock_path(&cred_file), Duration::from_secs(35)).await {
                Ok(Some(l)) => Some(l),
                _ => return json!({ "wrote": false, "reason": "lock_busy" }),
            }
        } else {
            None
        };
        let out = credfile::ensure_slot_subscription_type(&slot.home_dir, account_tier, source);
        drop(go);
        drop(host);
        out
    }

    /// Import a credential under the slot turn and both locks (`importWorkerCredential` minus the slot
    /// projection, which the caller does through the slot actor afterwards). Unlike Node it also holds Go's
    /// `credentials.json.lock`, so a refresh by another process cannot save a rotation of the replaced grant
    /// over the freshly imported one.
    pub async fn import_credential(
        &self,
        slot: &SlotRef,
        credential: &Value,
        opts: &credfile::WriteOptions,
    ) -> Result<Option<PathBuf>, mode::CodedError> {
        self.import_credential_guarded(slot, credential, opts, false)
            .await
    }

    /// [`Self::import_credential`] for a package write-back (SAFEFIX M3): with `refuse_if_newer`,
    /// the credential on disk is compared under the same turn and locks (so a refresh cannot slip in
    /// between) and a newer one ([`credfile::credential_newer_on_disk`]) refuses the write with
    /// `credential_newer_on_disk`; nothing is written.
    pub async fn import_credential_guarded(
        &self,
        slot: &SlotRef,
        credential: &Value,
        opts: &credfile::WriteOptions,
        refuse_if_newer: bool,
    ) -> Result<Option<PathBuf>, mode::CodedError> {
        credfile::assert_safe_slot_credential_paths(&slot.home_dir)?;
        let _turn = self.serial.acquire(&slot.vm_id).await;
        let busy = || {
            mode::CodedError::new(
                "oauth_refresh_lock_busy",
                "OAuth refresh lock busy (temporarily held by another refresh)",
            )
        };
        let io =
            |e: std::io::Error| mode::CodedError::new("oauth_refresh_lock_failed", &e.to_string());
        let host = FileLock::acquire(&self.host_lock_path(&slot.vm_id), self.host_lock_timeout)
            .await
            .map_err(io)?
            .ok_or_else(busy)?;
        let cred_file = credfile::slot_worker_credential_path(&slot.home_dir);
        let go = if slot.home_dir.join(".claude").is_dir() {
            Some(
                FileLock::acquire(&go_lock_path(&cred_file), Duration::from_secs(35))
                    .await
                    .map_err(io)?
                    .ok_or_else(busy)?,
            )
        } else {
            None
        };
        if refuse_if_newer
            && credfile::read_worker_credential_file(&slot.home_dir)
                .is_some_and(|disk| credfile::credential_newer_on_disk(&disk, credential))
        {
            return Err(mode::CodedError::new(
                CREDENTIAL_NEWER_ON_DISK,
                "the slot's credential on disk is newer than the one being written (refreshed since); not overwritten",
            ));
        }
        let written = credfile::write_worker_credential_file(&slot.home_dir, credential, opts);
        drop(go);
        drop(host);
        if written.is_ok() {
            let imported_rt = rt_of(credential);
            record_rt_owner(
                &self.active_rt_owners,
                &journal::token_digest(&imported_rt),
                &slot.vm_id,
                &slot.home_dir,
            );
        }
        self.negative
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&slot.vm_id);
        self.suspended
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&slot.vm_id);
        clear_pending_publish(&self.pending_publish, slot);
        written
    }
}

/// Options of [`RefreshCoordinator::refresh_for_vm_with`].
#[derive(Clone, Default)]
pub struct RefreshVmHooks {
    /// `ensureVmSlotMachineProfile` run by the vm.json mirror after a successful refresh.
    pub machine_profile: Option<crate::import::MachineProfileHook>,
    /// Clock of the vm.json stamps (`Date.now()`); `None` = wall clock.
    pub now_ms: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}
