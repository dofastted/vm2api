//! KVM guest projection of CRAG grants (`vm/kvm-crag-subscription.mjs`, `vm/kvm-crag-license.mjs`):
//! the guest's CRAG license / host files live on a tmpfs inside the guest, delivered by
//!
//! - legacy 9p guests (all production slots): `docker exec kin-<id> kin-guest-exec -u 0 -i --
//!   python3 -c <kin-crag-subscription> ` with a JSON request on stdin (`publish`,
//!   `publish-universal`, `block`), 30 s;
//! - custom-erofs guests: the kin-slot-agent RPCs (`status`, `block`, `publish`,
//!   `publish_universal`, `clear`).
//!
//! Per slot one queue (≤16 pending, the 17th is `crag_subscription_projection_busy`), a
//! publication cache keyed by container id + start time and invalidated by per-root / per-slot
//! generations, a root-wide hold while the host rights change (`exclusive`), and a re-read after
//! publishing so a concurrently changed grant is never reported as delivered. A failed non-retryable
//! publication blocks the guest. The container runner and agent are injected ([`GuestTransport`]).

use crate::error::{CragError, CragResult};
use crate::js;
use crate::subscription::{BoxFut, is_kvm_runtime};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const MAX_PENDING_PROJECTIONS: usize = 16;
const MAX_PUBLISHED_CACHE_ENTRIES: usize = 1024;

fn sha(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// `failure()` (`retryable` = what the caller set on it, if anything).
pub fn projection_failed(retryable: Option<bool>) -> CragError {
    let mut e = CragError::new("crag_subscription_projection_failed", 503)
        .with_message("CRAG guest subscription projection failed");
    e.retryable = retryable;
    e
}

/// `{ ok, code, stdout, error }` of a docker exec.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExecResult {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// An agent reply (`{ ok, result }` / `{ ok:false, error }`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentResult {
    pub ok: bool,
    pub error: String,
    pub result: Value,
}

/// How a guest is reached.
pub trait GuestTransport: Send + Sync {
    /// `docker container inspect --format '{{json .State.Running}}' <container>` (3 s).
    fn running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, ExecResult>;
    /// `slotExecArgv(vm, ['python3', '-c', script, ...args], { user: '0', interactive })` with
    /// `input` on stdin.
    fn guest_python<'a>(
        &'a self,
        vm: &'a Value,
        script: &'a str,
        args: &'a [String],
        input: Option<&'a str>,
        timeout_ms: u64,
    ) -> BoxFut<'a, ExecResult>;
    /// One kin-slot-agent RPC (custom-erofs guests).
    fn agent<'a>(&'a self, vm: &'a Value, op: &'a str, params: Value) -> BoxFut<'a, AgentResult>;
}

/// The guest scripts shipped in the image tree (`docker/kin-kvm/guest/*`).
#[derive(Clone, Debug)]
pub struct GuestScripts {
    pub subscription: String,
    pub license: String,
}

impl GuestScripts {
    pub fn load(project_root: &Path) -> std::io::Result<Self> {
        let dir = project_root.join("docker/kin-kvm/guest");
        Ok(Self {
            subscription: std::fs::read_to_string(dir.join("kin-crag-subscription"))?,
            license: std::fs::read_to_string(dir.join("kin-crag-license"))?,
        })
    }
}

/// What the license layer hands the guest.
pub trait GuestFiles: Send + Sync {
    /// `readCragSubscriptionFiles` (S1 only) → `{ device, permit, hostId, entitlement }`.
    fn subscription_files(&self, vm: &Value) -> CragResult<Option<Value>>;
    /// `readKvmCragLicense` (S1 or U1).
    fn kvm_license(&self, vm: &Value) -> CragResult<Option<Value>>;
}

impl GuestFiles for crate::license::slot::FsLicense {
    fn subscription_files(&self, vm: &Value) -> CragResult<Option<Value>> {
        self.read_subscription_files(vm)
    }
    fn kvm_license(&self, vm: &Value) -> CragResult<Option<Value>> {
        self.read_kvm_license(vm)
    }
}

#[derive(Clone)]
struct Cached {
    digest: String,
    root_gen: u64,
    slot_gen: u64,
}

#[derive(Default)]
struct State {
    holds: HashMap<PathBuf, u32>,
    root_gens: HashMap<PathBuf, u64>,
    slot_gens: HashMap<String, u64>,
    published: HashMap<String, Cached>,
    order: std::collections::VecDeque<String>,
    pending: HashMap<String, usize>,
}

impl State {
    fn cache_publication(&mut self, key: String, cached: Cached) {
        self.order
            .retain(|entry| entry != &key && self.published.contains_key(entry));
        self.published.insert(key.clone(), cached);
        self.order.push_back(key);
        if self.published.len() > MAX_PUBLISHED_CACHE_ENTRIES {
            if let Some(old) = self.order.pop_front() {
                self.published.remove(&old);
            }
        }
    }
}

/// `CUSTOM_STATUS_SCRIPT` (vm/kvm-crag-subscription.mjs:134): the custom-erofs guest's
/// read-only check of the projected subscription (`kvmCragSubscriptionStatusCommand`).
pub const CUSTOM_STATUS_SCRIPT: &str = "import ctypes, hashlib, json, os, re, sys\nROOT, RUN = \"/run/vm2api-crag\", \"/run/kin\"\nclass StatFs(ctypes.Structure):\n    _fields_ = [(\"f_type\", ctypes.c_long), (\"_pad\", ctypes.c_byte * 256)]\ndef fs_magic(p):\n    s = StatFs()\n    if ctypes.CDLL(None).statfs(p.encode(), ctypes.byref(s)) != 0: raise OSError()\n    return int(s.f_type) & 0xffffffff\ndef mount_opts(target):\n    found = None\n    for line in open(\"/proc/self/mountinfo\", encoding=\"utf8\"):\n        f = line.split()\n        if len(f) < 6: continue\n        m = re.sub(r\"\\\\([0-7]{3})\", lambda g: chr(int(g.group(1), 8)), f[4])\n        if m == target: found = set(f[5].split(\",\"))\n    return found\ndef same_dir(a, b):\n    sa, sb = os.stat(a, follow_symlinks=False), os.stat(b, follow_symlinks=False)\n    return (sa.st_dev, sa.st_ino) == (sb.st_dev, sb.st_ino)\ntry:\n    if os.geteuid() != 0 or fs_magic(ROOT) != 0x01021994: raise ValueError()\n    lic, host = ROOT + \"/license\", ROOT + \"/host\"\n    for src, dst in ((lic, RUN + \"/crag-license\"), (host, RUN + \"/crag-host\")):\n        if \"ro\" not in (mount_opts(dst) or set()) or not same_dir(src, dst): raise ValueError()\n    if os.path.lexists(host + \"/sync-pending\") or os.path.lexists(lic + \"/sync-pending\"): raise ValueError()\n    fd = os.open(lic + \"/device.json\", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)\n    try: dev = json.loads(os.read(fd, 65537))\n    finally: os.close(fd)\n    mid = open(\"/etc/machine-id\", encoding=\"ascii\").read(64).strip()\n    exp_mid = sys.argv[1] if len(sys.argv) > 1 else None\n    exp_vm = sys.argv[2] if len(sys.argv) > 2 else None\n    if not re.fullmatch(r\"[a-f0-9]{32}\", mid): raise ValueError()\n    if dev.get(\"machine_id_hash\") != hashlib.sha256(mid.encode()).hexdigest(): raise ValueError()\n    if exp_mid is not None and exp_mid != mid: raise ValueError()\n    if exp_vm is not None and exp_vm != dev.get(\"vm_id\"): raise ValueError()\n    print('{\"ok\":true}')\nexcept Exception:\n    sys.stderr.write(\"CRAG guest subscription projection failed\\n\")\n    sys.exit(1)";

/// Releases one slot's pending-projection count when its caller finishes or is dropped.
struct PendingSlot<'a> {
    proj: &'a KvmProjection,
    key: &'a str,
}

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        let mut s = self.proj.st();
        if let Some(n) = s.pending.get_mut(self.key) {
            *n -= 1;
            if *n == 0 {
                s.pending.remove(self.key);
                self.proj
                    .queues
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(self.key);
            }
        }
    }
}

/// `vm -> bool` seam.
pub type SlotPredicate = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

/// The publisher (`publishLocal` & co.).
pub struct KvmProjection {
    root: PathBuf,
    transport: Arc<dyn GuestTransport>,
    files: Arc<dyn GuestFiles>,
    scripts: GuestScripts,
    /// `process.platform === 'linux'`.
    pub linux: bool,
    /// `KIN_KVM_MODE` etc. resolved: is this slot a custom-erofs guest?
    pub is_custom: SlotPredicate,
    /// `slotRuntimeOwner(vm)`.
    pub owner: crate::license::slot::OwnerFn,
    state: Mutex<State>,
    queues: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn files_digest(files: &Value, universal: bool) -> String {
    sha(&js::stringify(
        &json!({ "universal": universal, "files": files }),
    ))
}

fn is_universal(files: &Value) -> bool {
    files.as_object().is_some_and(|o| o.len() == 1)
        && files
            .get("permit")
            .and_then(Value::as_str)
            .is_some_and(|p| p.starts_with("CRAGU1."))
}

impl KvmProjection {
    pub fn new(
        root: &Path,
        transport: Arc<dyn GuestTransport>,
        files: Arc<dyn GuestFiles>,
        scripts: GuestScripts,
    ) -> Self {
        Self {
            root: crate::fsx::resolve(root),
            transport,
            files,
            scripts,
            linux: cfg!(target_os = "linux"),
            is_custom: Arc::new(|_| false),
            owner: Arc::new(crate::license::slot::default_slot_owner),
            state: Mutex::new(State::default()),
            queues: Mutex::new(HashMap::new()),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn local_kvm(&self, vm: &Value) -> bool {
        self.linux && !js::truthy(vm.get("node_id")) && is_kvm_runtime(vm)
    }

    fn slot_key(&self, vm: &Value) -> String {
        format!(
            "{}:{}",
            self.root.display(),
            vm.get("id").and_then(Value::as_str).unwrap_or("")
        )
    }

    fn cache_key(&self, vm: &Value, custom: bool) -> String {
        let rt = vm.get("runtime");
        js::stringify(&json!([
            self.root.to_string_lossy(),
            vm.get("node_id"),
            vm.get("id"),
            rt.and_then(|r| r.get("container_id"))
                .filter(|v| js::truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("")),
            rt.and_then(|r| r.get("started_at"))
                .filter(|v| js::truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("")),
            if custom { "agent" } else { "legacy" },
        ]))
    }

    fn bump_slot(&self, vm: &Value) {
        let k = self.slot_key(vm);
        *self.st().slot_gens.entry(k).or_insert(0) += 1;
    }

    /// The legacy guest's `kin-crag-subscription` script (`guestScript()`).
    pub fn subscription_script(&self) -> &str {
        &self.scripts.subscription
    }

    /// `holdKvmCragSubscriptionPublications(projectRoot)` → release.
    pub fn hold(self: &Arc<Self>) -> Box<dyn FnOnce() + Send> {
        {
            let mut s = self.st();
            *s.holds.entry(self.root.clone()).or_insert(0) += 1;
            *s.root_gens.entry(self.root.clone()).or_insert(0) += 1;
        }
        let me = Arc::clone(self);
        Box::new(move || {
            let mut s = me.st();
            let r = me.root.clone();
            let remaining = s.holds.get(&r).copied().unwrap_or(1).saturating_sub(1);
            if remaining == 0 {
                s.holds.remove(&r);
            } else {
                s.holds.insert(r, remaining);
            }
        })
    }

    fn held(&self) -> bool {
        self.st().holds.contains_key(&self.root)
    }

    fn assert_allowed(&self) -> CragResult<()> {
        if self.held() {
            let mut e = projection_failed(None);
            e.code = "crag_subscription_sync_pending".into();
            return Err(e);
        }
        Ok(())
    }

    /// The per-slot queue (`exclusive(projectRoot, vm, work)`). The pending count is released
    /// by a guard, so a caller that is cancelled while queued (a timed-out job run) does not leak
    /// it into `crag_subscription_projection_busy` for every later delivery to the slot.
    async fn queued<T>(
        &self,
        vm: &Value,
        work: impl std::future::Future<Output = CragResult<T>>,
    ) -> CragResult<T> {
        let key = self.slot_key(vm);
        {
            let mut s = self.st();
            let n = s.pending.entry(key.clone()).or_insert(0);
            if *n >= MAX_PENDING_PROJECTIONS {
                return Err(CragError::new("crag_subscription_projection_busy", 503)
                    .with_message("CRAG guest license projection is busy"));
            }
            *n += 1;
        }
        let _pending = PendingSlot {
            proj: self,
            key: &key,
        };
        let lock = {
            let mut q = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _g = lock.lock().await;
        work.await
    }

    /// Forget what this process delivered to local guests: the next delivery to each checks the
    /// guest's own `sync-pending` fence and file digests (startup / leader takeover, #4793).
    pub fn forget_publications(&self) {
        *self.st().root_gens.entry(self.root.clone()).or_insert(0) += 1;
    }

    /// `running(vm, run)`.
    async fn running(&self, vm: &Value) -> CragResult<bool> {
        let r = self.transport.running(vm).await;
        if r.ok {
            match r.stdout.trim() {
                "true" => return Ok(true),
                "false" => return Ok(false),
                _ => {}
            }
        } else if r.code == Some(1) {
            let hay = format!("{}\n{}", r.stderr, r.stdout).to_lowercase();
            if hay.contains("no such container") || hay.contains("no such object") {
                return Ok(false);
            }
        }
        Err(projection_failed(None))
    }

    fn agent_ok(r: AgentResult) -> CragResult<Value> {
        if !r.ok {
            return Err(projection_failed(Some(matches!(
                r.error.as_str(),
                "agent_unreachable" | "agent_timeout" | "agent_eof"
            ))));
        }
        Ok(if r.result.is_null() {
            json!({})
        } else {
            r.result
        })
    }

    /// `projectViaAgent(projectRoot, vm, action, files, options)`.
    async fn project_via_agent(
        &self,
        vm: &Value,
        action: &str,
        files: Option<&Value>,
        force: bool,
    ) -> CragResult<bool> {
        let t = &self.transport;
        match action {
            "block" => {
                Self::agent_ok(
                    t.agent(
                        vm,
                        "block",
                        json!({ "scope": "all", "reason": "subscription_blocked" }),
                    )
                    .await,
                )?;
                Ok(true)
            }
            "clear" => {
                Self::agent_ok(t.agent(vm, "clear", json!({ "scope": "all" })).await)?;
                Ok(true)
            }
            "publish-universal" => {
                let permit = files
                    .and_then(|f| f.get("permit"))
                    .and_then(Value::as_str)
                    .filter(|p| p.starts_with("CRAGU1."))
                    .ok_or_else(|| projection_failed(Some(false)))?;
                let status = Self::agent_ok(t.agent(vm, "status", json!({})).await)?;
                if status.get("tmpfs_ok") != Some(&Value::Bool(true)) {
                    return Err(projection_failed(Some(false)));
                }
                if !force && agent_universal_synced(&status, permit) {
                    return Ok(true);
                }
                Self::agent_ok(t.agent(vm, "clear", json!({ "scope": "host" })).await)?;
                Self::agent_ok(t.agent(vm, "publish_universal", json!({ "scope": "license", "files": [{ "rel": "registration.code", "content": permit }] })).await)?;
                Ok(true)
            }
            "publish" => {
                let machine = vm
                    .get("fingerprint")
                    .and_then(|f| f.get("guest_machine_id"))
                    .and_then(Value::as_str)
                    .map(|s| crate::host_id::js_trim(s).to_lowercase())
                    .unwrap_or_default();
                if machine.len() != 32
                    || !machine.bytes().all(|b| b.is_ascii_hexdigit())
                    || machine.bytes().all(|b| b == b'0')
                {
                    return Err(projection_failed(Some(false)));
                }
                let f = files.ok_or_else(|| projection_failed(Some(false)))?;
                let get = |k: &str| f.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
                let (Some(device), Some(permit), Some(host_id), Some(ent)) = (
                    get("device"),
                    get("permit"),
                    get("hostId"),
                    get("entitlement"),
                ) else {
                    return Err(projection_failed(Some(false)));
                };
                let parsed = js::parse(device).ok_or_else(|| projection_failed(Some(false)))?;
                if parsed.get("vm_id") != vm.get("id")
                    || parsed.get("machine_id_hash").and_then(Value::as_str)
                        != Some(sha(&machine).as_str())
                {
                    return Err(projection_failed(Some(false)));
                }
                let status = Self::agent_ok(t.agent(vm, "status", json!({})).await)?;
                let guest_mid = status
                    .get("machine_id")
                    .and_then(Value::as_str)
                    .map(|s| crate::host_id::js_trim(s).to_lowercase())
                    .unwrap_or_default();
                if status.get("tmpfs_ok") != Some(&Value::Bool(true)) || guest_mid != machine {
                    return Err(projection_failed(Some(false)));
                }
                if !force && agent_subscription_synced(&status, device, permit, host_id, ent) {
                    return Ok(true);
                }
                Self::agent_ok(
                    t.agent(
                        vm,
                        "block",
                        json!({ "scope": "host", "reason": "updating" }),
                    )
                    .await,
                )?;
                Self::agent_ok(
                    t.agent(vm, "publish", json!({ "scope": "license", "files": [{ "rel": "device.json", "content": device }, { "rel": "registration.code", "content": permit }] }))
                        .await,
                )?;
                Self::agent_ok(t.agent(vm, "publish", json!({ "scope": "host", "files": [{ "rel": "host_id", "content": host_id }, { "rel": "entitlement.code", "content": ent }] })).await)?;
                Ok(true)
            }
            _ => Err(projection_failed(Some(false))),
        }
    }

    /// `projectLegacy(vm, action, files, run)`: the stdin request of `kin-crag-subscription`.
    pub fn legacy_request(&self, vm: &Value, action: &str, files: Option<&Value>) -> Value {
        let (uid, gid) = (self.owner)(vm);
        let mut r = Map::new();
        r.insert("action".into(), json!(action));
        r.insert("vm_id".into(), vm.get("id").cloned().unwrap_or(Value::Null));
        r.insert(
            "machine_id".into(),
            vm.get("fingerprint")
                .and_then(|f| f.get("guest_machine_id"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        r.insert("uid".into(), json!(uid));
        r.insert("gid".into(), json!(gid));
        if action == "publish" || action == "publish-universal" {
            r.insert("wait_for_setup".into(), json!(true));
        }
        if let Some(f) = files {
            r.insert("files".into(), f.clone());
        }
        Value::Object(r)
    }

    async fn project_legacy(
        &self,
        vm: &Value,
        action: &str,
        files: Option<&Value>,
    ) -> CragResult<bool> {
        let input = js::stringify(&self.legacy_request(vm, action, files));
        let r = self
            .transport
            .guest_python(vm, &self.scripts.subscription, &[], Some(&input), 30_000)
            .await;
        if !r.ok {
            let details = format!("\n{}", r.stderr);
            let publishing = action == "publish" || action == "publish-universal";
            let retryable = details.contains("guest ssh unavailable")
                || (publishing
                    && r.code == Some(75)
                    && details
                        .split('\n')
                        .any(|l| l.trim() == "CRAG guest setup is not ready"));
            return Err(projection_failed(Some(retryable)));
        }
        Ok(true)
    }

    async fn project(
        &self,
        vm: &Value,
        action: &str,
        files: Option<&Value>,
        force: bool,
    ) -> CragResult<bool> {
        if (self.is_custom)(vm) {
            self.project_via_agent(vm, action, files, force).await
        } else {
            self.project_legacy(vm, action, files).await
        }
    }

    fn read_files(&self, vm: &Value, subscription_only: bool) -> CragResult<Option<Value>> {
        if subscription_only {
            self.files.subscription_files(vm)
        } else {
            self.files.kvm_license(vm)
        }
    }

    /// `publishLocal(projectRoot, vm, options, subscriptionOnly)`.
    pub async fn publish_local(
        &self,
        vm: &Value,
        force: bool,
        subscription_only: bool,
    ) -> CragResult<bool> {
        if !self.local_kvm(vm) {
            return Ok(false);
        }
        let custom = (self.is_custom)(vm);
        let cache_key = self.cache_key(vm, custom);
        let slot = self.slot_key(vm);
        self.queued(vm, async {
            if subscription_only {
                self.assert_allowed()?;
            }
            let (root_gen, slot_gen) = {
                let s = self.st();
                (
                    s.root_gens.get(&self.root).copied().unwrap_or(0),
                    s.slot_gens.get(&slot).copied().unwrap_or(0),
                )
            };
            let cached = if force {
                None
            } else {
                self.st().published.get(&cache_key).cloned()
            };
            if let Some(c) = cached {
                let running_ok = vm
                    .get("status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.is_empty() || s == "running");
                if c.root_gen == root_gen && c.slot_gen == slot_gen && running_ok {
                    if let Ok(Some(quick)) = self.read_files(vm, subscription_only) {
                        let uni = is_universal(&quick);
                        if (uni || !self.held()) && files_digest(&quick, uni) == c.digest {
                            return Ok(true);
                        }
                    }
                }
                self.st().published.remove(&cache_key);
            }
            if !self.running(vm).await? {
                self.st().published.remove(&cache_key);
                return Ok(false);
            }
            let result: CragResult<bool> = async {
                let Some(files) = self.read_files(vm, subscription_only)? else {
                    self.st().published.remove(&cache_key);
                    return Ok(false);
                };
                let uni = is_universal(&files);
                if !uni {
                    self.assert_allowed()?;
                }
                let digest = files_digest(&files, uni);
                self.project(
                    vm,
                    if uni { "publish-universal" } else { "publish" },
                    Some(&files),
                    force,
                )
                .await?;
                if !uni {
                    self.assert_allowed()?;
                }
                let current = self.read_files(vm, subscription_only)?;
                if current.as_ref().map(js::stringify) != Some(js::stringify(&files)) {
                    return Err(projection_failed(None));
                }
                let mut s = self.st();
                if s.root_gens.get(&self.root).copied().unwrap_or(0) == root_gen
                    && s.slot_gens.get(&slot).copied().unwrap_or(0) == slot_gen
                {
                    s.cache_publication(
                        cache_key.clone(),
                        Cached {
                            digest,
                            root_gen,
                            slot_gen,
                        },
                    );
                }
                Ok(true)
            }
            .await;
            if let Err(e) = &result {
                self.st().published.remove(&cache_key);
                self.bump_slot(vm);
                if !e.retryable.unwrap_or(false) {
                    let _ = self.project(vm, "block", None, false).await;
                }
            }
            result
        })
        .await
    }

    /// `publishKvmCragSubscription` (S1 only, honours the hold).
    pub async fn publish_subscription(&self, vm: &Value, force: bool) -> CragResult<bool> {
        self.publish_local(vm, force, true).await
    }

    /// `publishKvmCragLicense` for local and custom-erofs node slots (S1 or U1).
    pub async fn publish_license(&self, vm: &Value, force: bool) -> CragResult<bool> {
        if js::truthy(vm.get("node_id")) && is_kvm_runtime(vm) && (self.is_custom)(vm) {
            return self
                .queued(vm, async {
                    let key = self.cache_key(vm, true);
                    let Some(files) = self.files.kvm_license(vm)? else {
                        self.st().published.remove(&key);
                        return Ok(false);
                    };
                    let universal = is_universal(&files);
                    let digest = files_digest(&files, universal);
                    if !force
                        && self
                            .st()
                            .published
                            .get(&key)
                            .is_some_and(|cached| cached.digest == digest)
                    {
                        return Ok(true);
                    }
                    self.st().published.remove(&key);
                    self.project_via_agent(
                        vm,
                        if universal {
                            "publish-universal"
                        } else {
                            "publish"
                        },
                        Some(&files),
                        force,
                    )
                    .await?;
                    self.st().cache_publication(
                        key,
                        Cached {
                            digest,
                            root_gen: 0,
                            slot_gen: 0,
                        },
                    );
                    Ok(true)
                })
                .await;
        }
        self.publish_local(vm, force, false).await
    }

    /// `blockKvmCragSubscription` (shares the queue: an older publish cannot clear a later block).
    pub async fn block(&self, vm: &Value) -> CragResult<bool> {
        if !self.local_kvm(vm) {
            return Ok(false);
        }
        self.queued(vm, async {
            self.bump_slot(vm);
            Ok(self.running(vm).await? && self.project(vm, "block", None, false).await?)
        })
        .await
    }

    /// `clearKvmCragSubscription` (authorized kernel switch only).
    pub async fn clear(&self, vm: &Value) -> CragResult<bool> {
        if !self.local_kvm(vm) {
            return Ok(false);
        }
        self.queued(vm, async {
            self.bump_slot(vm);
            Ok(self.running(vm).await? && self.project(vm, "clear", None, false).await?)
        })
        .await
    }
}

fn agent_mounts_ready(status: &Value, scopes: &[&str]) -> bool {
    if status.get("crag_mount_projection_enabled") == Some(&Value::Bool(false)) {
        return true;
    }
    let Some(ro) = status.get("crag_mounts_ro").filter(|v| v.is_object()) else {
        return false;
    };
    scopes
        .iter()
        .all(|s| ro.get(*s) == Some(&Value::Bool(true)))
}

fn agent_subscription_synced(
    status: &Value,
    device: &str,
    permit: &str,
    host_id: &str,
    ent: &str,
) -> bool {
    let p = status.get("crag_sync_pending");
    let d = status.get("crag_files_sha256");
    if p.and_then(|p| p.get("license")) != Some(&Value::Bool(false))
        || p.and_then(|p| p.get("host")) != Some(&Value::Bool(false))
    {
        return false;
    }
    if !agent_mounts_ready(status, &["license", "host"]) {
        return false;
    }
    let (Some(l), Some(h)) = (
        d.and_then(|d| d.get("license"))
            .filter(|v| js::truthy(Some(v))),
        d.and_then(|d| d.get("host"))
            .filter(|v| js::truthy(Some(v))),
    ) else {
        return false;
    };
    l.get("device.json").and_then(Value::as_str) == Some(sha(device).as_str())
        && l.get("registration.code").and_then(Value::as_str) == Some(sha(permit).as_str())
        && h.get("host_id").and_then(Value::as_str) == Some(sha(host_id).as_str())
        && h.get("entitlement.code").and_then(Value::as_str) == Some(sha(ent).as_str())
}

fn agent_universal_synced(status: &Value, permit: &str) -> bool {
    let p = status.get("crag_sync_pending");
    if p.and_then(|p| p.get("license")) != Some(&Value::Bool(false))
        || !agent_mounts_ready(status, &["license"])
    {
        return false;
    }
    let d = status.get("crag_files_sha256");
    let (Some(l), Some(h)) = (
        d.and_then(|d| d.get("license"))
            .filter(|v| js::truthy(Some(v))),
        d.and_then(|d| d.get("host"))
            .filter(|v| js::truthy(Some(v))),
    ) else {
        return false;
    };
    l.get("registration.code").and_then(Value::as_str) == Some(sha(permit).as_str())
        && l.get("device.json").is_none()
        && h.as_object().is_some_and(|o| o.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTransport {
        machine_id: String,
        ops: Mutex<Vec<(String, Value)>>,
    }

    impl GuestTransport for FakeTransport {
        fn running<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, ExecResult> {
            Box::pin(async {
                ExecResult {
                    ok: true,
                    code: Some(0),
                    stdout: "true".into(),
                    stderr: String::new(),
                }
            })
        }
        fn guest_python<'a>(
            &'a self,
            _vm: &'a Value,
            _script: &'a str,
            _args: &'a [String],
            _input: Option<&'a str>,
            _timeout_ms: u64,
        ) -> BoxFut<'a, ExecResult> {
            Box::pin(async { ExecResult::default() })
        }
        fn agent<'a>(
            &'a self,
            _vm: &'a Value,
            op: &'a str,
            params: Value,
        ) -> BoxFut<'a, AgentResult> {
            let op = op.to_owned();
            Box::pin(async move {
                self.ops.lock().unwrap().push((op.clone(), params));
                match op.as_str() {
                    "status" => AgentResult {
                        ok: true,
                        error: String::new(),
                        result: json!({
                            "tmpfs_ok": true,
                            "machine_id": self.machine_id,
                        }),
                    },
                    _ => AgentResult {
                        ok: true,
                        error: String::new(),
                        result: json!({}),
                    },
                }
            })
        }
    }

    struct DynamicFiles(Mutex<Option<Value>>);

    impl GuestFiles for DynamicFiles {
        fn subscription_files(&self, _vm: &Value) -> CragResult<Option<Value>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn kvm_license(&self, _vm: &Value) -> CragResult<Option<Value>> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[tokio::test]
    async fn remote_custom_kvm_publish_dedupes_invalidates_and_supports_universal() {
        let machine_id = "abcdef0123456789abcdef0123456789";
        let device = json!({
            "vm_id": "vm-node-1",
            "machine_id_hash": sha(machine_id),
        })
        .to_string();
        let s1_files = json!({
            "device": device,
            "permit": "CRAGL1.permit",
            "hostId": "host-1",
            "entitlement": "CRAGS1.ent",
        });

        let transport = Arc::new(FakeTransport {
            machine_id: machine_id.to_owned(),
            ops: Mutex::new(Vec::new()),
        });
        let files = Arc::new(DynamicFiles(Mutex::new(Some(s1_files.clone()))));
        let mut proj = KvmProjection::new(
            Path::new("/tmp/vm2-crag-test"),
            transport.clone(),
            files.clone(),
            GuestScripts {
                subscription: String::new(),
                license: String::new(),
            },
        );
        proj.is_custom = Arc::new(|_| true);

        let vm = json!({
            "id": "vm-node-1",
            "node_id": "node-a",
            "kernel": "crag-debian13",
            "runtime": { "type": "kvm", "container_id": "cid-1", "started_at": "t1" },
            "fingerprint": { "guest_machine_id": machine_id },
        });

        // 1. First publish sends status, block(host), publish(license), publish(host).
        assert!(proj.publish_license(&vm, false).await.unwrap());
        let first_count = transport.ops.lock().unwrap().len();
        assert_eq!(first_count, 4);

        // 2. Unchanged grants with force=false hit cache.
        assert!(proj.publish_license(&vm, false).await.unwrap());
        assert_eq!(transport.ops.lock().unwrap().len(), first_count);

        // 3. force=true bypasses cache.
        assert!(proj.publish_license(&vm, true).await.unwrap());
        let after_force = transport.ops.lock().unwrap().len();
        assert_eq!(after_force, first_count + 4);

        // 4. Disappearing grants invalidate cache; reappearing grants re-send even with force=false.
        *files.0.lock().unwrap() = None;
        assert!(!proj.publish_license(&vm, false).await.unwrap());
        *files.0.lock().unwrap() = Some(s1_files);
        assert!(proj.publish_license(&vm, false).await.unwrap());
        let after_reappear = transport.ops.lock().unwrap().len();
        assert_eq!(after_reappear, after_force + 4);

        // 5. Different node_id uses distinct cache key.
        let mut vm_node_b = vm.clone();
        vm_node_b["node_id"] = json!("node-b");
        assert!(proj.publish_license(&vm_node_b, false).await.unwrap());
        let after_node_b = transport.ops.lock().unwrap().len();
        assert_eq!(after_node_b, after_reappear + 4);

        // 6. Universal U1 license uses clear(host) + publish_universal(license).
        *files.0.lock().unwrap() = Some(json!({ "permit": "CRAGU1.universal" }));
        assert!(proj.publish_license(&vm, false).await.unwrap());
        let ops: Vec<String> = transport.ops.lock().unwrap()[after_node_b..]
            .iter()
            .map(|(op, _)| op.clone())
            .collect();
        assert_eq!(ops, vec!["status", "clear", "publish_universal"]);

        // 7. Callers cancelled while queued behind a slow delivery (a timed-out job run) release
        //    their pending count; otherwise the slot answers `projection_busy` forever (#4793).
        use futures_util::FutureExt as _;
        let key = proj.slot_key(&vm);
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        proj.queues.lock().unwrap().insert(key, gate.clone());
        let held = gate.lock().await;
        let mut queued = Box::pin(proj.publish_license(&vm, true));
        assert!((&mut queued).now_or_never().is_none());
        for _ in 1..MAX_PENDING_PROJECTIONS {
            assert!(
                Box::pin(proj.publish_license(&vm, true))
                    .now_or_never()
                    .is_none()
            );
        }
        drop(queued);
        drop(held);
        assert!(proj.publish_license(&vm, true).await.unwrap());
    }
}
