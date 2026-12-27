//! The cluster control plane (`cluster/cluster-manager.mjs`, `ClusterManager`): one supervised
//! [`SshLink`] per stored node, a local Docker bridge socket per node, per-slot kernel/worker
//! relays, the 30 s health check, direct-link (KSG1) state with 30 s backoff, node add / probe /
//! remove / reconnect, Docker install, and the node-unreachable confirmation of a forced slot
//! delete. macOS native nodes are not supported (user decision): a node whose host reports
//! `Darwin` keeps its record, but Docker-only operations refuse it like Node's
//! `assertLinuxNode`.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::direct::{self, GateLink, GateStage};
use crate::docker_ssh::node_engine;
use crate::error::{ClusterError, ClusterResult};
use crate::node_host::{NodeHost, node_platform_of, read_node_host};
use crate::relay::{ConnSource, DialDirect, RemotePath, SocketRelay};
use crate::repo::{NodeRecord, NodeRepo, NodeSpec};
use crate::ssh::auth::Credentials;
use crate::ssh::backoff::READY_TIMEOUT_MS;
use crate::ssh::bridge::forward_out;
use crate::ssh::client::{ConnectTarget, HostKey, connect_ssh};
use crate::ssh::link::{Conn, ConnectFut, LinkClock, LinkState, SshLink, SystemLinkClock};
use crate::ssh::session::{BoxIo, SshSession, exec_collect, shell_quote};

pub const HEALTH_INTERVAL_MS: u64 = 30_000;
pub const HEALTH_STALE_MS: i64 = 2 * HEALTH_INTERVAL_MS as i64;
pub const HEALTH_DEADLINE_MS: u64 = 25_000;
/// Consecutive transport-level health probe failures on the same SSH session before forcing a reconnect.
pub const HEALTH_RECONNECT_STRIKES: u32 = 2;
pub const NODE_GONE_CHECK_MS: u64 = READY_TIMEOUT_MS + 5_000;
pub const DIRECT_LINK_BACKOFF_MS: i64 = 30_000;
pub const DIRECT_PROBE_INTERVAL_MS: u64 = 5_000;
pub const DIRECT_PROBE_FRESH_MS: i64 =
    2 * DIRECT_PROBE_INTERVAL_MS as i64 + direct::GATE_DIAL_TIMEOUT_MS as i64;
pub const INSTALL_LOG_MAX: usize = 64 * 1024;

/// `INSTALL_SCRIPT` (Docker from get.docker.com when missing, then the SSH user joins `docker`).
pub const INSTALL_SCRIPT: &str = "set -e\nif [ \"$(id -u)\" = 0 ]; then S=\"\"; else S=\"sudo -n\"; fi\nif ! command -v docker >/dev/null 2>&1; then curl -fsSL https://get.docker.com | $S sh; fi\n$S systemctl enable --now docker\nif [ \"$(id -u)\" != 0 ]; then $S usermod -aG docker \"$(id -un)\"; fi\ndocker --version || $S docker --version";

/// `parseNodeInput(input, { requireHostKey })`.
pub fn parse_node_input(input: &Value, require_host_key: bool) -> ClusterResult<NodeSpec> {
    let s = |k: &str| -> String {
        match input.get(k) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(v)) => v.clone(),
            Some(Value::Bool(false)) => String::new(),
            Some(v) => crate::manager::js_string(v),
        }
    };
    let host = crate::ssh::text::js_trim(&s("host")).to_string();
    if !(host.parse::<IpAddr>().is_ok() || is_hostname(&host)) {
        return Err(ClusterError::new(400, "invalid_host", "主机地址不合法"));
    }
    let port = match input.get("port") {
        None | Some(Value::Null) => 22.0,
        Some(Value::String(p)) if p.is_empty() => 22.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(p)) => js_number(p),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(_) => f64::NAN,
    };
    if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
        return Err(ClusterError::new(400, "invalid_port", "端口不合法"));
    }
    let username = crate::ssh::text::js_trim(&s("username")).to_string();
    if !is_username(&username) {
        return Err(ClusterError::new(400, "invalid_username", "用户名不合法"));
    }
    let label = {
        let l = crate::ssh::text::js_trim(&s("label")).to_string();
        if l.is_empty() { host.clone() } else { l }
    };
    if crate::ssh::text::js_len(&label) > 64 {
        return Err(ClusterError::new(400, "invalid_label", "备注过长"));
    }
    let auth_type = if input.get("auth_type").and_then(Value::as_str) == Some("password") {
        "password"
    } else {
        "key"
    };
    let password = (auth_type == "password").then(|| s("password"));
    let private_key =
        (auth_type == "key").then(|| crate::ssh::text::js_trim(&s("private_key")).to_string());
    let passphrase =
        (auth_type == "key" && truthy(input.get("passphrase"))).then(|| s("passphrase"));
    if auth_type == "password" && password.as_deref().is_none_or(str::is_empty) {
        return Err(ClusterError::new(400, "missing_password", "请填写密码"));
    }
    if auth_type == "key" {
        let k = private_key.as_deref().unwrap_or("");
        if k.is_empty() {
            return Err(ClusterError::new(400, "missing_private_key", "请粘贴私钥"));
        }
        if crate::ssh::text::js_len(k) > 32 * 1024 {
            return Err(ClusterError::new(400, "invalid_private_key", "私钥过大"));
        }
        if let Err(e) = russh::keys::decode_secret_key(k, passphrase.as_deref()) {
            // ssh2's parser wording differs (DIFFERENCES.md S10-01); the code is the same.
            return Err(ClusterError::new(
                400,
                "invalid_private_key",
                format!("私钥无法解析：{e}"),
            ));
        }
    }
    let jump_node_id = truthy(input.get("jump_node_id")).then(|| s("jump_node_id"));
    let host_key_sha256 = truthy(input.get("host_key_sha256")).then(|| s("host_key_sha256"));
    if require_host_key && !is_pinned_digest(host_key_sha256.as_deref().unwrap_or("")) {
        return Err(ClusterError::new(
            400,
            "missing_host_key",
            "缺少已确认的主机指纹，请先探测",
        ));
    }
    let host_key_alg =
        truthy(input.get("host_key_alg")).then(|| s("host_key_alg").chars().take(64).collect());
    Ok(NodeSpec {
        id: String::new(),
        label,
        host,
        port: port as u16,
        username,
        auth_type: auth_type.into(),
        password,
        private_key,
        passphrase,
        jump_node_id,
        host_key_sha256,
        host_key_alg,
    })
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(_) => true,
    }
}

/// `String(v)` for JSON values.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n
            .as_f64()
            .map(|f| crate::node_host::num_json(f).to_string())
            .unwrap_or_default(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

fn js_number(s: &str) -> f64 {
    let t = crate::ssh::text::js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `/^SHA256:[A-Za-z0-9+/]{43}$/`.
pub fn is_pinned_digest(s: &str) -> bool {
    s.strip_prefix("SHA256:").is_some_and(|b| {
        b.len() == 43
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
    })
}

/// `HOSTNAME_RE`.
pub fn is_hostname(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    h.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    })
}

/// `USERNAME_RE` (`/^[a-z_][a-z0-9_.-]{0,63}$/i`).
pub fn is_username(u: &str) -> bool {
    let mut b = u.bytes();
    match b.next() {
        Some(c) if c.is_ascii_alphabetic() || c == b'_' => {}
        _ => return false,
    }
    u.len() <= 64 && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// Node-level snapshot from the last health check.
#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub latency_ms: Option<i64>,
    pub docker: Value,
    pub containers: Value,
    pub host: Option<Value>,
    pub checked_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct DirectState {
    latency_ms: Option<i64>,
    error: Option<String>,
    gate_error: Option<String>,
    checked_at_ms: Option<i64>,
    down_until_ms: i64,
}

/// One slot's local relays.
struct SlotRelays {
    node_id: String,
    link: Arc<SshLink>,
    kernel: Arc<SocketRelay>,
    worker: Arc<SocketRelay>,
    activation_epoch: u64,
}

/// Compile-time proof that the caller holds the per-slot mutex for `vm_id`.
struct SlotRelayGuard<'a> {
    _guard: parking_lot::MutexGuard<'a, ()>,
    vm_id: &'a str,
}

impl<'a> SlotRelayGuard<'a> {
    fn lock(lock: &'a Mutex<()>, vm_id: &'a str) -> Self {
        Self {
            _guard: lock.lock(),
            vm_id,
        }
    }
}

/// Compile-time proof that the caller holds the per-node Docker bridge mutex for `node_id`.
struct BridgeGuard<'a> {
    _guard: parking_lot::MutexGuard<'a, ()>,
    node_id: &'a str,
}

impl<'a> BridgeGuard<'a> {
    fn lock(lock: &'a Mutex<()>, node_id: &'a str) -> Self {
        Self {
            _guard: lock.lock(),
            node_id,
        }
    }
}

/// Test hook `(node_id, stage)` fired at Docker bridge operation points (`pre_guard`, `pre_bind`).
#[cfg(test)]
type BridgeOpHook = Arc<dyn Fn(&str, &'static str) + Send + Sync>;
#[cfg(test)]
type AfterSlotDropRemoveHook = Arc<dyn Fn(&str) + Send + Sync>;
#[cfg(test)]
type BeforeSlotPublishHook = Arc<dyn Fn(&str, &str, &Arc<SshLink>) + Send + Sync>;

/// Docker install job (`startDockerInstall`).
#[derive(Clone, Debug, PartialEq)]
pub struct InstallJob {
    pub status: String,
    pub log: String,
    pub exit_code: Option<i64>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// One prepared node edit (`_prepareEdit`).
struct Edit {
    id: String,
    node: NodeRecord,
    spec: NodeSpec,
    connection: bool,
    link: Option<Arc<SshLink>>,
    generation: u64,
    conn_id: Option<u64>,
    version: String,
    vms: Vec<Value>,
}

/// A verified candidate connection of a node edit.
struct Candidate {
    conn: Conn,
    host_key: crate::ssh::client::HostKey,
    docker: Value,
    host: Option<NodeHost>,
}

/// Which way slot traffic flows now (`slotDataPath`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataPath {
    Ssh,
    Direct,
    Offline,
}

/// Result of `confirmNodeUnreachable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeGone {
    pub state: String,
    pub error: Option<String>,
}

pub struct ManagerConfig {
    /// `VM2API_CLUSTER_SOCKET_DIR` or `<dataDir>/cluster`.
    pub socket_dir: PathBuf,
    /// The node's address for host-network containers.
    pub public_ip: String,
}

/// Hooks into the rest of vm2d.
pub trait ManagerHooks: Send + Sync {
    /// `vmsOnNode(nodeId)` → slot ids placed there.
    fn vms_on_node(&self, node_id: &str) -> Vec<String>;
    /// `onNodesChanged()`.
    fn nodes_changed(&self) {}
    /// `onLinkState(id, state)`.
    fn link_state(&self, node_id: &str, state: LinkState) {
        let _ = (node_id, state);
    }
    /// `isLeader()`: only the elected Leader may bind local Docker / slot Unix relay sockets.
    /// Standby instances keep SSH links warm (`prewarm_links`) without binding relay sockets.
    fn is_leader(&self) -> bool {
        true
    }
    /// `isOverlap()` (core/handover.mjs): a blue/green overlap is in progress.
    fn handover_overlap(&self) -> bool {
        false
    }
    /// The slot records placed on the node (`vmsOnNode(nodeId)` objects: `id`, `runtime`,
    /// `runtime_type`, `fingerprint` — node edit verifies their containers).
    fn vm_records_on_node(&self, node_id: &str) -> Vec<Value> {
        self.vms_on_node(node_id)
            .into_iter()
            .map(|id| json!({ "id": id }))
            .collect()
    }
    /// `assertNodeEditable(nodeId)` (server.mjs:1897): requests in flight, a slot lock held or
    /// a node image build running → 409 `node_in_use`.
    fn assert_node_editable(&self, node_id: &str) -> ClusterResult<()> {
        let _ = node_id;
        Ok(())
    }
}

/// No-op hooks.
pub struct NoHooks;
impl ManagerHooks for NoHooks {
    fn vms_on_node(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

struct PrewarmedLink {
    link: Arc<SshLink>,
    /// SHA-256 fingerprint of endpoint, credentials, jump node, host key, and `updated_at`
    /// captured when this Standby warm link was dialed (`P1-3`).
    fingerprint: String,
}

#[derive(Default)]
struct DeferredGateState {
    ids: std::collections::BTreeSet<String>,
    drain_epoch: u64,
}

pub struct GateEpoch<'a> {
    manager: &'a ClusterManager,
    epoch: u64,
}

impl GateEpoch<'_> {
    pub(crate) fn current(&self) -> bool {
        self.manager.is_leader_in(self.epoch)
    }

    pub(crate) fn check(&self) -> ClusterResult<()> {
        if self.current() {
            return Ok(());
        }
        Err(ClusterError::new(
            409,
            "not_leader",
            "直连网关操作所属的主控已让权",
        ))
    }

    pub(crate) async fn enter(&self) -> ClusterResult<tokio::sync::RwLockReadGuard<'_, ()>> {
        let permit = self.manager.gate_writes.read().await;
        self.check()?;
        Ok(permit)
    }
}

pub struct ClusterManager {
    pub repo: Arc<dyn NodeRepo>,
    cfg: ManagerConfig,
    hooks: Arc<dyn ManagerHooks>,
    clock: Arc<dyn LinkClock>,
    links: Mutex<BTreeMap<String, Arc<SshLink>>>,
    /// Last validated PG connection/credential fingerprint per attached node (`P1-3`).
    link_fingerprints: Mutex<BTreeMap<String, String>>,
    /// Per-node watcher task handles so stale/rolled-back links abort cleanly without leaking (`P1-3`).
    link_watchers: Mutex<BTreeMap<String, Vec<tokio::task::JoinHandle<()>>>>,
    /// Per-node attach serialization (`P1-2`): prevents `promote_to_leader`, `start`, and
    /// `health_tick` from racing across `repo.secrets()` awaits and binding bridges to a losing link.
    attach_locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per-slot relay serialization (`Round 20 P1-2`, `Round 21 P1-1`): synchronous per-slot mutex
    /// serializing liveness check, public/internal teardown (`drop_slot_relays`, `demote_relays`,
    /// `stop`, `detach_node_under_lock`, `rollback_failed_promotion`), Unix socket bind, and
    /// publication for each `vm_id`.
    /// Strict lock order: `node_attach_lock` -> `bridge_lock` | `slot_relay_lock` -> `links` ->
    /// `bridges` | `slot_relays` (`bridge_lock` and `slot_relay_lock` are never nested with each
    /// other; `prewarmed` is never nested with `links`, `bridges` or `slot_relays`).
    slot_relay_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    /// Per-node Docker bridge serialization (`Round 23 P1`): synchronous per-node mutex held across
    /// the leadership / epoch / winning-link checks, `docker.sock` bind, publication and teardown
    /// (`start_bridge_relay`, `heal_slot_bridges`, `demote_relays`, `stop`, rollback, detach,
    /// `remove`), so demotion drains every in-flight bridge bind before a successor color binds.
    bridge_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    bridges: Mutex<BTreeMap<String, Arc<SocketRelay>>>,
    slot_relays: Mutex<BTreeMap<String, SlotRelays>>,
    /// Host facts per connection (`hosts` WeakMap keyed by client) and per node (`hostFacts`).
    hosts: Mutex<BTreeMap<u64, NodeHost>>,
    host_facts: Mutex<BTreeMap<String, NodeHost>>,
    health: Mutex<BTreeMap<String, Health>>,
    /// `(conn_id, consecutive_transport_failures)` per node for self-healing wedged SSH links.
    health_failures: Mutex<BTreeMap<String, (u64, u32)>>,
    direct: Mutex<BTreeMap<String, DirectState>>,
    installs: Mutex<BTreeMap<String, InstallJob>>,
    /// Blue/green standby: SSH links dialled before activation, adopted by `attach` iff fingerprint matches.
    prewarmed: Mutex<BTreeMap<String, PrewarmedLink>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    gate_bin: Mutex<Option<PathBuf>>,
    gate_writes: tokio::sync::RwLock<()>,
    deferred_gates: Mutex<DeferredGateState>,
    /// Explicit leadership gate (AND-ed with `hooks.is_leader()`): prevents non-Leader processes
    /// from ever binding Docker or slot Unix relay sockets.
    leader: AtomicBool,
    /// Monotonic activation epoch bumped on every promotion/demotion so a failed promotion's
    /// rollback never tears down listeners belonging to a newer winning activation (`Round 20 P1-2`).
    activation_epoch: AtomicU64,
    #[cfg(test)]
    pre_slot_bind_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    after_slot_drop_remove_hook: Mutex<Option<AfterSlotDropRemoveHook>>,
    #[cfg(test)]
    before_slot_publish_hook: Mutex<Option<BeforeSlotPublishHook>>,
    #[cfg(test)]
    bridge_op_hook: Mutex<Option<BridgeOpHook>>,
}

impl ClusterManager {
    pub fn new(
        repo: Arc<dyn NodeRepo>,
        cfg: ManagerConfig,
        hooks: Arc<dyn ManagerHooks>,
    ) -> Arc<Self> {
        Self::with_clock(repo, cfg, hooks, Arc::new(SystemLinkClock))
    }

    pub fn with_clock(
        repo: Arc<dyn NodeRepo>,
        cfg: ManagerConfig,
        hooks: Arc<dyn ManagerHooks>,
        clock: Arc<dyn LinkClock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            repo,
            cfg,
            hooks,
            clock,
            links: Mutex::new(BTreeMap::new()),
            link_fingerprints: Mutex::new(BTreeMap::new()),
            link_watchers: Mutex::new(BTreeMap::new()),
            attach_locks: Mutex::new(BTreeMap::new()),
            slot_relay_locks: Mutex::new(BTreeMap::new()),
            bridge_locks: Mutex::new(BTreeMap::new()),
            bridges: Mutex::new(BTreeMap::new()),
            slot_relays: Mutex::new(BTreeMap::new()),
            hosts: Mutex::new(BTreeMap::new()),
            host_facts: Mutex::new(BTreeMap::new()),
            health: Mutex::new(BTreeMap::new()),
            health_failures: Mutex::new(BTreeMap::new()),
            direct: Mutex::new(BTreeMap::new()),
            installs: Mutex::new(BTreeMap::new()),
            prewarmed: Mutex::new(BTreeMap::new()),
            tasks: Mutex::new(Vec::new()),
            gate_bin: Mutex::new(None),
            gate_writes: tokio::sync::RwLock::new(()),
            deferred_gates: Mutex::new(DeferredGateState::default()),
            leader: AtomicBool::new(true),
            activation_epoch: AtomicU64::new(0),
            #[cfg(test)]
            pre_slot_bind_barrier: Mutex::new(None),
            #[cfg(test)]
            after_slot_drop_remove_hook: Mutex::new(None),
            #[cfg(test)]
            before_slot_publish_hook: Mutex::new(None),
            #[cfg(test)]
            bridge_op_hook: Mutex::new(None),
        })
    }

    fn node_attach_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.attach_locks
            .lock()
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn slot_relay_lock(&self, vm_id: &str) -> Arc<Mutex<()>> {
        self.slot_relay_locks
            .lock()
            .entry(vm_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn bridge_lock(&self, node_id: &str) -> Arc<Mutex<()>> {
        self.bridge_locks
            .lock()
            .entry(node_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Every node with a registered (possibly in-flight) or published Docker bridge. The two maps
    /// are snapshotted independently (never nested).
    fn bridge_node_ids(&self) -> std::collections::BTreeSet<String> {
        let mut ids: std::collections::BTreeSet<String> =
            self.bridge_locks.lock().keys().cloned().collect();
        ids.extend(self.bridges.lock().keys().cloned());
        ids
    }

    /// Remove and stop node `id`'s published Docker bridge while holding its bridge guard.
    /// `unlink` only takes effect for a listening relay (inode-checked in `SocketRelay::stop`).
    fn drop_bridge_locked(&self, id: &str, unlink: bool, guard: &BridgeGuard<'_>) {
        debug_assert_eq!(guard.node_id, id);
        if let Some(b) = self.bridges.lock().remove(id) {
            b.stop(unlink && b.snapshot().listening);
        }
    }

    /// True iff this manager holds leadership (both local flag and `ManagerHooks::is_leader`).
    pub fn is_leader(&self) -> bool {
        self.leader.load(Ordering::SeqCst) && self.hooks.is_leader()
    }

    fn is_leader_in(&self, epoch: u64) -> bool {
        self.is_leader() && self.activation_epoch.load(Ordering::SeqCst) == epoch
    }

    /// Update the local leadership flag (set `false` on standby boot or demotion before calling
    /// [`Self::demote_relays`]; set `true` or call [`Self::promote_to_leader`] on promotion).
    pub fn set_leader(&self, is_leader: bool) {
        self.leader.store(is_leader, Ordering::SeqCst);
    }

    fn require_leader(&self, what: &str) -> ClusterResult<()> {
        if self.is_leader() {
            Ok(())
        } else {
            Err(ClusterError::new(
                409,
                "not_leader",
                format!("仅 Leader 节点可执行{what}"),
            ))
        }
    }

    /// Bind and publish node `id`'s local Docker bridge (`docker.sock`) for the winning `link`.
    /// Serialized per node by `bridge_lock(id)` (`Round 23 P1`); returns `Ok(true)` only when a new
    /// bridge was bound and published.
    fn start_bridge_relay(
        &self,
        id: &str,
        link: &Arc<SshLink>,
        expected_epoch: Option<u64>,
    ) -> ClusterResult<bool> {
        self.bridge_test_point(id, "pre_guard");
        let block = self.bridge_lock(id);
        let guard = BridgeGuard::lock(&block, id);
        self.start_bridge_relay_locked(id, link, expected_epoch, &guard)
    }

    #[inline]
    fn bridge_test_point(&self, _id: &str, _stage: &'static str) {
        #[cfg(test)]
        {
            let hook = self.bridge_op_hook.lock().clone();
            if let Some(f) = hook {
                f(_id, _stage);
            }
        }
    }

    /// Body of [`Self::start_bridge_relay`]; the caller holds `bridge_lock(id)` so leadership,
    /// activation epoch and winning-link checks, the `docker.sock` bind (which unlinks whatever
    /// is at the path first) and publication are atomic with respect to `demote_relays`, `stop`,
    /// rollback, detach and `remove` (`Round 23 P1`).
    fn start_bridge_relay_locked(
        &self,
        id: &str,
        link: &Arc<SshLink>,
        expected_epoch: Option<u64>,
        guard: &BridgeGuard<'_>,
    ) -> ClusterResult<bool> {
        debug_assert_eq!(guard.node_id, id);
        let start_epoch = self.activation_epoch.load(Ordering::SeqCst);
        if expected_epoch.is_some_and(|ep| ep != start_epoch) {
            return Err(ClusterError::new(
                409,
                "not_leader",
                "Leader 提升过程中失去领导权",
            ));
        }
        if !self.is_leader() {
            return Ok(false);
        }
        // Always bind strictly to the current winning link in `self.links`.
        let Some(winning) = self.link(id) else {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        };
        if !Arc::ptr_eq(&winning, link) {
            return Ok(false);
        }
        let existing = self.bridges.lock().get(id).cloned();
        if let Some(existing) = existing {
            if existing.alive() {
                return Ok(false);
            }
            self.drop_bridge_locked(id, true, guard);
        }
        self.bridge_test_point(id, "pre_bind");
        // Final validation right before `bridge.start()`: binding unlinks the current
        // `docker.sock` path, so a demoted or superseded caller must never reach it.
        let still_valid = |me: &Self| {
            me.is_leader()
                && me.activation_epoch.load(Ordering::SeqCst) == start_epoch
                && me.link(id).is_some_and(|cur| Arc::ptr_eq(&cur, &winning))
        };
        if !still_valid(self) {
            return Ok(false);
        }
        let l2 = winning.clone();
        let conn: ConnSource = Arc::new(move || l2.conn());
        let bridge = SocketRelay::new(
            self.bridge_socket_path(id),
            SocketRelay::fixed_remote(vm2_slot::docker_engine::DOCKER_SOCKET_PATH),
            conn,
            true,
            None,
        );
        if let Err(e) = bridge.start() {
            bridge.stop(false);
            tracing::warn!(node = %id, "[cluster] bridge failed: {}", e.message);
            return Err(e);
        }
        // Publish under `links` -> `bridges` with the same validation, so a caller that lost
        // leadership mid-bind never leaves an orphan bridge listener behind.
        let (published, replaced) = {
            let links = self.links.lock();
            let mut bridges = self.bridges.lock();
            let ok = self.is_leader()
                && self.activation_epoch.load(Ordering::SeqCst) == start_epoch
                && links.get(id).is_some_and(|cur| Arc::ptr_eq(cur, &winning));
            if ok {
                (true, bridges.insert(id.to_string(), bridge.clone()))
            } else {
                (false, None)
            }
        };
        if let Some(old) = replaced {
            old.stop(false);
        }
        if !published {
            bridge.stop(true);
        }
        Ok(published)
    }

    /// Compute a SHA-256 connection/identity fingerprint for `node` (including its secrets and
    /// any jump-node chain metadata/secrets) so promotion never adopts a stale prewarmed SSH link
    /// after `blue` edited host/port/user/auth/credentials/jump node while `green` was warm (`P1-3`).
    async fn warm_node_fingerprint(
        &self,
        node: &NodeRecord,
        all_nodes: &[NodeRecord],
    ) -> Option<String> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        let mut feed_node = |n: &NodeRecord, secrets: &crate::repo::NodeSecrets| {
            let s_field = |k: &str| n.0.get(k).and_then(Value::as_str).unwrap_or("");
            h.update(n.id().as_bytes());
            h.update(b"\0");
            h.update(n.host().as_bytes());
            h.update(b"\0");
            h.update(n.port().to_le_bytes());
            h.update(b"\0");
            h.update(n.username().as_bytes());
            h.update(b"\0");
            h.update(n.auth_type().as_bytes());
            h.update(b"\0");
            h.update(s_field("host_key_alg").as_bytes());
            h.update(b"\0");
            h.update(n.host_key_sha256().unwrap_or_default().as_bytes());
            h.update(b"\0");
            h.update(n.jump_node_id().unwrap_or_default().as_bytes());
            h.update(b"\0");
            h.update(s_field("platform").as_bytes());
            h.update(b"\0");
            h.update(n.updated_at().as_bytes());
            h.update(b"\0");
            h.update(secrets.password.as_deref().unwrap_or("").as_bytes());
            h.update(b"\0");
            h.update(secrets.private_key.as_deref().unwrap_or("").as_bytes());
            h.update(b"\0");
            h.update(secrets.passphrase.as_deref().unwrap_or("").as_bytes());
            h.update(b"\x1e");
        };
        let secrets = self.repo.secrets(&node.id()).await.ok()??;
        feed_node(node, &secrets);
        // Walk jump-node chain (bounded to avoid cycles) so bastion edits invalidate warm links too.
        let mut cur_jump = node.jump_node_id();
        let mut hops = 0usize;
        while let Some(jid) = cur_jump
            && hops < 8
        {
            hops += 1;
            let Some(jn) = all_nodes.iter().find(|n| n.id() == jid) else {
                h.update(b"missing-jump:");
                h.update(jid.as_bytes());
                break;
            };
            let jsec = self.repo.secrets(&jid).await.ok()??;
            feed_node(jn, &jsec);
            cur_jump = jn.jump_node_id();
        }
        Some(hex::encode(h.finalize()))
    }

    async fn list_nodes_with_retry(&self, backoffs_ms: &[u64]) -> ClusterResult<Vec<NodeRecord>> {
        let mut attempt = 0usize;
        loop {
            match self.repo.list().await {
                Ok(nodes) => return Ok(nodes),
                Err(e) if attempt < backoffs_ms.len() => {
                    let delay = backoffs_ms[attempt];
                    attempt += 1;
                    tracing::warn!(
                        attempt,
                        delay_ms = delay,
                        error = %e.message,
                        "[cluster] transient PG node list error during promotion; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Tear down a node's existing link, watcher tasks, bridge, and slot relays while holding
    /// `node_attach_lock(id)` (used on stale/errored link replacement and failed-promotion rollback).
    async fn detach_node_under_lock(&self, id: &str, expected_link: Option<&Arc<SshLink>>) {
        let removed = {
            let mut links = self.links.lock();
            match links.get(id) {
                Some(cur) if expected_link.is_none_or(|exp| Arc::ptr_eq(cur, exp)) => {
                    links.remove(id)
                }
                _ => None,
            }
        };
        let Some(old_link) = removed else {
            return;
        };
        self.link_fingerprints.lock().remove(id);
        if let Some(handles) = self.link_watchers.lock().remove(id) {
            for h in handles {
                h.abort();
            }
        }
        old_link.stop();
        {
            let block = self.bridge_lock(id);
            let guard = BridgeGuard::lock(&block, id);
            self.drop_bridge_locked(id, true, &guard);
        }
        let slot_ids: Vec<String> = self
            .slot_relays
            .lock()
            .iter()
            .filter(|(_, r)| r.node_id == id)
            .map(|(vm, _)| vm.clone())
            .collect();
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let guard = SlotRelayGuard::lock(&slock, &vm);
            let should_drop = {
                let links = self.links.lock();
                let relays = self.slot_relays.lock();
                relays.get(&vm).is_some_and(|r| {
                    r.node_id == id
                        && (Arc::ptr_eq(&r.link, &old_link)
                            || links.get(id).is_none_or(|cur| !Arc::ptr_eq(&r.link, cur)))
                })
            };
            if should_drop {
                self.drop_slot_relays_locked(&vm, &guard);
            }
        }
    }

    /// Serialize per-node attachment across `promote_to_leader`, `start`, and `health_tick` so
    /// concurrent PG secret reads can never replace a winning `SshLink` or bind a bridge to a
    /// losing session (`P1-2`). Rechecks leadership and membership AFTER awaiting PG secrets.
    /// When `revalidate_existing` is true (promotion), also checks whether a retained link's PG
    /// connection/credential fingerprint changed or entered fatal `LinkState::Error` (`Round 20 P1-3`),
    /// replacing stale links cleanly before reuse. Returns `(link, newly_attached)`.
    async fn attach_node_serialized(
        self: &Arc<Self>,
        node: &NodeRecord,
        all_nodes: &[NodeRecord],
        require_leader: bool,
        bind_bridge: bool,
        revalidate_existing: bool,
    ) -> Option<(Arc<SshLink>, bool)> {
        let id = node.id();
        let lock = self.node_attach_lock(&id);
        let _guard = lock.lock().await;
        if require_leader && !self.is_leader() {
            return None;
        }
        if !revalidate_existing && let Some(existing) = self.link(&id) {
            return Some((existing, false));
        }
        let fp = self.warm_node_fingerprint(node, all_nodes).await;
        if require_leader && !self.is_leader() {
            return None;
        }
        if let Some(existing) = self.link(&id) {
            if !revalidate_existing {
                return Some((existing, false));
            }
            let prev_fp = self.link_fingerprints.lock().get(&id).cloned();
            let valid = existing.state() != LinkState::Error
                && fp
                    .as_deref()
                    .is_some_and(|cur| !cur.is_empty() && prev_fp.as_deref() == Some(cur));
            if valid {
                return Some((existing, false));
            }
            tracing::info!(
                node = %id,
                state = existing.state().as_str(),
                "[cluster] discarding stale or errored retained SSH link on promotion; redialing from current PG config"
            );
            self.detach_node_under_lock(&id, Some(&existing)).await;
        }
        let (link, inserted) = self.attach_with_fingerprint(node, fp.as_deref(), bind_bridge);
        Some((link, inserted))
    }

    /// Roll back partial bridges, slot relays, and newly attached links from a failed promotion
    /// attempt ONLY if `my_epoch` is still the active epoch (never touching listeners owned by a
    /// newer winning activation, `Round 20 P1-2 / P1-3`).
    async fn rollback_failed_promotion(
        &self,
        my_epoch: u64,
        newly_attached: &[(String, Arc<SshLink>)],
    ) {
        let rollback_epoch = my_epoch + 1;
        if self
            .activation_epoch
            .compare_exchange(
                my_epoch,
                rollback_epoch,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        self.set_leader(false);
        drop(self.gate_writes.write().await);
        // Drain every registered (possibly in-flight) or published Docker bridge (`Round 23 P1`).
        for id in self.bridge_node_ids() {
            let lock = self.node_attach_lock(&id);
            let _attach = lock.lock().await;
            let block = self.bridge_lock(&id);
            let guard = BridgeGuard::lock(&block, &id);
            if !self.is_leader() {
                self.drop_bridge_locked(&id, true, &guard);
            }
        }
        let mut slot_ids: std::collections::BTreeSet<String> =
            self.slot_relay_locks.lock().keys().cloned().collect();
        slot_ids.extend(self.slot_relays.lock().keys().cloned());
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let guard = SlotRelayGuard::lock(&slock, &vm);
            let should_drop = self
                .slot_relays
                .lock()
                .get(&vm)
                .is_some_and(|r| r.activation_epoch <= rollback_epoch || !self.is_leader());
            if should_drop {
                self.drop_slot_relays_locked(&vm, &guard);
            }
        }
        for (id, link) in newly_attached {
            let lock = self.node_attach_lock(id);
            let _guard = lock.lock().await;
            if !self.is_leader() {
                self.detach_node_under_lock(id, Some(link)).await;
            }
        }
    }

    /// Promote this manager to Leader: enable relay binding, load/adopt all stored & prewarmed
    /// cluster nodes into `self.links` from a SINGLE validated PG node list (retrying transient
    /// PG errors within activation budget, invalidating stale/fatal warm or retained links via
    /// fingerprint), start Docker bridge relays, and restore slot kernel/worker relays AFTER all
    /// nodes attach. Any required bridge or slot relay bind failure unwinds all partial listeners
    /// and newly attached links and returns `Err` so `SIGUSR2` never acknowledges a broken
    /// activation (`P1-1`, `Round 20 P1-2 / P1-3`).
    pub async fn promote_to_leader(self: &Arc<Self>) -> ClusterResult<()> {
        let my_epoch = self.activation_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.set_leader(true);
        self.require_leader("Leader 提升与中继绑定")?;
        let nodes = match self.list_nodes_with_retry(&[150, 350, 750]).await {
            Ok(n) => n,
            Err(e) => {
                self.rollback_failed_promotion(my_epoch, &[]).await;
                return Err(e);
            }
        };
        let mut winning_links: Vec<(String, Arc<SshLink>)> = Vec::with_capacity(nodes.len());
        let mut newly_attached: Vec<(String, Arc<SshLink>)> = Vec::new();
        for node in &nodes {
            if let Some((link, inserted)) = self
                .attach_node_serialized(node, &nodes, true, false, true)
                .await
            {
                if inserted {
                    newly_attached.push((node.id(), link.clone()));
                }
                winning_links.push((node.id(), link));
            }
        }
        if !self.is_leader() || self.activation_epoch.load(Ordering::Acquire) != my_epoch {
            self.rollback_failed_promotion(my_epoch, &newly_attached)
                .await;
            return Err(ClusterError::new(
                409,
                "not_leader",
                "Leader 提升过程中失去领导权",
            ));
        }
        // Drop any prewarmed links for nodes that were deleted from PG while Standby.
        for orphan in std::mem::take(&mut *self.prewarmed.lock()).into_values() {
            orphan.link.stop();
        }
        for (id, link) in winning_links {
            let step_res = {
                let lock = self.node_attach_lock(&id);
                let _guard = lock.lock().await;
                // Epoch is rechecked under `bridge_lock(id)` inside `start_bridge_relay`.
                self.start_bridge_relay(&id, &link, Some(my_epoch))
                    .map(|_| ())
            };
            if let Err(e) = step_res {
                self.rollback_failed_promotion(my_epoch, &newly_attached)
                    .await;
                return Err(e);
            }
        }
        if let Err(e) = self
            .restore_slot_relays_for(&nodes, true, Some(my_epoch))
            .await
        {
            self.rollback_failed_promotion(my_epoch, &newly_attached)
                .await;
            return Err(e);
        }
        Ok(())
    }

    /// Close admission before waiting for already submitted SSH/Docker and PG writes.
    /// The bootstrap flock must remain held until this barrier completes.
    pub async fn demote(&self, unlink: bool) {
        self.demote_relays(unlink);
        drop(self.gate_writes.write().await);
    }

    /// Demote from Leader (e.g. `SIGUSR1` standby handover): stop and drop all local Docker and
    /// slot relay listeners while keeping SSH links alive, draining any in-flight per-node Docker
    /// bridge and per-slot relay bind / restart / teardown before returning ownership to the
    /// successor color (`Round 22 P1`, `Round 23 P1`).
    fn demote_relays(&self, unlink: bool) {
        let demote_epoch = self.activation_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_leader(false);
        // Snapshot `bridge_locks` and `bridges` independently (never nested), then take each
        // per-node bridge guard so no in-flight `docker.sock` bind can outlive demotion.
        for id in self.bridge_node_ids() {
            let block = self.bridge_lock(&id);
            let guard = BridgeGuard::lock(&block, &id);
            self.drop_bridge_locked(&id, unlink, &guard);
        }
        // Snapshot `slot_relay_locks` and `slot_relays` independently (never nested) so every
        // active/in-flight bind or teardown on any slot drains before demotion finishes.
        let mut slot_ids: std::collections::BTreeSet<String> =
            self.slot_relay_locks.lock().keys().cloned().collect();
        slot_ids.extend(self.slot_relays.lock().keys().cloned());
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let _guard = slock.lock();
            let removed = {
                let mut relays = self.slot_relays.lock();
                if relays
                    .get(&vm)
                    .is_some_and(|r| r.activation_epoch <= demote_epoch || !self.is_leader())
                {
                    relays.remove(&vm)
                } else {
                    None
                }
            };
            if let Some(r) = removed {
                r.kernel.stop(unlink && r.kernel.snapshot().listening);
                r.worker.stop(unlink && r.worker.snapshot().listening);
            }
        }
    }

    fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    /// `start()`: attach every stored node (idempotent for already-attached IDs). The periodic
    /// health / direct-probe loops are registered on vm2-jobs by the caller ([`Self::health_tick`],
    /// [`Self::direct_tick`]).
    pub async fn start(self: &Arc<Self>) -> ClusterResult<()> {
        let nodes = self.repo.list().await?;
        for node in &nodes {
            let _ = self
                .attach_node_serialized(node, &nodes, false, true, false)
                .await;
        }
        for orphan in std::mem::take(&mut *self.prewarmed.lock()).into_values() {
            orphan.link.stop();
        }
        Ok(())
    }

    pub async fn stop(&self, unlink: bool) {
        self.activation_epoch.fetch_add(1, Ordering::AcqRel);
        self.set_leader(false);
        drop(self.gate_writes.write().await);
        for t in self.tasks.lock().drain(..) {
            t.abort();
        }
        for handles in std::mem::take(&mut *self.link_watchers.lock()).into_values() {
            for h in handles {
                h.abort();
            }
        }
        for l in std::mem::take(&mut *self.links.lock()).into_values() {
            l.stop();
        }
        self.link_fingerprints.lock().clear();
        for w in std::mem::take(&mut *self.prewarmed.lock()).into_values() {
            w.link.stop();
        }
        for id in self.bridge_node_ids() {
            let block = self.bridge_lock(&id);
            let guard = BridgeGuard::lock(&block, &id);
            self.drop_bridge_locked(&id, unlink, &guard);
        }
        let mut slot_ids: std::collections::BTreeSet<String> =
            self.slot_relay_locks.lock().keys().cloned().collect();
        slot_ids.extend(self.slot_relays.lock().keys().cloned());
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let _guard = slock.lock();
            if let Some(r) = self.slot_relays.lock().remove(&vm) {
                r.kernel.stop(unlink && r.kernel.snapshot().listening);
                r.worker.stop(unlink && r.worker.snapshot().listening);
            }
        }
        self.attach_locks.lock().clear();
        self.slot_relay_locks.lock().clear();
        self.bridge_locks.lock().clear();
        self.direct.lock().clear();
    }

    pub fn bridge_socket_path(&self, id: &str) -> PathBuf {
        self.cfg.socket_dir.join(id).join("docker.sock")
    }

    pub fn slot_relay_paths(&self, node_id: &str, vm_id: &str) -> (PathBuf, PathBuf) {
        let d = self.cfg.socket_dir.join(node_id).join("slots").join(vm_id);
        (d.join("kernel.sock"), d.join("worker.sock"))
    }

    fn connector(self: &Arc<Self>, id: &str) -> crate::ssh::link::Connector {
        let me = Arc::downgrade(self);
        let id = id.to_string();
        Arc::new(move || -> ConnectFut {
            let me = me.clone();
            let id = id.clone();
            Box::pin(async move {
                let Some(m) = me.upgrade() else {
                    return Err(ClusterError::new(
                        503,
                        "cluster_unavailable",
                        "集群未初始化",
                    ));
                };
                let target = m.target_for(&id).await?;
                let (s, hk) = connect_ssh(target).await?;
                Ok(Conn::new(s, hk))
            })
        })
    }

    fn attach(self: &Arc<Self>, node: &NodeRecord) {
        let _ = self.attach_with_fingerprint(node, None, true);
    }

    fn attach_with_fingerprint(
        self: &Arc<Self>,
        node: &NodeRecord,
        current_fp: Option<&str>,
        bind_bridge: bool,
    ) -> (Arc<SshLink>, bool) {
        let id = node.id();
        // Round 20 P1-1: NEVER nest `self.links` and `self.prewarmed` locks! Acquire and release
        // each lock independently to guarantee zero lock-order inversion with `prewarm_ready`.
        if let Some(existing) = self.links.lock().get(&id).cloned() {
            return (existing, false);
        }
        let warm = self.prewarmed.lock().remove(&id);
        let adopted_link = match warm {
            Some(w)
                if w.link.state() != LinkState::Error
                    && current_fp.is_some_and(|fp| !fp.is_empty() && fp == w.fingerprint) =>
            {
                Some(w.link)
            }
            Some(stale) => {
                tracing::info!(
                    node = %id,
                    state = stale.link.state().as_str(),
                    "[cluster] discarding stale or errored warm SSH link; redialing from current PG config"
                );
                stale.link.stop();
                None
            }
            None => None,
        };
        let was_warm = adopted_link.is_some();
        let candidate = adopted_link
            .unwrap_or_else(|| SshLink::new(&id, self.connector(&id), self.clock.clone()));
        let (link, inserted) = {
            let mut links = self.links.lock();
            if let Some(existing) = links.get(&id).cloned() {
                (existing, false)
            } else {
                links.insert(id.clone(), candidate.clone());
                (candidate.clone(), true)
            }
        };
        if !inserted {
            candidate.stop();
            return (link, false);
        }
        if let Some(fp) = current_fp.filter(|s| !s.is_empty()) {
            self.link_fingerprints
                .lock()
                .insert(id.clone(), fp.to_owned());
        } else {
            self.link_fingerprints.lock().remove(&id);
        }
        // Strict Leader-only relay binding: standby instances never bind local relay sockets.
        if bind_bridge && self.is_leader() {
            let _ = self.start_bridge_relay(&id, &link, None);
        }
        // State hook: health + gate on ready, clear health otherwise (`onState`).
        let me = Arc::downgrade(self);
        let mut rx = link.subscribe();
        let nid = id.clone();
        let t = tokio::spawn(async move {
            let mut ssh_was_ready = false;
            while rx.changed().await.is_ok() {
                let st = *rx.borrow_and_update();
                let Some(m) = me.upgrade() else { return };
                tracing::info!(target: "cluster", "{}", json!({"event": "cluster-link", "node": nid, "state": st.as_str()}));
                if st == LinkState::Ready {
                    let epoch = m.activation_epoch.load(Ordering::SeqCst);
                    let _ = m.remote_host(&nid).await;
                    m.check_health(&nid).await;
                    // A reconnect keeps a healthy direct link's gate as it is (`onState`).
                    if m.is_leader_in(epoch) && (!ssh_was_ready || !m.direct_healthy(&nid)) {
                        m.ensure_watcher_gate(&nid, epoch).await;
                    }
                    ssh_was_ready = true;
                } else {
                    m.health.lock().remove(&nid);
                    m.health_failures.lock().remove(&nid);
                }
                m.hooks.link_state(&nid, st);
            }
        });
        let mut node_handles = vec![t];
        if !was_warm {
            link.start();
        } else if link.state() != LinkState::Idle {
            // A pre-dialled link may already be up: replay its state so health, gate and the
            // link-state hook run now (`_attach` → `onState(link.state)`).
            let me = Arc::downgrade(self);
            let nid = id.clone();
            let st = link.state();
            let t = tokio::spawn(async move {
                let Some(m) = me.upgrade() else { return };
                if st == LinkState::Ready {
                    let epoch = m.activation_epoch.load(Ordering::SeqCst);
                    let _ = m.remote_host(&nid).await;
                    m.check_health(&nid).await;
                    if m.is_leader_in(epoch) {
                        m.ensure_watcher_gate(&nid, epoch).await;
                    }
                }
                m.hooks.link_state(&nid, st);
            });
            node_handles.push(t);
        }
        self.link_watchers
            .lock()
            .entry(id)
            .or_default()
            .extend(node_handles);
        (link, true)
    }

    /// `prewarmLinks()` (blue/green standby): dial every node's SSH link ahead of activation.
    /// Only the links — no relays, gates, health checks, timers or state writes; `start()` /
    /// `promote_to_leader()` adopts them iff their connection/credential fingerprint still matches.
    pub async fn prewarm_links(self: &Arc<Self>) -> ClusterResult<()> {
        let nodes = self.repo.list().await?;
        for node in &nodes {
            let id = node.id();
            let already_linked = self.links.lock().contains_key(&id);
            let already_prewarmed = self.prewarmed.lock().contains_key(&id);
            if already_linked || already_prewarmed {
                continue;
            }
            let fp = self
                .warm_node_fingerprint(node, &nodes)
                .await
                .unwrap_or_default();
            let link = SshLink::new(&id, self.connector(&id), self.clock.clone());
            self.prewarmed.lock().insert(
                id,
                PrewarmedLink {
                    link: link.clone(),
                    fingerprint: fp,
                },
            );
            link.start();
        }
        Ok(())
    }

    /// `prewarmReady({ timeoutMs, pollMs })` → `(ready, total)` once every pre-dialled link is
    /// ready or at the timeout.
    pub async fn prewarm_ready(&self, timeout: Duration, poll: Duration) -> (usize, usize) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Round 20 P1-1: Snapshot `prewarmed` and `links` independently (never holding both
            // locks simultaneously) so `prewarm_ready` cannot deadlock with `attach_with_fingerprint`.
            let mut links: Vec<Arc<SshLink>> = self
                .prewarmed
                .lock()
                .values()
                .map(|w| w.link.clone())
                .collect();
            links.extend(self.links.lock().values().cloned());
            let ready = links
                .iter()
                .filter(|l| l.state() == LinkState::Ready)
                .count();
            if ready == links.len() || tokio::time::Instant::now() >= deadline {
                return (ready, links.len());
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn jump_sock(
        &self,
        jump: Option<&str>,
        host: &str,
        port: u16,
    ) -> ClusterResult<Option<BoxIo>> {
        let Some(j) = jump else { return Ok(None) };
        let link = self
            .links
            .lock()
            .get(j)
            .cloned()
            .ok_or_else(|| ClusterError::new(400, "invalid_jump", "跳板节点不存在"))?;
        let conn = link
            .conn()
            .ok_or_else(|| ClusterError::new(503, "jump_not_ready", "跳板节点未连接"))?;
        Ok(Some(forward_out(&*conn.session, host, port).await?))
    }

    async fn target_for(&self, id: &str) -> ClusterResult<ConnectTarget> {
        let node = self.repo.get(id).await?;
        let secrets = self.repo.secrets(id).await?;
        let (Some(node), Some(secrets)) = (node, secrets) else {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        };
        let creds = Credentials {
            username: node.username(),
            auth_type: node.auth_type(),
            password: secrets.password,
            private_key: secrets.private_key,
            passphrase: secrets.passphrase,
        };
        let mut t = ConnectTarget::new(&node.host(), node.port(), creds, node.host_key_sha256());
        t.sock = self
            .jump_sock(node.jump_node_id().as_deref(), &node.host(), node.port())
            .await?;
        Ok(t)
    }

    pub fn link(&self, id: &str) -> Option<Arc<SshLink>> {
        self.links.lock().get(id).cloned()
    }

    /// `client(id)`: the ready connection or 409 `node_not_ready`.
    pub fn conn(&self, id: &str) -> ClusterResult<Conn> {
        let link = self
            .link(id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        link.conn().ok_or_else(|| {
            ClusterError::new(
                409,
                "node_not_ready",
                format!("节点未连接（{}）", link.state().as_str()),
            )
        })
    }

    /// `nodePlatform(id)` from the last known host facts, without a repo round trip
    /// (`linux` when unknown, like Node).
    pub fn cached_platform(&self, id: &str) -> String {
        match self.host_facts.lock().get(id) {
            Some(h) if h.platform == "darwin" => "darwin".into(),
            _ => "linux".into(),
        }
    }

    pub fn link_ready(&self, id: &str) -> bool {
        self.link(id).is_some_and(|l| l.state() == LinkState::Ready)
    }

    /// `remoteHost(id)`: SSH user facts, cached per live connection.
    pub async fn remote_host(&self, id: &str) -> ClusterResult<NodeHost> {
        let conn = self.conn(id)?;
        let key = conn.session.conn_id();
        if let Some(h) = self.hosts.lock().get(&key).cloned() {
            return Ok(h);
        }
        let h = read_node_host(&*conn.session).await?;
        self.hosts.lock().insert(key, h.clone());
        self.learn_host(id, &h).await;
        Ok(h)
    }

    async fn learn_host(&self, id: &str, h: &NodeHost) {
        if self.repo.get(id).await.ok().flatten().is_none() {
            return;
        }
        self.host_facts.lock().insert(id.to_string(), h.clone());
        if self.node_platform(id).await != h.platform && self.is_leader() {
            let _ = self.repo.set_platform(id, &h.platform).await;
        }
    }

    /// `nodePlatform(id)`: `linux` unless the stored platform is `darwin`.
    pub async fn node_platform(&self, id: &str) -> String {
        match self.repo.platform(id).await {
            Ok(Some(p)) if p == "darwin" => "darwin".into(),
            _ => "linux".into(),
        }
    }

    /// `assertLinuxNode(id, what)`.
    pub async fn assert_linux_node(&self, id: &str, what: &str) -> ClusterResult<()> {
        if self.node_platform(id).await == "darwin" {
            return Err(ClusterError::new(
                409,
                "native_node_unsupported",
                format!("macOS 原生节点不支持{what}"),
            ));
        }
        Ok(())
    }

    pub fn node_host_facts(&self, id: &str) -> Option<NodeHost> {
        self.host_facts.lock().get(id).cloned()
    }

    /// `docker(id)`: the node's Engine client.
    pub async fn docker(
        &self,
        id: &str,
    ) -> ClusterResult<vm2_slot::docker_engine::Engine<crate::docker_ssh::SshDockerConnector>> {
        self.assert_linux_node(id, "Docker 操作").await?;
        let conn = self.conn(id)?;
        Ok(node_engine(&conn, &self.public_ip_of(id).await))
    }

    async fn public_ip_of(&self, id: &str) -> String {
        self.repo
            .get(id)
            .await
            .ok()
            .flatten()
            .map(|n| n.host())
            .unwrap_or_default()
    }

    /// `nodeHostMemory(id)`: `{ total, available, at }` bytes from the last health probe.
    pub fn node_host_memory(&self, id: &str) -> Option<(f64, f64, i64)> {
        let h = self.health.lock().get(id).cloned()?;
        let host = h.host?;
        let total = host.get("mem_total")?.as_f64()?;
        let used = host.get("mem_used")?.as_f64()?;
        (total > 0.0).then_some((total, (total - used).max(0.0), h.checked_at_ms))
    }

    pub fn health_of(&self, id: &str) -> Option<Health> {
        self.health.lock().get(id).cloned()
    }

    /// `_healthView(id)`: an old success no longer vouches for the node.
    pub fn health_view(&self, id: &str) -> Option<Value> {
        let h = self.health.lock().get(id).cloned()?;
        let mut v = json!({
            "latency_ms": h.latency_ms,
            "docker": h.docker,
            "containers": h.containers,
            "host": h.host,
            "checked_at": vm2_slot::util::iso_from_ms(h.checked_at_ms),
        });
        let ok = h.docker.get("ok").and_then(Value::as_bool) == Some(true);
        if self.now() - h.checked_at_ms > HEALTH_STALE_MS && ok {
            v["stale"] = json!(true);
            let mut d = h.docker.clone();
            d["ok"] = json!(false);
            d["error"] = json!(format!(
                "健康检查已过期（上次成功 {}）",
                hhmmss_local(h.checked_at_ms)
            ));
            d["stale"] = json!(true);
            v["docker"] = d;
        }
        Some(v)
    }

    /// `_checkHealth(id)` (one run per node at a time is the caller's job-runner single-flight).
    pub async fn check_health(&self, id: &str) {
        let Some(link) = self.link(id) else { return };
        let Some(conn) = link.conn() else { return };
        let conn_id = conn.session.conn_id();
        let transport_ok = tokio::time::timeout(
            Duration::from_millis(HEALTH_DEADLINE_MS),
            self.collect_health(id, &link, conn),
        )
        .await
        .unwrap_or_default();
        self.record_health_probe_outcome(id, &link, conn_id, transport_ok);
    }

    fn record_health_probe_outcome(
        &self,
        id: &str,
        link: &Arc<SshLink>,
        conn_id: u64,
        transport_ok: bool,
    ) {
        if link.conn().map(|c| c.session.conn_id()) != Some(conn_id) {
            return;
        }
        if transport_ok {
            self.health_failures.lock().remove(id);
            return;
        }
        let strikes = {
            let mut g = self.health_failures.lock();
            let entry = g.entry(id.to_string()).or_insert((conn_id, 0));
            if entry.0 != conn_id {
                *entry = (conn_id, 1);
            } else {
                entry.1 = entry.1.saturating_add(1);
            }
            entry.1
        };
        if strikes >= HEALTH_RECONNECT_STRIKES && self.is_leader() {
            self.health_failures.lock().remove(id);
            if link.conn().map(|c| c.session.conn_id()) == Some(conn_id) {
                tracing::warn!(
                    target: "cluster",
                    node = %id,
                    conn_id,
                    strikes,
                    "[cluster] health watchdog detected wedged SSH session; forcing reconnect"
                );
                link.reconnect();
            }
        }
    }

    /// Returns `true` when the SSH transport itself answered cleanly (even if `dockerd` is not
    /// installed on the node yet), or `false` when the SSH session / local relay bridge timed out
    /// or failed at the transport layer.
    async fn collect_health(&self, id: &str, link: &Arc<SshLink>, conn: Conn) -> bool {
        let t0 = std::time::Instant::now();
        let mut latency = None;
        match crate::ssh::bridge::connect_unix_socket(
            &*conn.session,
            &conn.bridges,
            vm2_slot::docker_engine::DOCKER_SOCKET_PATH,
            crate::ssh::bridge::UnixOpts {
                docker: true,
                ..Default::default()
            },
        )
        .await
        {
            Ok(s) => {
                latency = Some(t0.elapsed());
                drop(s);
            }
            Err(e) if e.code == "streamlocal_failed" => latency = Some(t0.elapsed()),
            Err(_) => {}
        }
        let host_cmd = crate::node_host::node_host_command();
        let host_read = exec_collect(
            &*conn.session,
            &host_cmd,
            Duration::from_millis(crate::node_host::NODE_HOST_TIMEOUT_MS),
            1 << 20,
        );
        let docker_fut = self.docker_health(id, &conn);
        let (host_out, (docker, containers)) = tokio::join!(host_read, docker_fut);
        let host_exec_ok = host_out.is_ok();
        let docker_transport_wedged = docker.get("ok").and_then(Value::as_bool) != Some(true)
            && (matches!(
                docker.get("code").and_then(Value::as_str),
                Some(
                    "engine_timeout"
                        | "exec_timeout"
                        | "bridge_wait_timeout"
                        | "bridge_busy"
                        | "bridge_link_closed"
                        | "ssh_closed"
                )
            ) || (docker.get("stage").and_then(Value::as_str) == Some("relay")
                && docker.get("code").and_then(Value::as_str) != Some("relay_not_listening")));
        let transport_ok = host_exec_ok && !docker_transport_wedged;
        let host = host_out
            .ok()
            .filter(|r| r.code == Some(0))
            .and_then(|r| crate::node_host::parse_node_stats(&r.stdout));
        // A result from a connection that has since been replaced must not overwrite the new one.
        if link.conn().map(|c| c.session.conn_id()) != Some(conn.session.conn_id()) {
            return true;
        }
        self.health.lock().insert(
            id.to_string(),
            Health {
                latency_ms: latency
                    .map(|d| crate::ssh::backoff::js_round(d.as_secs_f64() * 1000.0) as i64),
                docker,
                containers,
                host,
                checked_at_ms: self.now(),
            },
        );
        transport_ok
    }

    /// `_dockerHealth`: both the management API and the local relay socket must answer.
    async fn docker_health(&self, id: &str, conn: &Conn) -> (Value, Value) {
        let engine = node_engine(conn, "");
        let info = match engine
            .request("GET", "/info", None, Duration::from_secs(15))
            .await
        {
            Ok(r) if r.status == 200 => r,
            Ok(r) => {
                let msg = vm2_slot::docker_engine::docker_message(&r);
                return (
                    json!({"ok": false, "error": msg, "stage": "api", "code": "docker_api_error"}),
                    Value::Null,
                );
            }
            Err(e) => {
                return (
                    json!({"ok": false, "error": e.message, "stage": "api", "code": e.code}),
                    Value::Null,
                );
            }
        };
        let doc: Value = serde_json::from_slice(&info.body).unwrap_or(Value::Null);
        let containers =
            json!({"total": doc.get("Containers"), "running": doc.get("ContainersRunning")});
        let bridge = self.bridges.lock().get(id).cloned();
        if let Some(b) = bridge {
            let err = if !b.alive() {
                Some((
                    "relay_not_listening",
                    b.snapshot()
                        .error
                        .unwrap_or_else(|| "本地 Docker 中继未监听".into()),
                ))
            } else {
                let local = vm2_slot::docker_engine::Engine::unix(&self.bridge_socket_path(id), "");
                match local.ping().await {
                    Ok(()) => None,
                    Err(e) => Some((e.code, e.message)),
                }
            };
            if let Some((code, msg)) = err {
                return (
                    json!({"ok": false, "error": format!("Docker CLI 中继不可用：{msg}"), "stage": "relay", "code": code, "containers": containers}),
                    containers,
                );
            }
        }
        let transport = conn
            .bridges
            .transport_of(vm2_slot::docker_engine::DOCKER_SOCKET_PATH, true)
            .map(|t| t.name());
        (
            json!({"ok": true, "error": null, "transport": transport}),
            containers,
        )
    }

    /// Periodic health over every link (job `cluster-health`, 30 s). When running as Leader,
    /// reconciles any unattached PG nodes AND retries missing or dead Docker bridges / slot
    /// relays even on already-attached nodes (`P1-1`, `P1-2`).
    pub async fn health_tick(self: &Arc<Self>) {
        if self.is_leader()
            && let Ok(nodes) = self.repo.list().await
        {
            for node in &nodes {
                let id = node.id();
                let Some((link, _)) = self
                    .attach_node_serialized(node, &nodes, true, false, false)
                    .await
                else {
                    continue;
                };
                if !self.is_leader() {
                    break;
                }
                let bridge_alive = self.bridges.lock().get(&id).is_some_and(|b| b.alive());
                if !bridge_alive {
                    let lock = self.node_attach_lock(&id);
                    let _guard = lock.lock().await;
                    let _ = self.start_bridge_relay(&id, &link, None);
                }
            }
            if self.is_leader() {
                let _ = self.restore_slot_relays_for(&nodes, false, None).await;
            }
        }
        let ids: Vec<String> = self.links.lock().keys().cloned().collect();
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let this = Arc::clone(self);
            set.spawn(async move {
                this.check_health(&id).await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    // -- direct links -------------------------------------------------------

    fn direct_patch(&self, id: &str, f: impl FnOnce(&mut DirectState)) {
        f(self.direct.lock().entry(id.to_string()).or_default());
    }

    pub fn direct_healthy(&self, id: &str) -> bool {
        let g = self.direct.lock();
        g.get(id).is_some_and(|s| {
            s.error.is_none()
                && s.checked_at_ms
                    .is_some_and(|c| self.now() - c < DIRECT_PROBE_FRESH_MS)
        })
    }

    /// `_probeDirect(id)`: a good answer lifts the SSH fallback early, a bad one starts it.
    pub async fn probe_direct(&self, id: &str) {
        let Ok(Some(cfg)) = self.repo.direct_link(id).await else {
            return;
        };
        if cfg.cert_sha256.is_none() {
            return;
        }
        let r = direct::ping_gate(&cfg, Duration::from_millis(direct::GATE_DIAL_TIMEOUT_MS)).await;
        if self.repo.direct_link(id).await.ok().flatten().as_ref() != Some(&cfg) {
            return;
        }
        let now = self.now();
        self.direct_patch(id, |s| {
            match r {
                Ok(ms) => {
                    s.latency_ms = Some(crate::ssh::backoff::js_round(ms) as i64);
                    s.error = None;
                    s.down_until_ms = 0;
                }
                Err(e) => {
                    s.latency_ms = None;
                    s.error = Some(e.code);
                    s.down_until_ms = now + DIRECT_LINK_BACKOFF_MS;
                }
            }
            s.checked_at_ms = Some(now);
        });
    }

    /// Job `cluster-direct-probe` (5 s).
    pub async fn direct_tick(self: &Arc<Self>) {
        let ids: Vec<String> = self.links.lock().keys().cloned().collect();
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let this = Arc::clone(self);
            set.spawn(async move {
                this.probe_direct(&id).await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// `_dialDirect(nodeId, vmId, kind)`: a ready gate stream, or `None` for the SSH path.
    pub async fn dial_direct(&self, node_id: &str, vm_id: &str, kind: &str) -> Option<BoxIo> {
        let link = self.link(node_id)?;
        if link.state() == LinkState::Error {
            return None;
        }
        let cfg = self.repo.direct_link(node_id).await.ok().flatten()?;
        cfg.cert_sha256.as_ref()?;
        if self
            .direct
            .lock()
            .get(node_id)
            .is_some_and(|s| s.down_until_ms > self.now())
        {
            return None;
        }
        match direct::dial_gate(
            &cfg,
            vm_id,
            kind,
            Duration::from_millis(direct::GATE_DIAL_TIMEOUT_MS),
        )
        .await
        {
            Ok(s) => {
                let same_link = self.link(node_id).is_some_and(|l| Arc::ptr_eq(&l, &link));
                let st = link.state();
                if !same_link || st == LinkState::Idle || st == LinkState::Error {
                    return None;
                }
                Some(Box::new(s))
            }
            Err((stage, e)) => {
                // A missing slot socket is not a link fault; bad requests are per call.
                if e.code != "gate_no_socket" && e.code != "gate_bad_request" {
                    let now = self.now();
                    self.direct_patch(node_id, |s| {
                        s.error = Some(e.code.clone());
                        s.down_until_ms = now + DIRECT_LINK_BACKOFF_MS;
                    });
                    tracing::warn!(
                        "[cluster] direct link {node_id} unavailable ({}), using ssh",
                        e.code
                    );
                }
                let _ = stage == GateStage::AfterPreface;
                None
            }
        }
    }

    /// `gateBin`: [`crate::gate::resolve_gate_bin`] of `KIN_CLUSTER_GATE_BIN` and the working
    /// directory; [`Self::set_gate_bin`] overrides it.
    pub fn gate_bin(&self) -> PathBuf {
        if let Some(p) = self.gate_bin.lock().clone() {
            return p;
        }
        crate::gate::resolve_gate_bin(
            std::env::var("KIN_CLUSTER_GATE_BIN").ok().as_deref(),
            &std::env::current_dir().unwrap_or_default(),
        )
    }

    pub fn set_gate_bin(&self, path: PathBuf) {
        *self.gate_bin.lock() = Some(path);
    }

    /// `_directConfigMatches(id, config)`.
    async fn direct_config_matches(&self, id: &str, cfg: &direct::GateLink) -> bool {
        matches!(self.repo.direct_link(id).await, Ok(Some(cur)) if cur == *cfg)
    }

    /// `_ensureGate(id, { strict })`: (re)create the node's kin-slot-gate when a direct link is
    /// configured and the link is up, then pin the certificate it serves
    /// ([`crate::gate::ensure_node_gate`]). During a blue/green overlap a changed gate is not
    /// recreated: the node is remembered and [`Self::run_deferred_gates`] retries it.
    pub async fn ensure_gate(&self, id: &str, strict: bool) -> ClusterResult<()> {
        let epoch = self.activation_epoch.load(Ordering::SeqCst);
        self.ensure_gate_in(id, strict, epoch).await
    }

    async fn ensure_watcher_gate(&self, id: &str, epoch: u64) {
        if let Err(e) = self.ensure_gate_in(id, false, epoch).await {
            tracing::warn!(target: "cluster", "[cluster] gate watcher on {id}: {}", e.message);
        }
    }

    async fn ensure_gate_in(&self, id: &str, strict: bool, epoch: u64) -> ClusterResult<()> {
        self.ensure_gate_with(id, strict, epoch, |conn, cfg, overlap| async move {
            let host = self.remote_host(id).await?;
            if !self.is_leader_in(epoch) {
                return Ok(None);
            }
            let docker = crate::docker_ssh::node_engine(&conn, &self.cfg.public_ip);
            let bin_path = self.gate_bin();
            let binary = std::fs::read(&bin_path).ok();
            let gate_bin = bin_path.to_string_lossy().to_string();
            let env = crate::gate::GateEnv {
                authority: GateEpoch {
                    manager: self,
                    epoch,
                },
                binary: binary.as_deref(),
                gate_bin: &gate_bin,
                overlap,
                rng: &crate::remote_fs::OsRng,
                cert_wait: Duration::from_millis(crate::gate::CERT_WAIT_MS),
            };
            crate::gate::ensure_node_gate(&*conn.session, &host, &docker, &cfg, &env)
                .await
                .map(Some)
        })
        .await
    }

    async fn ensure_gate_with<'a, F, Fut>(
        &'a self,
        id: &'a str,
        strict: bool,
        epoch: u64,
        mut run_gate: F,
    ) -> ClusterResult<()>
    where
        F: FnMut(Conn, GateLink, bool) -> Fut,
        Fut: std::future::Future<Output = ClusterResult<Option<crate::gate::GateDeploy>>>,
    {
        // P1-1 / P2-1: Loop at most twice so if blue/green exclusivity arrives while an overlap
        // gate check is in flight (after `run_deferred_gates()` already drained), we immediately
        // re-run with `overlap = false` instead of orphaning `id` in an already-drained queue.
        let authority = GateEpoch {
            manager: self,
            epoch,
        };
        for _pass in 0..2 {
            if !self.is_leader_in(epoch) {
                return Ok(());
            }
            if self.node_platform(id).await == "darwin" {
                return Ok(());
            }
            let Ok(Some(cfg)) = self.repo.direct_link(id).await else {
                return Ok(());
            };
            let Some(conn) = self.link(id).and_then(|l| l.conn()) else {
                return Ok(());
            };
            if !self.is_leader_in(epoch) {
                return Ok(());
            }
            let (overlap_before, epoch_before) = {
                let g = self.deferred_gates.lock();
                (self.hooks.handover_overlap(), g.drain_epoch)
            };
            match run_gate(conn.clone(), cfg.clone(), overlap_before).await {
                Ok(None) => return Ok(()),
                Ok(Some(result)) => {
                    if !self.is_leader_in(epoch) {
                        return Ok(());
                    }
                    let same_conn = self
                        .link(id)
                        .and_then(|l| l.conn())
                        .is_some_and(|c| c.session.conn_id() == conn.session.conn_id());
                    if !same_conn
                        || !self.direct_config_matches(id, &cfg).await
                        || !self.is_leader_in(epoch)
                    {
                        return Ok(());
                    }
                    if result.deferred {
                        let retry_now = {
                            let mut g = self.deferred_gates.lock();
                            if !self.hooks.handover_overlap() || g.drain_epoch != epoch_before {
                                g.ids.remove(id);
                                true
                            } else {
                                g.ids.insert(id.to_string());
                                false
                            }
                        };
                        if retry_now {
                            continue;
                        }
                    } else {
                        self.deferred_gates.lock().ids.remove(id);
                    }
                    if cfg.cert_sha256.as_deref() != Some(result.cert_sha256.as_str()) {
                        let _permit = authority.enter().await?;
                        let pinned = self
                            .repo
                            .pin_gate_cert(id, &cfg, &result.cert_sha256, &|| authority.current())
                            .await?;
                        if !pinned || !authority.current() {
                            return Ok(());
                        }
                        self.direct.lock().remove(id);
                        let prefix = &result.cert_sha256[..result.cert_sha256.len().min(16)];
                        tracing::info!(target: "cluster", "[cluster] slot gate on {id}: pinned certificate {prefix}…");
                    }
                    self.direct_patch(id, |st| st.gate_error = None);
                    if result.changed {
                        tracing::info!(target: "cluster", "[cluster] slot gate on {id} (re)created from {}", result.image);
                    }
                    return Ok(());
                }
                Err(e) => {
                    if !authority.current() {
                        return Ok(());
                    }
                    self.direct_patch(id, |st| st.gate_error = Some(e.message.clone()));
                    tracing::warn!(target: "cluster", "[cluster] slot gate on {id}: {}", e.message);
                    return if strict { Err(e) } else { Ok(()) };
                }
            }
        }
        Ok(())
    }

    /// `refreshGates({ skip })`: re-check every connected node's gate (after a deploy
    /// refreshed the gate program).
    pub async fn refresh_gates(&self, skip: &[String]) {
        if !self.is_leader() {
            return;
        }
        let ids: Vec<String> = self.links.lock().keys().cloned().collect();
        for id in ids.iter().filter(|i| !skip.contains(i)) {
            let _ = self.ensure_gate(id, false).await;
        }
    }

    /// `deferUntilExclusive('gate:<id>', …)` → call this from vm2d's `markExclusive` (the
    /// blue/green peer has exited): every gate deferred during the overlap is retried once.
    pub async fn run_deferred_gates(&self) {
        if !self.is_leader() {
            return;
        }
        loop {
            let ids: Vec<String> = {
                let mut g = self.deferred_gates.lock();
                g.drain_epoch = g.drain_epoch.wrapping_add(1);
                std::mem::take(&mut g.ids).into_iter().collect()
            };
            if ids.is_empty() {
                break;
            }
            for id in ids {
                let _ = self.ensure_gate(&id, false).await;
            }
            if self.hooks.handover_overlap() {
                break;
            }
        }
    }

    /// Node ids whose gate update waits for the overlap to end (`deferredKeys()` `gate:*`).
    pub fn deferred_gate_ids(&self) -> Vec<String> {
        self.deferred_gates.lock().ids.iter().cloned().collect()
    }

    /// `setDirectLink(id, body)`.
    pub async fn set_direct_link(&self, id: &str, body: &Value) -> ClusterResult<()> {
        if self.repo.get(id).await?.is_none() {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        }
        self.assert_linux_node(id, "直连通道").await?;
        let address = body.get("address").map(js_string).unwrap_or_default();
        let (address, port) = direct::parse_direct_link_input(&address, body.get("port"))?;
        let token = match self.repo.direct_link(id).await? {
            Some(l) => l.token,
            None => direct::new_gate_token(),
        };
        self.repo
            .set_direct_link(id, &address, port, &token)
            .await?;
        self.direct.lock().remove(id);
        self.ensure_gate(id, false).await.ok();
        for _ in 0..5 {
            self.probe_direct(id).await;
            if self.direct.lock().get(id).is_none_or(|s| s.error.is_none()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        Ok(())
    }

    pub async fn clear_direct_link(&self, id: &str) -> ClusterResult<()> {
        let authority = GateEpoch {
            manager: self,
            epoch: self.activation_epoch.load(Ordering::SeqCst),
        };
        if self.repo.get(id).await?.is_none() {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        }
        {
            let _permit = authority.enter().await?;
            self.repo.clear_direct_link(id).await?;
        }
        self.direct.lock().remove(id);
        if let Some(conn) = self.link(id).and_then(|l| l.conn()) {
            let r = async {
                let host = self.remote_host(id).await?;
                let docker = crate::docker_ssh::node_engine(&conn, &self.cfg.public_ip);
                crate::gate::remove_node_gate(&*conn.session, &host, &docker, &authority).await
            };
            if let Err(e) = r.await {
                tracing::warn!(target: "cluster", "[cluster] remove slot gate on {id}: {}", e.message);
            }
        }
        Ok(())
    }

    /// `_directView(id, cfg)`.
    pub fn direct_view(&self, id: &str, cfg: Option<&GateLink>) -> Value {
        let Some(cfg) = cfg else { return Value::Null };
        let st = self.direct.lock().get(id).cloned().unwrap_or_default();
        let state = if st.error.is_some() {
            "down"
        } else if self.direct_healthy(id) {
            "ok"
        } else {
            "pending"
        };
        json!({
            "address": cfg.address, "port": cfg.port, "state": state,
            "latency_ms": st.latency_ms, "error": st.error, "gate_error": st.gate_error,
            "checked_at": st.checked_at_ms.map(vm2_slot::util::iso_from_ms),
        })
    }

    /// `slotDataPath(nodeId, vmId)`.
    pub fn slot_data_path(&self, node_id: &str, vm_id: &str) -> DataPath {
        let link = self.link(node_id);
        let state = link.as_ref().map(|l| l.state());
        if state == Some(LinkState::Ready) {
            return DataPath::Ssh;
        }
        let relays_alive = self.slot_relays.lock().get(vm_id).is_some_and(|r| {
            r.node_id == node_id
                && link.as_ref().is_some_and(|cur| Arc::ptr_eq(&r.link, cur))
                && r.kernel.alive()
        });
        if matches!(state, Some(LinkState::Backoff | LinkState::Connecting))
            && relays_alive
            && self.direct_healthy(node_id)
        {
            return DataPath::Direct;
        }
        DataPath::Offline
    }

    // -- relays --------------------------------------------------------------

    /// `ensureSlotRelays(nodeId, vmId)` → local (kernel, worker) socket paths.
    /// Strict Leader-only: refuses with 409 `not_leader` on non-Leader instances.
    /// Serialized per `vm_id` (`Round 20 P1-2`) across liveness recheck, teardown, bind, and
    /// publication so concurrent promotion / `health_tick` / `heal_slot_bridges` callers can never
    /// unlink each other's Unix sockets or drop a freshly bound relay pair.
    pub async fn ensure_slot_relays(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
    ) -> ClusterResult<(PathBuf, PathBuf)> {
        let (kp, wp, _) = self
            .ensure_slot_relays_inner(node_id, vm_id, false, None)
            .await?;
        Ok((kp, wp))
    }

    async fn ensure_slot_relays_inner(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
        force: bool,
        expected_epoch: Option<u64>,
    ) -> ClusterResult<(PathBuf, PathBuf, bool)> {
        #[cfg(test)]
        {
            let barrier = self.pre_slot_bind_barrier.lock().clone();
            if let Some(b) = barrier {
                b.wait().await;
            }
        }
        let slock = self.slot_relay_lock(vm_id);
        let guard = SlotRelayGuard::lock(&slock, vm_id);
        self.require_leader("槽位中继绑定")?;
        // Snapshot the current epoch, winning `Arc<SshLink>`, and any reusable live relay pair
        // atomically under strict lock order `slot_relay_lock` -> `links` -> `slot_relays`.
        let (start_epoch, link) = {
            let links = self.links.lock();
            let ep = self.activation_epoch.load(Ordering::Acquire);
            if let Some(expected) = expected_epoch
                && ep != expected
            {
                return Err(ClusterError::new(
                    409,
                    "not_leader",
                    "Leader 提升过程中失去领导权",
                ));
            }
            let link = links
                .get(node_id)
                .cloned()
                .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
            if !force {
                let relays = self.slot_relays.lock();
                if let Some(r) = relays.get(vm_id)
                    && r.node_id == node_id
                    && Arc::ptr_eq(&r.link, &link)
                    && r.kernel.alive()
                    && r.worker.alive()
                {
                    return Ok((
                        r.kernel.socket_path.clone(),
                        r.worker.socket_path.clone(),
                        false,
                    ));
                }
            }
            (ep, link)
        };
        self.drop_slot_relays_locked(vm_id, &guard);
        let (kp, wp) = self.slot_relay_paths(node_id, vm_id);
        let mk = |name: &'static str, path: PathBuf| {
            let l = link.clone();
            let conn: ConnSource = Arc::new(move || l.conn());
            let me = Arc::downgrade(self);
            let nid = node_id.to_string();
            let vid = vm_id.to_string();
            let remote: RemotePath = Arc::new(move || {
                let me = me.clone();
                let nid = nid.clone();
                let vid = vid.clone();
                Box::pin(async move {
                    let m = me.upgrade().ok_or_else(|| {
                        ClusterError::new(503, "cluster_unavailable", "集群未初始化")
                    })?;
                    Ok(format!(
                        "{}/vms/{vid}/run/{name}",
                        m.remote_host(&nid).await?.root
                    ))
                })
            });
            let me = Arc::downgrade(self);
            let nid = node_id.to_string();
            let vid = vm_id.to_string();
            let kind = name.trim_end_matches(".sock");
            let dial: DialDirect = Arc::new(move || {
                let me = me.clone();
                let nid = nid.clone();
                let vid = vid.clone();
                Box::pin(async move {
                    match me.upgrade() {
                        Some(m) => m.dial_direct(&nid, &vid, kind).await,
                        None => None,
                    }
                })
            });
            SocketRelay::new(path, remote, conn, false, Some(dial))
        };
        let kernel = mk("kernel.sock", kp.clone());
        let worker = mk("worker.sock", wp.clone());
        if let Err(e) = kernel.start() {
            kernel.stop(false);
            worker.stop(false);
            return Err(e);
        }
        if let Err(e) = worker.start() {
            kernel.stop(true);
            worker.stop(false);
            if !self.slot_relays.lock().contains_key(vm_id)
                && let Some(dir) = kp.parent()
            {
                let _ = std::fs::remove_dir(dir);
            }
            return Err(e);
        }
        #[cfg(test)]
        {
            let hook = self.before_slot_publish_hook.lock().clone();
            if let Some(f) = hook {
                f(node_id, vm_id, &link);
            }
        }
        // Atomic final validation & publication (`Round 21 P1-2`): acquire `links` -> `slot_relays`
        // while STILL holding `slot_relay_lock(vm_id)` so leadership, activation epoch, and exact
        // `Arc<SshLink>` identity are checked atomically with map insertion.
        let published = {
            let links = self.links.lock();
            let mut relays = self.slot_relays.lock();
            let cur_epoch = self.activation_epoch.load(Ordering::Acquire);
            let still_valid = self.is_leader()
                && expected_epoch.is_none_or(|ep| ep == cur_epoch)
                && cur_epoch == start_epoch
                && links
                    .get(node_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &link));
            if still_valid {
                relays.insert(
                    vm_id.to_string(),
                    SlotRelays {
                        node_id: node_id.to_string(),
                        link: link.clone(),
                        kernel: kernel.clone(),
                        worker: worker.clone(),
                        activation_epoch: cur_epoch,
                    },
                );
                true
            } else {
                false
            }
        };
        if !published {
            // Inode-checked unlink via `SocketRelay::stop(true)` + empty-only `remove_dir`:
            // never use `remove_dir_all` on shared blue/green socket directories (`Round 22 P1`).
            kernel.stop(true);
            worker.stop(true);
            if !self.slot_relays.lock().contains_key(vm_id)
                && let Some(dir) = kp.parent()
            {
                let _ = std::fs::remove_dir(dir);
            }
            return Err(ClusterError::new(
                409,
                "not_leader",
                "槽位中继绑定期间领导权或节点连接已变更",
            ));
        }
        Ok((kp, wp, true))
    }

    /// Tear down and remove a slot's local relays and empty directory while holding `slot_relay_lock`.
    fn drop_slot_relays_locked(&self, vm_id: &str, guard: &SlotRelayGuard<'_>) {
        debug_assert_eq!(guard.vm_id, vm_id);
        let Some(r) = self.slot_relays.lock().remove(vm_id) else {
            return;
        };
        #[cfg(test)]
        {
            let hook = self.after_slot_drop_remove_hook.lock().clone();
            if let Some(f) = hook {
                f(vm_id);
            }
        }
        r.kernel.stop(r.kernel.snapshot().listening);
        r.worker.stop(r.worker.snapshot().listening);
        // Empty-only `remove_dir` preserves any successor color's sockets in the shared directory
        // (`Round 22 P1`) while still cleaning up empty slot directories.
        if !self.slot_relays.lock().contains_key(vm_id)
            && let Some(dir) = r.kernel.socket_path.parent()
        {
            let _ = std::fs::remove_dir(dir);
        }
    }

    /// `dropSlotRelays(vmId)`: serialized with per-slot `slot_relay_lock` so public teardown
    /// (migration / slot destruction) can never race a concurrent binder and unlink a replacement.
    pub fn drop_slot_relays(&self, vm_id: &str) {
        let slock = self.slot_relay_lock(vm_id);
        let guard = SlotRelayGuard::lock(&slock, vm_id);
        self.drop_slot_relays_locked(vm_id, &guard);
    }

    #[cfg(test)]
    pub fn has_slot_relays(&self, vm_id: &str) -> bool {
        self.slot_relays.lock().contains_key(vm_id)
    }

    /// `slotBridgeStatus(nodeId, vmId)` as the bridge healer reads it (slot-recovery.mjs:805-807):
    /// `(link.state === 'ready', bridge.alive && relays.kernel.alive && relays.worker.alive)`;
    /// relays registered for another node or an outdated `SshLink` do not count.
    pub fn slot_bridge_alive(&self, node_id: &str, vm_id: &str) -> (bool, bool) {
        let bridge = self.bridges.lock().get(node_id).is_some_and(|b| b.alive());
        let (ready, relays) = {
            let links = self.links.lock();
            let cur_link = links.get(node_id);
            let ready = cur_link.is_some_and(|l| l.state() == LinkState::Ready);
            let relays = self.slot_relays.lock().get(vm_id).is_some_and(|r| {
                r.node_id == node_id
                    && cur_link.is_some_and(|cur| Arc::ptr_eq(&r.link, cur))
                    && r.kernel.alive()
                    && r.worker.alive()
            });
            (ready, relays)
        };
        (ready, bridge && relays)
    }

    /// Ids of the nodes this manager holds a link for (`clusterManager.list().map((n) => n.id)`
    /// once started: every node record gets a link).
    pub fn node_ids(&self) -> Vec<String> {
        self.links.lock().keys().cloned().collect()
    }

    /// `healSlotBridges(nodeId, vmId, { force })` → what was rebuilt (`bridge`, `relay`).
    /// Strict Leader-only: refuses with 409 `not_leader` on non-Leader instances.
    pub async fn heal_slot_bridges(
        self: &Arc<Self>,
        node_id: &str,
        vm_id: &str,
        force: bool,
    ) -> ClusterResult<Vec<&'static str>> {
        let mut healed = Vec::new();
        {
            // Rebuild a dead or missing Docker bridge under `bridge_lock(node_id)` (`Round 23 P1`):
            // leadership, epoch and winning-link identity are checked inside the guard, so a
            // demoted caller can never unlink a successor color's live `docker.sock`.
            self.bridge_test_point(node_id, "pre_guard");
            let block = self.bridge_lock(node_id);
            let guard = BridgeGuard::lock(&block, node_id);
            self.require_leader("槽位中继修复")?;
            let needs_bridge = self.bridges.lock().get(node_id).is_none_or(|b| !b.alive());
            if needs_bridge
                && let Some(link) = self.link(node_id)
                && self.start_bridge_relay_locked(node_id, &link, None, &guard)?
            {
                healed.push("bridge");
            }
        }
        // Slot relays: `ensure_slot_relays_inner` rechecks leadership, epoch and link identity
        // under `slot_relay_lock(vm_id)` before any rebind.
        let (_, _, rebuilt) = self
            .ensure_slot_relays_inner(node_id, vm_id, force, None)
            .await?;
        if rebuilt {
            healed.push("relay");
        }
        Ok(healed)
    }

    /// `restoreSlotRelays()` at boot: relays exist before any link is ready (Leader-only).
    pub async fn restore_slot_relays(self: &Arc<Self>) {
        if !self.is_leader() {
            return;
        }
        let Ok(nodes) = self.repo.list().await else {
            return;
        };
        let _ = self.restore_slot_relays_for(&nodes, false, None).await;
    }

    async fn restore_slot_relays_for(
        self: &Arc<Self>,
        nodes: &[NodeRecord],
        fail_fast: bool,
        expected_epoch: Option<u64>,
    ) -> ClusterResult<()> {
        if !self.is_leader() {
            return Ok(());
        }
        for n in nodes {
            let nid = n.id();
            for vm in self.hooks.vms_on_node(&nid) {
                if let Err(e) = self
                    .ensure_slot_relays_inner(&nid, &vm, false, expected_epoch)
                    .await
                {
                    tracing::warn!("[cluster] slot relay {vm} on {nid}: {}", e.message);
                    if fail_fast {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }

    // -- remote custom-erofs KVM slot agent (SSH direct-streamlocal) ---------

    /// Open a stream to a remote node's custom-erofs KVM `kin-slot-agent` Unix socket
    /// (`<host.root>/vms/<vm_id>/kvm/agent.sock`) via SSH `direct-streamlocal` (with automatic
    /// exec-bridge fallback on sshd builds that disable streamlocal).
    pub async fn connect_slot_agent_socket(
        &self,
        node_id: &str,
        vm_id: &str,
        wait: Duration,
    ) -> ClusterResult<BoxIo> {
        self.assert_linux_node(node_id, "KVM Slot Agent 连接")
            .await?;
        let conn = self.conn(node_id)?;
        let host = self.remote_host(node_id).await?;
        let sock = format!("{}/vms/{vm_id}/kvm/agent.sock", host.root);
        crate::ssh::bridge::connect_unix_socket(
            &*conn.session,
            &conn.bridges,
            &sock,
            crate::ssh::bridge::UnixOpts {
                docker: false,
                long: false,
                wait,
            },
        )
        .await
    }

    /// Read and validate the 64-hex `<host.root>/vms/<vm_id>/kvm/.agent-token` on a remote node
    /// without following symlinks.
    pub async fn read_slot_agent_token(&self, node_id: &str, vm_id: &str) -> ClusterResult<String> {
        self.assert_linux_node(node_id, "KVM Slot Agent 令牌读取")
            .await?;
        let conn = self.conn(node_id)?;
        let host = self.remote_host(node_id).await?;
        let path = format!("{}/vms/{vm_id}/kvm/.agent-token", host.root);
        let raw = crate::remote_fs::read_remote_file_no_follow(&*conn.session, &path, None).await?;
        let Some(bytes) = raw else {
            return Err(ClusterError::new(
                502,
                "agent_token_missing",
                format!("远端节点 {node_id} 槽位 {vm_id} 缺少 .agent-token"),
            ));
        };
        let token = crate::ssh::text::js_trim(&String::from_utf8_lossy(&bytes)).to_lowercase();
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ClusterError::new(
                502,
                "invalid_token",
                format!("远端节点 {node_id} 槽位 {vm_id} 的 .agent-token 格式非法"),
            ));
        }
        Ok(token)
    }

    // -- link control -----------------------------------------------------------

    /// `ensureLinkReady(nodeId, timeoutMs)`.
    pub async fn ensure_link_ready(&self, node_id: &str, timeout: Duration) -> ClusterResult<()> {
        let link = self
            .link(node_id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        if link.conn().is_some() {
            return Ok(());
        }
        if link.state() != LinkState::Connecting {
            link.reconnect();
        }
        link.wait_for(timeout, |s| {
            matches!(s, LinkState::Ready | LinkState::Error | LinkState::Backoff)
        })
        .await;
        if link.conn().is_none() {
            let detail = link
                .error()
                .map(|e| format!("：{}", e.message))
                .unwrap_or_default();
            return Err(ClusterError::new(
                409,
                "node_not_ready",
                format!("节点未连接（{}）{detail}", link.state().as_str()),
            ));
        }
        Ok(())
    }

    /// `confirmNodeUnreachable(id)`: the gate of a forced slot delete.
    pub async fn confirm_node_unreachable(
        &self,
        id: &str,
        timeout: Duration,
    ) -> ClusterResult<NodeGone> {
        let link = self.link(id);
        let Some(link) = link.filter(|_| true) else {
            return Ok(NodeGone {
                state: "missing".into(),
                error: None,
            });
        };
        if self.repo.get(id).await?.is_none() {
            return Ok(NodeGone {
                state: "missing".into(),
                error: None,
            });
        }
        if !self.direct_healthy(id) {
            if let Err(e) = self.ensure_link_ready(id, timeout).await {
                if e.code != "node_not_ready" {
                    return Err(e);
                }
            }
            let st = link.state();
            if matches!(st, LinkState::Backoff | LinkState::Error) {
                return Ok(NodeGone {
                    state: st.as_str().into(),
                    error: link.error().map(|e| e.code),
                });
            }
        }
        let msg = if link.state() == LinkState::Connecting {
            "节点仍在连接中，稍后再试"
        } else {
            "节点仍可连接，请用普通删除清理节点上的容器"
        };
        Err(ClusterError::new(409, "node_reachable", msg))
    }

    pub fn reconnect(&self, id: &str) -> ClusterResult<()> {
        let link = self
            .link(id)
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        link.reconnect();
        Ok(())
    }

    // -- node CRUD ---------------------------------------------------------------

    /// `probe(input)`: connect once with the form's credentials, report key + Docker + uname.
    pub async fn probe(&self, input: &Value) -> ClusterResult<Value> {
        let spec = parse_node_input(input, false)?;
        let sock = self
            .jump_sock(spec.jump_node_id.as_deref(), &spec.host, spec.port)
            .await?;
        let mut target = ConnectTarget::new(&spec.host, spec.port, creds_of(&spec), None);
        target.sock = sock;
        let (session, hk) = connect_ssh(target).await?;
        let conn = Conn::new(session.clone(), hk.clone());
        let docker = match node_engine(&conn, "").ping().await {
            Ok(()) => json!({"ok": true, "error": null}),
            Err(e) => json!({"ok": false, "error": e.message}),
        };
        let uname = exec_collect(&*session, "uname -srm", Duration::from_secs(10), 1 << 20)
            .await
            .ok()
            .filter(|r| r.code == Some(0))
            .map(|r| crate::ssh::text::js_trim(&r.stdout).to_string());
        let platform = node_platform_of(
            uname
                .as_deref()
                .and_then(|u| u.split_whitespace().next())
                .unwrap_or(""),
        );
        let existing = self
            .repo
            .find_by_endpoint(&spec.host, spec.port, &spec.username)
            .await?;
        conn.bridges.close();
        session.close();
        Ok(json!({
            "host_key": {"alg": hk.alg, "sha256": hk.sha256},
            "docker": docker, "uname": uname, "platform": platform, "existing_id": existing,
        }))
    }

    /// `add(input, createdBy)`: needs the probed host key pinned.
    pub async fn add(self: &Arc<Self>, input: &Value) -> ClusterResult<NodeRecord> {
        let mut spec = parse_node_input(input, true)?;
        if let Some(j) = &spec.jump_node_id {
            if self.repo.get(j).await?.is_none() {
                return Err(ClusterError::new(400, "invalid_jump", "跳板节点不存在"));
            }
        }
        if self
            .repo
            .find_by_endpoint(&spec.host, spec.port, &spec.username)
            .await?
            .is_some()
        {
            return Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"));
        }
        spec.id = format!("node-{}", vm2_slot::util::random_hex(4).unwrap_or_default());
        if spec.host_key_alg.is_none() {
            spec.host_key_alg = Some("unknown".into());
        }
        let node = self.repo.insert(&spec).await?;
        self.attach(&node);
        self.hooks.nodes_changed();
        Ok(node)
    }

    // -- node edit ----------------------------------------------------------

    async fn prepare_edit(&self, id: &str, input: &Value) -> ClusterResult<Edit> {
        let node = self
            .repo
            .get(id)
            .await?
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        let node_v = Value::Object(node.0.clone());
        crate::node_edit::validate_node_edit_patch(&node_v, input)?;
        let vms = self.hooks.vm_records_on_node(id);
        if crate::node_edit::is_label_only(input) {
            let label = crate::node_edit::edit_label(&node, input)?;
            let mut spec = NodeSpec {
                label,
                ..NodeSpec::default()
            };
            spec.id = id.to_string();
            return Ok(Edit {
                id: id.into(),
                node,
                spec,
                connection: false,
                link: None,
                generation: 0,
                conn_id: None,
                version: String::new(),
                vms,
            });
        }
        let secrets = self.repo.secrets(id).await?.unwrap_or_default();
        let merged = crate::node_edit::merge_node_edit(&node_v, &secrets, input)?;
        let mut spec = parse_node_input(&merged, true)?;
        spec.id = id.to_string();
        let link = self.link(id);
        let edit = Edit {
            id: id.into(),
            generation: link.as_ref().map(|l| l.generation()).unwrap_or(0),
            conn_id: link
                .as_ref()
                .and_then(|l| l.conn())
                .map(|c| c.session.conn_id()),
            link,
            version: crate::node_edit::node_placement_version(&vms),
            node,
            spec,
            connection: true,
            vms,
        };
        self.assert_edit_current(&edit).await?;
        Ok(edit)
    }

    /// `_assertEditCurrent(edit)`.
    async fn assert_edit_current(&self, edit: &Edit) -> ClusterResult<()> {
        let current = self
            .repo
            .get(&edit.id)
            .await?
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        if current.updated_at() != edit.node.updated_at() {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if !edit.connection {
            return Ok(());
        }
        let same_link = match (&edit.link, self.link(&edit.id)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, &b),
            _ => false,
        };
        let link = edit.link.as_ref();
        if !same_link
            || link.map(|l| l.generation()) != Some(edit.generation)
            || link.and_then(|l| l.conn()).map(|c| c.session.conn_id()) != edit.conn_id
        {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if crate::node_edit::node_placement_version(&self.hooks.vm_records_on_node(&edit.id))
            != edit.version
        {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if !edit.vms.is_empty() && edit.spec.username != edit.node.username() {
            return Err(ClusterError::new(
                409,
                "node_username_in_use",
                "节点上仍有虚拟机，不能更换 SSH 用户；请先迁移或删除虚拟机",
            ));
        }
        if !self.repo.dependents_of(&edit.id).await?.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_in_use",
                "仍有节点经由它跳转，暂不支持修改该节点的连接配置",
            ));
        }
        if let Some(dup) = self
            .repo
            .find_by_endpoint(&edit.spec.host, edit.spec.port, &edit.spec.username)
            .await?
        {
            if dup != edit.id {
                return Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"));
            }
        }
        if self
            .installs
            .lock()
            .get(&edit.id)
            .is_some_and(|j| j.status == "running")
        {
            return Err(ClusterError::new(
                409,
                "node_busy",
                "节点正在安装 Docker，请稍后重试",
            ));
        }
        self.hooks.assert_node_editable(&edit.id)
    }

    /// `_probeEdit(edit)`: authenticate a candidate connection with the merged settings (same
    /// pinned host key) and verify the node's existing slot runtimes through it.
    async fn probe_edit(&self, edit: &Edit) -> ClusterResult<Candidate> {
        let mut previous = None;
        if !edit.vms.is_empty()
            && edit.conn_id.is_some()
            && edit
                .link
                .as_ref()
                .is_some_and(|l| l.state() == LinkState::Ready)
        {
            previous = Some(self.remote_host(&edit.id).await?);
        }
        self.assert_edit_current(edit).await?;
        let sock = self
            .jump_sock(
                edit.spec.jump_node_id.as_deref(),
                &edit.spec.host,
                edit.spec.port,
            )
            .await?;
        let mut target = ConnectTarget::new(
            &edit.spec.host,
            edit.spec.port,
            creds_of(&edit.spec),
            edit.node.host_key_sha256(),
        );
        target.sock = sock;
        let (session, hk) = connect_ssh(target).await?;
        let conn = Conn::new(session.clone(), hk.clone());
        let checked = async {
            let docker = match node_engine(&conn, "").ping().await {
                Ok(()) => json!({"ok": true, "error": null}),
                Err(_) => json!({"ok": false, "error": "Docker socket 不可用，请检查 SSH 用户权限与 Docker 服务"}),
            };
            let host = if !edit.vms.is_empty() {
                let h = read_node_host(&*session).await?;
                if docker["ok"] != json!(true) && h.platform != "darwin" {
                    return Err(ClusterError::new(409, "node_runtime_mismatch", "新连接无法访问 Docker，不能确认现有虚拟机"));
                }
                let engine = node_engine(&conn, "");
                let env = vm2_slot::env::SlotEnv::from_process();
                crate::node_edit::verify_node_runtimes(
                    &*session,
                    &h,
                    &edit.vms,
                    previous.as_ref(),
                    |vm| vm2_slot::kind::slot_home(&crate::js::to_js(vm), &vm2_slot::kind::ModeOpts::default(), &env),
                    |c| {
                        let e = &engine;
                        async move {
                            e.inspect_container(&c)
                                .await
                                .map(|d| d.map(|v| crate::js::to_serde(&v)))
                                .map_err(|e| ClusterError::new(e.status, e.code, e.message))
                        }
                    },
                )
                .await?;
                Some(h)
            } else {
                read_node_host(&*session).await.ok()
            };
            self.assert_edit_current(edit).await?;
            if session.is_closed() {
                return Err(crate::node_edit::node_edit_conflict());
            }
            Ok((docker, host))
        }
        .await;
        match checked {
            Ok((docker, host)) => Ok(Candidate {
                conn,
                host_key: hk,
                docker,
                host,
            }),
            Err(e) => {
                conn.bridges.close();
                session.close();
                Err(e)
            }
        }
    }

    /// `probeUpdate(id, input)`: what the edit would connect to, without saving.
    pub async fn probe_update(&self, id: &str, input: &Value) -> ClusterResult<Value> {
        let edit = self.prepare_edit(id, input).await?;
        if !edit.connection {
            return Ok(json!({
                "host_key": {"alg": edit.node.0.get("host_key_alg"), "sha256": edit.node.0.get("host_key_sha256")},
                "docker": self.health.lock().get(id).map(|h| h.docker.clone()).unwrap_or(json!({"ok": false, "error": "未探测"})),
                "platform": self.node_platform(id).await,
                "vm_count": edit.vms.len(),
                "dependent_count": self.repo.dependents_of(id).await?.len(),
            }));
        }
        let c = self.probe_edit(&edit).await?;
        let platform = match &c.host {
            Some(h) => h.platform.clone(),
            None => self.node_platform(id).await,
        };
        c.conn.bridges.close();
        c.conn.session.close();
        Ok(json!({
            "host_key": {"alg": c.host_key.alg, "sha256": c.host_key.sha256},
            "docker": c.docker, "platform": platform, "vm_count": edit.vms.len(), "dependent_count": 0,
        }))
    }

    /// `update(id, input)`: optimistic save, then the verified candidate connection replaces
    /// the link's connection in place (relay closures keep the same link object).
    pub async fn update(&self, id: &str, input: &Value) -> ClusterResult<NodeRecord> {
        let edit = self.prepare_edit(id, input).await?;
        let candidate = if edit.connection {
            Some(self.probe_edit(&edit).await?)
        } else {
            None
        };
        let close = |c: &Candidate| {
            c.conn.bridges.close();
            c.conn.session.close();
        };
        let saved = async {
            self.assert_edit_current(&edit).await?;
            if candidate
                .as_ref()
                .is_some_and(|c| c.conn.session.is_closed())
            {
                return Err(crate::node_edit::node_edit_conflict());
            }
            let saved = if edit.connection {
                self.repo
                    .update(id, &edit.spec, &edit.node.updated_at())
                    .await?
            } else {
                self.repo
                    .update_label(id, &edit.spec.label, &edit.node.updated_at())
                    .await?
            };
            saved.ok_or_else(crate::node_edit::node_edit_conflict)
        }
        .await;
        match (saved, candidate) {
            (Ok(rec), Some(c)) => {
                let link = edit.link.clone().expect("connection edit has a link");
                let host = c.host.clone();
                let key = c.conn.session.conn_id();
                if !link.adopt(c.conn, edit.generation) {
                    return Err(crate::node_edit::node_edit_conflict());
                }
                if let Some(h) = host {
                    self.hosts.lock().insert(key, h.clone());
                    self.learn_host(id, &h).await;
                }
                if let Ok(all) = self.repo.list().await
                    && let Some(fp) = self.warm_node_fingerprint(&rec, &all).await
                {
                    self.link_fingerprints.lock().insert(id.to_string(), fp);
                }
                Ok(rec)
            }
            (Ok(rec), None) => Ok(rec),
            (Err(e), c) => {
                if let Some(c) = &c {
                    close(c);
                }
                Err(e)
            }
        }
    }

    /// `remove(id)`: refuses while slots or jump dependents remain.
    pub async fn remove(&self, id: &str) -> ClusterResult<()> {
        if self.repo.get(id).await?.is_none() {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        }
        let deps = self.repo.dependents_of(id).await?;
        if !deps.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_in_use",
                format!("仍有节点经由它跳转：{}", deps.join(", ")),
            ));
        }
        let placed = self.hooks.vms_on_node(id);
        if !placed.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_has_vms",
                format!("节点上仍有虚拟机：{}，先删除它们", placed.join(", ")),
            ));
        }
        if let Some(l) = self.links.lock().remove(id) {
            l.stop();
        }
        self.link_fingerprints.lock().remove(id);
        if let Some(handles) = self.link_watchers.lock().remove(id) {
            for h in handles {
                h.abort();
            }
        }
        self.attach_locks.lock().remove(id);
        if let Some(l) = self.prewarmed.lock().remove(id) {
            l.link.stop();
        }
        {
            let block = self.bridge_lock(id);
            let guard = BridgeGuard::lock(&block, id);
            self.drop_bridge_locked(id, true, &guard);
        }
        let slot_ids: Vec<String> = self
            .slot_relays
            .lock()
            .iter()
            .filter(|(_, r)| r.node_id == id)
            .map(|(vm, _)| vm.clone())
            .collect();
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let guard = SlotRelayGuard::lock(&slock, &vm);
            if self
                .slot_relays
                .lock()
                .get(&vm)
                .is_some_and(|r| r.node_id == id)
            {
                self.drop_slot_relays_locked(&vm, &guard);
            }
        }
        let node_dir = self.cfg.socket_dir.join(id);
        let _ = std::fs::remove_dir(node_dir.join("slots"));
        let _ = std::fs::remove_dir(&node_dir);
        self.health.lock().remove(id);
        self.health_failures.lock().remove(id);
        self.installs.lock().remove(id);
        self.direct.lock().remove(id);
        self.host_facts.lock().remove(id);
        self.repo.remove(id).await?;
        self.hooks.nodes_changed();
        Ok(())
    }

    /// `_view(node)` minus the panel-only fields (P7 adds `memory_pressure`, `created_by`).
    pub async fn view(&self, node: &NodeRecord) -> Value {
        let id = node.id();
        let mut v = Value::Object(node.0.clone());
        let link = self.link(&id);
        v["platform"] = json!(self.node_platform(&id).await);
        v["link"] = match link {
            Some(l) => {
                let s = l.snapshot();
                json!({
                    "state": s.state.as_str(),
                    "error": s.error.map(|e| json!({"code": e.code, "message": e.message})),
                    "attempt": s.attempt,
                    "connected_at": s.connected_at.map(vm2_slot::util::iso_from_ms),
                    "next_retry_at": s.next_retry_at.map(vm2_slot::util::iso_from_ms),
                    "host_key": l.host_key().map(|h: HostKey| json!({"alg": h.alg, "sha256": h.sha256})),
                })
            }
            None => json!({"state": "idle"}),
        };
        v["health"] = self.health_view(&id).unwrap_or(Value::Null);
        v["bridge"] = self.bridges.lock().get(&id).map_or(Value::Null, |b| {
            let s = b.snapshot();
            json!({"socket_path": s.socket_path, "listening": s.listening, "alive": s.alive, "error": s.error, "active": s.active})
        });
        v["install"] = self.installs.lock().get(&id).map_or(Value::Null, |j| {
            json!({"status": j.status, "log": j.log, "exit_code": j.exit_code,
                "started_at": vm2_slot::util::iso_from_ms(j.started_at_ms),
                "finished_at": j.finished_at_ms.map(vm2_slot::util::iso_from_ms)})
        });
        let cfg = self.repo.direct_link(&id).await.ok().flatten();
        v["direct_link"] = self.direct_view(&id, cfg.as_ref());
        v
    }

    /// The node's Docker install job (`installs.get(id)`).
    pub fn install_job(&self, id: &str) -> Option<InstallJob> {
        self.installs.lock().get(id).cloned()
    }

    /// Test seam: attach a ready link over an existing session; `reconnects` counts
    /// `link.reconnect()` calls instead of dialing.
    #[doc(hidden)]
    pub fn install_test_link(
        &self,
        id: &str,
        session: Arc<dyn SshSession>,
        reconnects: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let link = SshLink::new(
            id,
            Arc::new(move || -> ConnectFut {
                reconnects.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { Err(ClusterError::new(503, "test_link", "test link")) })
            }),
            self.clock.clone(),
        );
        let hk = HostKey {
            alg: "ssh-ed25519".into(),
            sha256: String::new(),
        };
        link.adopt(Conn::new(session, hk), link.generation());
        self.links.lock().insert(id.to_string(), link);
    }

    /// `startDockerInstall(id)`: runs [`INSTALL_SCRIPT`] once; a success reconnects the link
    /// (new `docker` group membership applies to a fresh login only).
    pub async fn start_docker_install(self: &Arc<Self>, id: &str) -> ClusterResult<InstallJob> {
        self.assert_linux_node(id, "安装 Docker").await?;
        let conn = self.conn(id)?;
        if let Some(j) = self
            .installs
            .lock()
            .get(id)
            .filter(|j| j.status == "running")
        {
            return Ok(j.clone());
        }
        let job = InstallJob {
            status: "running".into(),
            log: String::new(),
            exit_code: None,
            started_at_ms: self.now(),
            finished_at_ms: None,
        };
        self.installs.lock().insert(id.to_string(), job.clone());
        let me = self.clone();
        let nid = id.to_string();
        tokio::spawn(async move {
            let cmd = format!("sh -c {}", shell_quote(INSTALL_SCRIPT));
            let finish = |status: &str, code: Option<i64>, extra: Option<String>, log: String| {
                let mut g = me.installs.lock();
                if let Some(j) = g.get_mut(&nid) {
                    let mut l = log;
                    if let Some(x) = extra {
                        l.push_str(&format!("\n{x}\n"));
                    }
                    j.log = tail_chars(&l, INSTALL_LOG_MAX);
                    j.status = status.into();
                    j.exit_code = code;
                    j.finished_at_ms = Some(me.now());
                }
            };
            match conn.session.exec(&cmd).await {
                Err(e) => finish(
                    "failed",
                    None,
                    Some(format!("exec 失败：{}", e.message)),
                    String::new(),
                ),
                Ok(ch) => {
                    let out = collect_merged(ch).await;
                    let status = if out.1 == Some(0) { "done" } else { "failed" };
                    finish(status, out.1, None, out.0);
                    if status == "done" {
                        if let Some(l) = me.link(&nid) {
                            l.reconnect();
                        }
                    }
                }
            }
        });
        Ok(job)
    }
}

fn creds_of(spec: &NodeSpec) -> Credentials {
    Credentials {
        username: spec.username.clone(),
        auth_type: spec.auth_type.clone(),
        password: spec.password.clone(),
        private_key: spec.private_key.clone(),
        passphrase: spec.passphrase.clone(),
    }
}

/// stdout + stderr interleaved as they arrive (the install log; Node appends both `data`
/// events to one string). When both have bytes ready, stdout goes first.
async fn collect_merged(ch: crate::ssh::session::ExecChannel) -> (String, Option<i64>) {
    use tokio::io::AsyncReadExt;
    let crate::ssh::session::ExecChannel {
        mut io,
        mut stderr,
        exit,
    } = ch;
    let mut log = Vec::<u8>::new();
    let (mut out_done, mut err_done) = (false, false);
    let mut b1 = vec![0u8; 8192];
    let mut b2 = vec![0u8; 8192];
    while !(out_done && err_done) {
        tokio::select! {
            biased;
            r = io.read(&mut b1), if !out_done => match r {
                Ok(0) | Err(_) => out_done = true,
                Ok(n) => log.extend_from_slice(&b1[..n]),
            },
            r = stderr.read(&mut b2), if !err_done => match r {
                Ok(0) | Err(_) => err_done = true,
                Ok(n) => log.extend_from_slice(&b2[..n]),
            },
        }
    }
    let code = exit.await.ok().flatten();
    (String::from_utf8_lossy(&log).into_owned(), code)
}

fn tail_chars(s: &str, max: usize) -> String {
    crate::ssh::text::js_slice_tail(s, max)
}

/// `toLocaleTimeString('zh-CN', { hour12: false })` in the host time zone (UTC on servers).
fn hhmmss_local(ms: i64) -> String {
    let secs = ms.div_euclid(1000).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Remote slot directory (`remoteSlotDir(host, vmId)`).
pub fn remote_slot_dir(host: &NodeHost, vm_id: &str) -> String {
    format!("{}/vms/{vm_id}", host.root)
}

/// `remoteSlotOwner(host, vm)`: a non-root SSH user runs the slot as itself; root keeps 10000+n.
pub fn remote_slot_owner(host: &NodeHost, slot_owner: (u32, u32)) -> (u32, u32) {
    if host.uid == 0 {
        slot_owner
    } else {
        (host.uid, host.gid)
    }
}

/// `path.dirname` of a local relay path (for tests).
pub fn parent(p: &Path) -> PathBuf {
    p.parent().map(Path::to_path_buf).unwrap_or_default()
}

#[cfg(test)]
mod standby_promotion_tests {
    use super::*;
    use crate::repo::{MemoryRepo, NodeSpec};

    struct ToggleHooks {
        leader: AtomicBool,
        overlap: AtomicBool,
        slots_by_node: BTreeMap<String, Vec<String>>,
    }

    impl ManagerHooks for ToggleHooks {
        fn vms_on_node(&self, node_id: &str) -> Vec<String> {
            self.slots_by_node.get(node_id).cloned().unwrap_or_default()
        }

        fn is_leader(&self) -> bool {
            self.leader.load(Ordering::Acquire)
        }

        fn handover_overlap(&self) -> bool {
            self.overlap.load(Ordering::Acquire)
        }
    }

    fn node_spec(id: &str, port: u16) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            label: id.to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            username: "root".to_owned(),
            auth_type: "password".to_owned(),
            password: Some("unused".to_owned()),
            host_key_alg: Some("ssh-ed25519".to_owned()),
            host_key_sha256: Some("SHA256:test".to_owned()),
            ..Default::default()
        }
    }

    /// Counts every way of touching a node.
    #[derive(Default)]
    struct TouchedSession(std::sync::atomic::AtomicUsize);

    impl TouchedSession {
        fn touch<T: Send + 'static>(
            &self,
        ) -> crate::ssh::session::BoxFut<'_, Result<T, crate::error::SshError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(crate::error::SshError::new("touched")) })
        }
    }

    impl SshSession for TouchedSession {
        fn conn_id(&self) -> u64 {
            7
        }
        fn exec(
            &self,
            _: &str,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
        > {
            self.touch()
        }
        fn streamlocal(
            &self,
            _: &str,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            self.touch()
        }
        fn direct_tcpip(
            &self,
            _: &str,
            _: u16,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            self.touch()
        }
        fn sftp(
            &self,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
        > {
            self.touch()
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn close(&self) {}
    }

    #[tokio::test]
    async fn a_gate_program_the_node_cannot_run_leaves_its_container_alone() {
        let mgr = ClusterManager::new(
            Arc::new(MemoryRepo::default()),
            ManagerConfig {
                socket_dir: short_test_socket_dir("gbin"),
                public_ip: "127.0.0.1".to_owned(),
            },
            Arc::new(ToggleHooks {
                leader: AtomicBool::new(true),
                overlap: AtomicBool::new(false),
                slots_by_node: BTreeMap::new(),
            }),
        );
        mgr.set_leader(true);
        let session = Arc::new(TouchedSession::default());
        let conn = Conn::new(
            session.clone(),
            HostKey {
                alg: "ssh-ed25519".into(),
                sha256: String::new(),
            },
        );
        let docker = crate::docker_ssh::node_engine(&conn, "127.0.0.1");
        let host = crate::node_host::NodeHost {
            uid: 1000,
            gid: 1000,
            home: "/home/u".to_owned(),
            root: "/home/u/.vm2api".to_owned(),
            sudo: false,
            platform: "linux".to_owned(),
        };
        let link = GateLink {
            address: "127.0.0.1".to_owned(),
            port: 7790,
            token: "t".repeat(64),
            cert_sha256: None,
        };
        let mut aarch64 = vec![0; 64];
        aarch64[..6].copy_from_slice(b"\x7fELF\x02\x01");
        aarch64[18] = 183;
        for program in [aarch64, b"#!/bin/sh\n".to_vec()] {
            let env = crate::gate::GateEnv {
                authority: GateEpoch {
                    manager: &mgr,
                    epoch: mgr.activation_epoch.load(Ordering::SeqCst),
                },
                binary: Some(&program),
                gate_bin: "/opt/vm2api/bin/kin-proxy",
                overlap: false,
                rng: &crate::remote_fs::OsRng,
                cert_wait: Duration::ZERO,
            };
            let error = crate::gate::ensure_node_gate(&*conn.session, &host, &docker, &link, &env)
                .await
                .unwrap_err();
            assert_eq!(error.code, "gate_binary_invalid", "{}", error.message);
            assert!(error.message.contains("/opt/vm2api/bin/kin-proxy"));
        }
        assert_eq!(session.0.load(Ordering::SeqCst), 0, "the node was touched");
    }

    fn short_test_socket_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/v2c-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn standby_prewarm_then_sigusr2_promote_attaches_nodes_bridges_and_slot_relays() {
        let tmp = short_test_socket_dir("prom");

        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("node-d7c3910a", 1)).await.unwrap();
        repo.insert(&node_spec("node-541e7ea3", 2)).await.unwrap();

        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert(
            "node-d7c3910a".to_owned(),
            vec!["cf-slot-1".to_owned(), "cf-slot-2".to_owned()],
        );
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(false),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(false);

        // 1. Standby boot prewarms SSH links without binding relays or attaching into `links`.
        mgr.prewarm_links().await.unwrap();
        assert_eq!(mgr.prewarmed.lock().len(), 2);
        assert!(mgr.links.lock().is_empty());
        assert!(mgr.bridges.lock().is_empty());
        assert!(mgr.slot_relays.lock().is_empty());

        // Simulate a 3rd node added to PG while Standby was warm.
        repo.insert(&node_spec("node-ab46ee50", 3)).await.unwrap();

        // 2. SIGUSR2 promotion: flip role to Leader and invoke `promote_to_leader()`.
        hooks.leader.store(true, Ordering::Release);
        mgr.promote_to_leader().await.unwrap();

        // All 3 nodes MUST be registered in `links`, prewarmed map drained, links started
        // (not stuck in `Idle`), Docker bridges bound, AND slot relays bound without "节点不存在"!
        assert!(mgr.prewarmed.lock().is_empty());
        for nid in ["node-d7c3910a", "node-541e7ea3", "node-ab46ee50"] {
            let link = mgr
                .link(nid)
                .unwrap_or_else(|| panic!("promoted ClusterManager missing link for {nid}"));
            assert_ne!(
                link.state(),
                LinkState::Idle,
                "promoted node {nid} must initiate connection and not stay Idle"
            );
            assert!(
                mgr.bridges.lock().contains_key(nid),
                "promoted node {nid} must bind Docker bridge relay"
            );
            assert!(
                mgr.bridge_socket_path(nid).exists(),
                "promoted node {nid} docker.sock bridge must exist on disk"
            );
        }
        for slot in ["cf-slot-1", "cf-slot-2"] {
            assert!(
                mgr.slot_relays.lock().contains_key(slot),
                "promoted slot relay {slot} on node-d7c3910a must bind without 节点不存在"
            );
            let (ksock, wsock) = mgr.slot_relay_paths("node-d7c3910a", slot);
            assert!(ksock.exists(), "slot {slot} kernel.sock must exist");
            assert!(wsock.exists(), "slot {slot} worker.sock must exist");
        }

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    struct FlakyListRepo {
        inner: Arc<MemoryRepo>,
        fail_remaining: std::sync::atomic::AtomicUsize,
        list_calls: std::sync::atomic::AtomicUsize,
    }

    impl NodeRepo for FlakyListRepo {
        fn list(&self) -> crate::ssh::session::BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
            Box::pin(async move {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                let prev = self.fail_remaining.load(Ordering::SeqCst);
                if prev > 0 {
                    self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                    return Err(ClusterError::new(
                        503,
                        "pg_transient",
                        "simulated transient PG error",
                    ));
                }
                self.inner.list().await
            })
        }
        fn get<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
            self.inner.get(id)
        }
        fn secrets<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<crate::repo::NodeSecrets>>>
        {
            self.inner.secrets(id)
        }
        fn find_by_endpoint<'a>(
            &'a self,
            host: &'a str,
            port: u16,
            user: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
            self.inner.find_by_endpoint(host, port, user)
        }
        fn dependents_of<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>> {
            self.inner.dependents_of(id)
        }
        fn insert<'a>(
            &'a self,
            spec: &'a NodeSpec,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<NodeRecord>> {
            self.inner.insert(spec)
        }
        fn remove<'a>(&'a self, id: &'a str) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
            self.inner.remove(id)
        }
        fn platform<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
            self.inner.platform(id)
        }
        fn set_platform<'a>(
            &'a self,
            id: &'a str,
            platform: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
            self.inner.set_platform(id, platform)
        }
        fn direct_link<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<GateLink>>> {
            self.inner.direct_link(id)
        }
        fn set_direct_link<'a>(
            &'a self,
            id: &'a str,
            address: &'a str,
            port: u16,
            token: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
            self.inner.set_direct_link(id, address, port, token)
        }
        fn set_direct_link_cert<'a>(
            &'a self,
            id: &'a str,
            cert: Option<&'a str>,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
            self.inner.set_direct_link_cert(id, cert)
        }
        fn clear_direct_link<'a>(
            &'a self,
            id: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
            self.inner.clear_direct_link(id)
        }
        fn update<'a>(
            &'a self,
            id: &'a str,
            spec: &'a NodeSpec,
            expected_updated_at: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
            self.inner.update(id, spec, expected_updated_at)
        }
        fn update_label<'a>(
            &'a self,
            id: &'a str,
            label: &'a str,
            expected_updated_at: &'a str,
        ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
            self.inner.update_label(id, label, expected_updated_at)
        }
    }

    #[tokio::test]
    async fn p1_2_promote_retries_transient_pg_error_single_query_and_rolls_back_on_persistent_error()
     {
        let tmp = short_test_socket_dir("p12");

        let mem = Arc::new(MemoryRepo::default());
        mem.insert(&node_spec("node-a", 1)).await.unwrap();
        let flaky = Arc::new(FlakyListRepo {
            inner: mem.clone(),
            fail_remaining: std::sync::atomic::AtomicUsize::new(2),
            list_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("node-a".to_owned(), vec!["slot-a1".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            flaky.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(false);

        // 2 transient failures -> 3rd attempt succeeds, attaches node + slot relay,
        // and does NOT make a redundant 4th `repo.list()` call for `restore_slot_relays_for`.
        mgr.promote_to_leader().await.unwrap();
        assert_eq!(flaky.list_calls.load(Ordering::SeqCst), 3);
        assert!(mgr.link("node-a").is_some());
        assert!(mgr.slot_relays.lock().contains_key("slot-a1"));
        mgr.stop(true).await;

        // Persistent PG outage (> 4 attempts) MUST return Err and roll back `leader` to false!
        let persistent = Arc::new(FlakyListRepo {
            inner: mem.clone(),
            fail_remaining: std::sync::atomic::AtomicUsize::new(10),
            list_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mgr2 = ClusterManager::new(
            persistent.clone(),
            ManagerConfig {
                socket_dir: tmp.join("p2"),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr2.set_leader(false);
        let err = mgr2.promote_to_leader().await.unwrap_err();
        assert_eq!(err.code, "pg_transient");
        assert!(
            !mgr2.is_leader(),
            "failed promotion must roll back leader flag"
        );
        assert!(mgr2.links.lock().is_empty());

        // Self-healing health_tick: once PG recovers and node is unattached on Leader,
        // `health_tick()` re-attaches the missing node and its slot relays.
        persistent.fail_remaining.store(0, Ordering::SeqCst);
        mgr2.set_leader(true);
        mgr2.health_tick().await;
        assert!(mgr2.link("node-a").is_some());
        assert!(mgr2.slot_relays.lock().contains_key("slot-a1"));

        mgr2.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_3_promote_discards_stale_or_fatal_warm_links_and_adopts_unchanged() {
        let tmp = short_test_socket_dir("p13");

        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("node-same", 1)).await.unwrap();
        let edited_rec = repo.insert(&node_spec("node-edited", 2)).await.unwrap();
        repo.insert(&node_spec("node-fatal", 3)).await.unwrap();

        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(false),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(false);

        mgr.prewarm_links().await.unwrap();
        let warm_same = mgr.prewarmed.lock().get("node-same").unwrap().link.clone();
        let warm_edited = mgr
            .prewarmed
            .lock()
            .get("node-edited")
            .unwrap()
            .link
            .clone();

        // Replace `node-fatal`'s warm link with a deterministic fatal-auth link (`LinkState::Error`).
        let fatal_fp = mgr
            .prewarmed
            .lock()
            .get("node-fatal")
            .unwrap()
            .fingerprint
            .clone();
        let fatal_link = SshLink::new(
            "node-fatal",
            Arc::new(|| -> ConnectFut {
                Box::pin(async {
                    Err(ClusterError::new(
                        401,
                        "auth_failed",
                        "simulated fatal auth error",
                    ))
                })
            }),
            mgr.clock.clone(),
        );
        fatal_link.start();
        for _ in 0..40 {
            if fatal_link.state() == LinkState::Error {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fatal_link.state(), LinkState::Error);
        if let Some(old) = mgr.prewarmed.lock().insert(
            "node-fatal".to_owned(),
            PrewarmedLink {
                link: fatal_link.clone(),
                fingerprint: fatal_fp,
            },
        ) {
            old.link.stop();
        }

        // Edit `node-edited` password in PG while Standby is warm.
        let mut updated_spec = node_spec("node-edited", 2);
        updated_spec.password = Some("rotated-secret".to_owned());
        repo.update("node-edited", &updated_spec, &edited_rec.updated_at())
            .await
            .unwrap()
            .expect("node-edited update must succeed");

        // Promote to Leader!
        hooks.leader.store(true, Ordering::Release);
        mgr.promote_to_leader().await.unwrap();

        let live_same = mgr.link("node-same").unwrap();
        let live_edited = mgr.link("node-edited").unwrap();
        let live_fatal = mgr.link("node-fatal").unwrap();

        assert!(
            Arc::ptr_eq(&warm_same, &live_same),
            "unchanged warm link must be adopted without redialing"
        );
        assert!(
            !Arc::ptr_eq(&warm_edited, &live_edited),
            "edited node credentials must invalidate warm link and redial fresh"
        );
        assert!(
            !Arc::ptr_eq(&fatal_link, &live_fatal),
            "warm link in fatal LinkState::Error must be discarded and redialed fresh on promotion"
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn demotion_drains_gate_writer_and_fences_late_ssh_and_cert_results() {
        let tmp = short_test_socket_dir("gate-epoch");
        let repo = Arc::new(MemoryRepo::default());
        repo.set_direct_link("n", "localhost", 1234, "test")
            .await
            .unwrap();
        let cfg = repo.direct_link("n").await.unwrap().unwrap();
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".into(),
            },
            Arc::new(ToggleHooks {
                leader: AtomicBool::new(true),
                overlap: AtomicBool::new(false),
                slots_by_node: BTreeMap::new(),
            }),
        );
        let old = GateEpoch {
            manager: &mgr,
            epoch: mgr.activation_epoch.load(Ordering::Acquire),
        };
        let in_flight = old.enter().await.unwrap();
        let allowed = || old.current();
        let pin = repo.pin_gate_cert("n", &cfg, "stale", &allowed);
        let mut demote = std::pin::pin!(mgr.demote(false));
        tokio::select! {
            biased;
            _ = &mut demote => panic!("handover overtook a submitted gate operation"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(old.check().unwrap_err().code, "not_leader");
        assert!(!pin.await.unwrap());
        drop(in_flight);
        tokio::time::timeout(Duration::from_secs(1), demote)
            .await
            .unwrap();
        mgr.set_leader(true);
        assert!(old.enter().await.is_err());
        assert!(
            !repo
                .pin_gate_cert("n", &cfg, "stale", &allowed)
                .await
                .unwrap()
        );
        assert_eq!(repo.direct_link("n").await.unwrap(), Some(cfg));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test]
    async fn p1_1_demoted_standby_skips_ensure_gate_and_run_deferred_gates() {
        struct CountingSession {
            execs: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl SshSession for CountingSession {
            fn conn_id(&self) -> u64 {
                42
            }
            fn exec(
                &self,
                _cmd: &str,
            ) -> crate::ssh::session::BoxFut<
                '_,
                Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
            > {
                self.execs.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(crate::error::SshError::new("unexpected_exec")) })
            }
            fn streamlocal(
                &self,
                _socket_path: &str,
            ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>>
            {
                Box::pin(async { Err(crate::error::SshError::new("unexpected_streamlocal")) })
            }
            fn direct_tcpip(
                &self,
                _host: &str,
                _port: u16,
            ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>>
            {
                Box::pin(async { Err(crate::error::SshError::new("unexpected_tcpip")) })
            }
            fn sftp(
                &self,
            ) -> crate::ssh::session::BoxFut<
                '_,
                Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
            > {
                Box::pin(async { Err(crate::error::SshError::new("unexpected_sftp")) })
            }
            fn is_closed(&self) -> bool {
                false
            }
            fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn close(&self) {}
        }

        let tmp = short_test_socket_dir("p11");

        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("node-gate", 1)).await.unwrap();
        repo.set_direct_link("node-gate", "127.0.0.1", 19443, "tok-gate")
            .await
            .unwrap();

        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(false),
            overlap: AtomicBool::new(true),
            slots_by_node: BTreeMap::new(),
        });
        let mgr = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(false);
        let execs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        mgr.install_test_link(
            "node-gate",
            Arc::new(CountingSession {
                execs: execs.clone(),
            }),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        mgr.deferred_gates.lock().ids.insert("node-gate".to_owned());

        // While Standby / demoted, neither `ensure_gate` nor `run_deferred_gates` may touch SSH!
        assert!(mgr.ensure_gate("node-gate", false).await.is_ok());
        mgr.run_deferred_gates().await;
        assert_eq!(
            execs.load(Ordering::SeqCst),
            0,
            "demoted Standby must perform zero remote gate SSH operations"
        );
        assert!(
            mgr.deferred_gate_ids().contains(&"node-gate".to_owned()),
            "demoted run_deferred_gates must not discard deferred queue"
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_1_failed_relay_bind_aborts_promotion_unwinds_partial_and_health_tick_heals_dead_relays()
     {
        // Deliberate bind failure: overly long socket_dir exceeding Unix SUN_LEN (~104 bytes)
        // guarantees bind failure on node-2 / slot relays while node-1 or partial listeners must unwind.
        let long_base = short_test_socket_dir("bfail").join("a".repeat(95));
        std::fs::create_dir_all(&long_base).unwrap();

        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n1", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n1".to_owned(), vec!["s1".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let bad_mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: long_base.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        bad_mgr.set_leader(false);
        let err = bad_mgr.promote_to_leader().await.unwrap_err();
        assert!(
            !err.message.is_empty(),
            "deliberate bind failure must fail promote_to_leader"
        );
        assert!(
            !bad_mgr.is_leader(),
            "failed bind must unwind leadership flag"
        );
        assert!(
            bad_mgr.bridges.lock().is_empty(),
            "failed bridge must NEVER be cached in self.bridges"
        );
        assert!(
            bad_mgr.slot_relays.lock().is_empty(),
            "failed promotion must unwind all partial slot relays"
        );
        bad_mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(long_base.parent().unwrap());

        // Also test slot-relay bind failure unwinding an ALREADY-bound Docker bridge:
        let tmp = short_test_socket_dir("p11h");
        // Occupy the slot directory path with a regular file so bridge binds OK, slot relay fails!
        let blocking_slots_file = tmp.join("n1").join("slots");
        std::fs::create_dir_all(blocking_slots_file.parent().unwrap()).unwrap();
        std::fs::write(&blocking_slots_file, b"block-mkdir").unwrap();

        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(false);
        assert!(
            mgr.promote_to_leader().await.is_err(),
            "slot relay bind failure must fail promote_to_leader"
        );
        assert!(
            mgr.bridges.lock().is_empty(),
            "partial Docker bridge must be unwound when slot relay bind fails"
        );
        assert!(
            !mgr.bridge_socket_path("n1").exists(),
            "unwound Docker bridge socket file must be removed"
        );

        // Remove the blocker and promote cleanly; then kill bridge & slot relay on an ALREADY-ATTACHED
        // node and verify `health_tick()` repairs both!
        std::fs::remove_file(&blocking_slots_file).unwrap();
        mgr.promote_to_leader().await.unwrap();
        assert!(mgr.bridges.lock().get("n1").is_some_and(|b| b.alive()));
        assert!(
            mgr.slot_relays
                .lock()
                .get("s1")
                .is_some_and(|r| r.kernel.alive() && r.worker.alive())
        );

        // Stop bridge and kernel relay without detaching `n1` from `self.links`.
        mgr.bridges.lock().get("n1").unwrap().stop(true);
        mgr.slot_relays.lock().get("s1").unwrap().kernel.stop(true);
        assert!(!mgr.bridges.lock().get("n1").unwrap().alive());
        assert!(!mgr.slot_relays.lock().get("s1").unwrap().kernel.alive());

        // `health_tick` MUST heal missing/dead bridge AND slot relays even on already-attached `n1`!
        mgr.health_tick().await;
        assert!(
            mgr.bridges.lock().get("n1").is_some_and(|b| b.alive()),
            "health_tick must repair dead Docker bridge on already-attached node"
        );
        assert!(
            mgr.slot_relays
                .lock()
                .get("s1")
                .is_some_and(|r| r.kernel.alive() && r.worker.alive()),
            "health_tick must repair dead slot relays on already-attached node"
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_2_overlapping_promote_and_health_tick_with_delayed_secrets_share_winning_link() {
        struct DelayedSecretsRepo {
            inner: Arc<MemoryRepo>,
            secrets_calls: std::sync::atomic::AtomicUsize,
            delay_ms: u64,
        }
        impl NodeRepo for DelayedSecretsRepo {
            fn list(&self) -> crate::ssh::session::BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
                self.inner.list()
            }
            fn get<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.get(id)
            }
            fn secrets<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<crate::repo::NodeSecrets>>>
            {
                Box::pin(async move {
                    self.secrets_calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                    self.inner.secrets(id).await
                })
            }
            fn find_by_endpoint<'a>(
                &'a self,
                host: &'a str,
                port: u16,
                user: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
                self.inner.find_by_endpoint(host, port, user)
            }
            fn dependents_of<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>> {
                self.inner.dependents_of(id)
            }
            fn insert<'a>(
                &'a self,
                spec: &'a NodeSpec,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<NodeRecord>> {
                self.inner.insert(spec)
            }
            fn remove<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.remove(id)
            }
            fn platform<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<String>>> {
                self.inner.platform(id)
            }
            fn set_platform<'a>(
                &'a self,
                id: &'a str,
                platform: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_platform(id, platform)
            }
            fn direct_link<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<GateLink>>> {
                self.inner.direct_link(id)
            }
            fn set_direct_link<'a>(
                &'a self,
                id: &'a str,
                address: &'a str,
                port: u16,
                token: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_direct_link(id, address, port, token)
            }
            fn set_direct_link_cert<'a>(
                &'a self,
                id: &'a str,
                cert: Option<&'a str>,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.set_direct_link_cert(id, cert)
            }
            fn clear_direct_link<'a>(
                &'a self,
                id: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<()>> {
                self.inner.clear_direct_link(id)
            }
            fn update<'a>(
                &'a self,
                id: &'a str,
                spec: &'a NodeSpec,
                expected_updated_at: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.update(id, spec, expected_updated_at)
            }
            fn update_label<'a>(
                &'a self,
                id: &'a str,
                label: &'a str,
                expected_updated_at: &'a str,
            ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
                self.inner.update_label(id, label, expected_updated_at)
            }
        }

        let tmp = short_test_socket_dir("p12r");
        let mem = Arc::new(MemoryRepo::default());
        mem.insert(&node_spec("node-race", 1)).await.unwrap();
        let delayed = Arc::new(DelayedSecretsRepo {
            inner: mem,
            secrets_calls: std::sync::atomic::AtomicUsize::new(0),
            delay_ms: 60,
        });
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("node-race".to_owned(), vec!["slot-r1".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            delayed.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);

        // Run promotion and health_tick concurrently while secrets() is delayed 60ms.
        let (prom_res, _) = tokio::join!(mgr.promote_to_leader(), mgr.health_tick());
        prom_res.unwrap();

        // Per-node attach serialization guarantees `attach_with_fingerprint` ran ONCE:
        // exactly 1 link-watcher task (no second link replaced the winner), at most 2 secrets reads
        // (1 for `warm_node_fingerprint` + 1 for the single winning SshLink's connector), and the
        // Docker bridge + slot relays are bound to the winning link and alive.
        assert_eq!(
            mgr.link_watchers
                .lock()
                .get("node-race")
                .map_or(0, Vec::len),
            1,
            "overlapping promote_to_leader + health_tick must attach node-race exactly once"
        );
        assert!(
            delayed.secrets_calls.load(Ordering::SeqCst) <= 2,
            "expected at most 1 fingerprint + 1 winning SSH dial secret read, got {}",
            delayed.secrets_calls.load(Ordering::SeqCst)
        );
        assert_eq!(mgr.links.lock().len(), 1);
        assert!(mgr.link("node-race").is_some());
        assert!(
            mgr.bridges
                .lock()
                .get("node-race")
                .is_some_and(|b| b.alive())
        );
        assert!(
            mgr.slot_relays
                .lock()
                .get("slot-r1")
                .is_some_and(|r| r.kernel.alive() && r.worker.alive())
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_1_delayed_deferred_gate_racing_exclusivity_retries_immediately_without_orphaning() {
        struct NoopSession;
        impl SshSession for NoopSession {
            fn conn_id(&self) -> u64 {
                99
            }
            fn exec(
                &self,
                _cmd: &str,
            ) -> crate::ssh::session::BoxFut<
                '_,
                Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
            > {
                Box::pin(async { Err(crate::error::SshError::new("unused")) })
            }
            fn streamlocal(
                &self,
                _socket_path: &str,
            ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>>
            {
                Box::pin(async { Err(crate::error::SshError::new("unused")) })
            }
            fn direct_tcpip(
                &self,
                _host: &str,
                _port: u16,
            ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>>
            {
                Box::pin(async { Err(crate::error::SshError::new("unused")) })
            }
            fn sftp(
                &self,
            ) -> crate::ssh::session::BoxFut<
                '_,
                Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
            > {
                Box::pin(async { Err(crate::error::SshError::new("unused")) })
            }
            fn is_closed(&self) -> bool {
                false
            }
            fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn close(&self) {}
        }

        let tmp = short_test_socket_dir("p21g");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("node-g1", 1)).await.unwrap();
        repo.set_direct_link("node-g1", "127.0.0.1", 19443, "tok-g1")
            .await
            .unwrap();

        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(true),
            slots_by_node: BTreeMap::new(),
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks.clone(),
        );
        mgr.set_leader(true);
        mgr.install_test_link(
            "node-g1",
            Arc::new(NoopSession),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );

        let started_pass1 = Arc::new(tokio::sync::Notify::new());
        let release_pass1 = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(Mutex::new(Vec::<bool>::new()));

        let mgr_task = Arc::clone(&mgr);
        let s1 = Arc::clone(&started_pass1);
        let r1 = Arc::clone(&release_pass1);
        let calls_ref = Arc::clone(&calls);
        let gate_fut = tokio::spawn(async move {
            mgr_task
                .ensure_gate_with(
                    "node-g1",
                    true,
                    mgr_task.activation_epoch.load(Ordering::Acquire),
                    |_conn, _cfg, overlap| {
                        let s1 = Arc::clone(&s1);
                        let r1 = Arc::clone(&r1);
                        let calls_ref = Arc::clone(&calls_ref);
                        async move {
                            calls_ref.lock().push(overlap);
                            if overlap {
                                // Signal that pass 1 snapshotted overlap=true, then wait until
                                // exclusivity clears overlap and drains `run_deferred_gates()`.
                                s1.notify_one();
                                r1.notified().await;
                                Ok(Some(crate::gate::GateDeploy {
                                    changed: false,
                                    deferred: true,
                                    image: "vm2api-slot:latest".into(),
                                    cert_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                                }))
                            } else {
                                Ok(Some(crate::gate::GateDeploy {
                                    changed: true,
                                    deferred: false,
                                    image: "vm2api-slot:latest".into(),
                                    cert_sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                                }))
                            }
                        }
                    },
                )
                .await
        });

        // Wait until pass 1 is mid-flight with `overlap=true`.
        started_pass1.notified().await;
        // SIGHUP exclusivity arrives: overlap flips to false AND one-shot `run_deferred_gates` drains!
        hooks.overlap.store(false, Ordering::Release);
        mgr.run_deferred_gates().await;
        // Now pass 1 returns `deferred: true` AFTER the exclusive drain already completed!
        release_pass1.notify_one();

        gate_fut.await.unwrap().unwrap();

        // Must have immediately retried with overlap=false, installed the new cert, and left NO orphan!
        assert_eq!(
            *calls.lock(),
            vec![true, false],
            "late deferred gate result after exclusivity arrival must immediately retry with overlap=false"
        );
        assert!(
            mgr.deferred_gate_ids().is_empty(),
            "deferred_gates must not contain an orphaned node id"
        );
        let dl = repo.direct_link("node-g1").await.unwrap().unwrap();
        assert_eq!(
            dl.cert_sha256.as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );

        // A gate result from before demotion must not pin its certificate even if leadership
        // has already been regained by the time the SSH request finishes.
        mgr.ensure_gate_with(
            "node-g1",
            true,
            mgr.activation_epoch.load(Ordering::Acquire),
            |_, _, _| async {
                mgr.demote_relays(false);
                mgr.set_leader(true);
                Ok(Some(crate::gate::GateDeploy {
                    changed: true,
                    deferred: false,
                    image: "vm2api-slot:latest".into(),
                    cert_sha256: "stale".into(),
                }))
            },
        )
        .await
        .unwrap();
        assert_eq!(repo.direct_link("node-g1").await.unwrap().unwrap(), dl);

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round20_p1_1_multithread_prewarm_ready_and_attachment_never_deadlock() {
        let tmp = short_test_socket_dir("r20p11");
        let repo = Arc::new(MemoryRepo::default());
        for i in 0..8u16 {
            repo.insert(&node_spec(&format!("node-mt-{i}"), i + 1))
                .await
                .unwrap();
        }
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: BTreeMap::new(),
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(false);
        mgr.prewarm_links().await.unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..3 {
            let m = Arc::clone(&mgr);
            let s = Arc::clone(&stop);
            readers.push(tokio::spawn(async move {
                while !s.load(Ordering::Acquire) {
                    let _ = m
                        .prewarm_ready(Duration::from_millis(1), Duration::from_millis(1))
                        .await;
                    tokio::task::yield_now().await;
                }
            }));
        }

        // Concurrently attach/adopt links across multiple rounds under a hard timeout:
        // any lock-order inversion between `links` and `prewarmed` would deadlock here.
        let attach_mgr = Arc::clone(&mgr);
        tokio::time::timeout(Duration::from_secs(10), async move {
            for round in 0..10 {
                if round % 2 == 0 {
                    attach_mgr.start().await.unwrap();
                } else {
                    // Reset links back to prewarmed to repeatedly hammer the adoption lock path.
                    for id in attach_mgr.node_ids() {
                        if let Some(l) = attach_mgr.links.lock().remove(&id) {
                            l.stop();
                        }
                    }
                    attach_mgr.prewarm_links().await.unwrap();
                }
            }
        })
        .await
        .expect("prewarm_ready + attach_with_fingerprint must never deadlock");

        stop.store(true, Ordering::Release);
        for r in readers {
            r.await.unwrap();
        }

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn round20_p1_2_multithread_concurrent_promote_and_health_tick_barrier_preserves_live_slot_relays()
     {
        let tmp = short_test_socket_dir("r20p12");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-slot", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-slot".to_owned(), vec!["vm-race".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);

        // Force both `promote_to_leader` and `health_tick` on two OS worker threads to hit
        // `ensure_slot_relays_inner` for `vm-race` at the exact same instant.
        *mgr.pre_slot_bind_barrier.lock() = Some(Arc::new(tokio::sync::Barrier::new(2)));

        let m1 = Arc::clone(&mgr);
        let m2 = Arc::clone(&mgr);
        let t1 = tokio::spawn(async move { m1.promote_to_leader().await });
        let t2 = tokio::spawn(async move {
            m2.health_tick().await;
        });

        let (r1, r2) = tokio::time::timeout(Duration::from_secs(10), async {
            (t1.await.unwrap(), t2.await)
        })
        .await
        .expect("concurrent promote_to_leader + health_tick must complete without deadlock");
        r1.expect("promote_to_leader must succeed");
        r2.unwrap();
        *mgr.pre_slot_bind_barrier.lock() = None;

        // Verify a single live relay pair is published AND both Unix sockets are actually
        // bound & connectable on disk (neither thread unlinked the winner!).
        assert!(
            mgr.slot_relays
                .lock()
                .get("vm-race")
                .is_some_and(|r| r.node_id == "n-slot" && r.kernel.alive() && r.worker.alive()),
            "slot relay pair must remain alive in slot_relays"
        );
        let (kp, wp) = mgr.slot_relay_paths("n-slot", "vm-race");
        assert!(
            kp.exists() && wp.exists(),
            "both relay sockets must exist on disk"
        );
        let _kconn = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("kernel.sock must accept connections (not unlinked by racing thread)");
        let _wconn = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("worker.sock must accept connections (not unlinked by racing thread)");

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn round20_p1_3_failed_promotion_rolls_back_and_retry_after_pg_edit_dials_new_identity() {
        let tmp = short_test_socket_dir("r20p13");
        let repo = Arc::new(MemoryRepo::default());
        let initial_rec = repo.insert(&node_spec("n-edit", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-edit".to_owned(), vec!["vm-e1".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(false);

        // Prewarm with old endpoint/password, then block slot relay bind so 1st promotion fails!
        mgr.prewarm_links().await.unwrap();
        let old_warm_link = mgr.prewarmed.lock().get("n-edit").unwrap().link.clone();
        let blocking_slots_file = tmp.join("n-edit").join("slots");
        std::fs::create_dir_all(blocking_slots_file.parent().unwrap()).unwrap();
        std::fs::write(&blocking_slots_file, b"block-mkdir").unwrap();

        assert!(
            mgr.promote_to_leader().await.is_err(),
            "1st promotion must fail on blocked slot relay dir"
        );
        // Rollback must have unwound BOTH listeners AND the newly attached link/watchers!
        assert!(
            mgr.link("n-edit").is_none(),
            "failed promotion must roll back newly attached link so retry cannot reuse stale identity"
        );
        assert!(mgr.bridges.lock().is_empty());
        assert!(mgr.slot_relays.lock().is_empty());

        // Edit the same node ID's endpoint & password in PG between failure and retry.
        let mut edited = node_spec("n-edit", 2222);
        edited.host = "127.0.0.2".to_owned();
        edited.password = Some("new-rotated-pass".to_owned());
        let rec2 = repo
            .update("n-edit", &edited, &initial_rec.updated_at())
            .await
            .unwrap()
            .expect("node edit must succeed");
        std::fs::remove_file(&blocking_slots_file).unwrap();

        // Retry promotion: MUST dial a brand-new link matching the edited PG fingerprint!
        mgr.promote_to_leader().await.unwrap();
        let retried_link = mgr.link("n-edit").expect("retry must attach n-edit");
        assert!(
            !Arc::ptr_eq(&old_warm_link, &retried_link),
            "retry after failed promotion + PG edit must NOT reuse pre-edit link"
        );
        let expected_fp = mgr
            .warm_node_fingerprint(&rec2, std::slice::from_ref(&rec2))
            .await
            .unwrap();
        assert_eq!(
            mgr.link_fingerprints.lock().get("n-edit").cloned(),
            Some(expected_fp)
        );

        // Case 2: Even if a link WAS retained from an earlier successful promotion (not rolled back),
        // a subsequent PG edit + promotion MUST detect the fingerprint mismatch and replace it!
        let mut edited2 = edited.clone();
        edited2.port = 2223;
        edited2.password = Some("third-pass".to_owned());
        let rec3 = repo
            .update("n-edit", &edited2, &rec2.updated_at())
            .await
            .unwrap()
            .expect("second node edit must succeed");
        mgr.demote_relays(true);
        mgr.promote_to_leader().await.unwrap();
        let replaced_link = mgr
            .link("n-edit")
            .expect("second promotion must attach n-edit");
        assert!(
            !Arc::ptr_eq(&retried_link, &replaced_link),
            "revalidation on promotion must replace retained link whose PG fingerprint changed"
        );
        let expected_fp3 = mgr
            .warm_node_fingerprint(&rec3, std::slice::from_ref(&rec3))
            .await
            .unwrap();
        assert_eq!(
            mgr.link_fingerprints.lock().get("n-edit").cloned(),
            Some(expected_fp3)
        );

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round21_p1_1_multithread_public_drop_slot_relays_serializes_with_concurrent_rebind() {
        let tmp = short_test_socket_dir("r21p11");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-drop", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-drop".to_owned(), vec!["vm-drop".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);
        mgr.promote_to_leader().await.unwrap();
        assert!(mgr.has_slot_relays("vm-drop"));

        let entered = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let fired = Arc::new(AtomicBool::new(false));
        {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let fired = Arc::clone(&fired);
            *mgr.after_slot_drop_remove_hook.lock() = Some(Arc::new(move |vm_id: &str| {
                if vm_id == "vm-drop" && !fired.swap(true, Ordering::AcqRel) {
                    {
                        let mut flag = entered.0.lock().unwrap();
                        *flag = true;
                        entered.1.notify_all();
                    }
                    let mut go = release.0.lock().unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !*go {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                        go = g;
                    }
                }
            }));
        }

        // Thread 1: public `drop_slot_relays("vm-drop")` pauses right after removing from map,
        // BEFORE inode-checked `stop` and empty-only `remove_dir`.
        let m_drop = Arc::clone(&mgr);
        let drop_task = tokio::task::spawn_blocking(move || {
            m_drop.drop_slot_relays("vm-drop");
        });

        // Wait until teardown has removed the map entry and paused before slot-dir cleanup.
        let entered_wait = Arc::clone(&entered);
        tokio::task::spawn_blocking(move || {
            let mut flag = entered_wait.0.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !*flag {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for drop_slot_relays hook"
                );
                let (g, _) = entered_wait.1.wait_timeout(flag, rem).unwrap();
                flag = g;
            }
        })
        .await
        .unwrap();
        assert!(
            !mgr.has_slot_relays("vm-drop"),
            "map entry must be removed while teardown is paused before slot-dir cleanup"
        );

        // Thread 2: concurrent rebind on the exact same `vm-drop` while teardown is paused.
        let m_rebind = Arc::clone(&mgr);
        let rebind_task =
            tokio::spawn(async move { m_rebind.ensure_slot_relays("n-drop", "vm-drop").await });

        // Give the rebind task time to contend on the per-slot lock; it MUST wait until teardown
        // finishes its slot-dir cleanup rather than publishing replacement sockets mid-teardown.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !mgr.has_slot_relays("vm-drop"),
            "rebind must remain serialized behind public drop_slot_relays until teardown completes"
        );

        // Resume teardown so it runs inode-checked `stop` + empty-only `remove_dir`, then releases
        // the slot lock.
        {
            let mut go = release.0.lock().unwrap();
            *go = true;
            release.1.notify_all();
        }

        let (drop_res, rebind_res) = tokio::time::timeout(Duration::from_secs(10), async {
            (drop_task.await, rebind_task.await.unwrap())
        })
        .await
        .expect("concurrent drop_slot_relays + ensure_slot_relays must not deadlock");
        drop_res.unwrap();
        let (kp, wp) = rebind_res.expect("replacement rebind must succeed");
        *mgr.after_slot_drop_remove_hook.lock() = None;

        // Replacement relay pair MUST survive intact in `slot_relays` and accept connections on disk.
        let winning_link = mgr.link("n-drop").unwrap();
        assert!(
            mgr.slot_relays.lock().get("vm-drop").is_some_and(|r| {
                r.node_id == "n-drop"
                    && Arc::ptr_eq(&r.link, &winning_link)
                    && r.kernel.alive()
                    && r.worker.alive()
            }),
            "replacement slot relay entry must survive public teardown"
        );
        assert!(
            kp.exists() && wp.exists(),
            "replacement kernel.sock and worker.sock must survive teardown slot-dir cleanup"
        );
        let _kconn = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("replacement kernel.sock must remain connectable");
        let _wconn = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("replacement worker.sock must remain connectable");

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round21_p1_2_multithread_inflight_health_repair_vs_same_id_edit_and_promotion_retry() {
        let tmp = short_test_socket_dir("r21p12");
        let repo = Arc::new(MemoryRepo::default());
        let initial_rec = repo.insert(&node_spec("n-retry", 1)).await.unwrap();
        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-retry".to_owned(), vec!["vm-retry".to_owned()]);
        let hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let mgr = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            hooks,
        );
        mgr.set_leader(true);

        // Initial promotion attaches `old_link` and binds `vm-retry`.
        mgr.promote_to_leader().await.unwrap();
        let old_link = mgr.link("n-retry").unwrap();
        // Drop `vm-retry` so it is unpublished when health repair starts (matching the exact
        // interleaving where promotion's detach snapshots only published slot_relays keys).
        mgr.drop_slot_relays("vm-retry");
        assert!(!mgr.has_slot_relays("vm-retry"));

        let captured = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let fired = Arc::new(AtomicBool::new(false));
        {
            let captured = Arc::clone(&captured);
            let release = Arc::clone(&release);
            let fired = Arc::clone(&fired);
            let old_link_ref = Arc::clone(&old_link);
            *mgr.before_slot_publish_hook.lock() = Some(Arc::new(
                move |nid: &str, vid: &str, link: &Arc<SshLink>| {
                    if nid == "n-retry"
                        && vid == "vm-retry"
                        && Arc::ptr_eq(link, &old_link_ref)
                        && !fired.swap(true, Ordering::AcqRel)
                    {
                        {
                            let mut flag = captured.0.lock().unwrap();
                            *flag = true;
                            captured.1.notify_all();
                        }
                        let mut go = release.0.lock().unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !*go {
                            let rem = deadline.saturating_duration_since(std::time::Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                            go = g;
                        }
                    }
                },
            ));
        }

        // Thread 1: in-flight health repair retains `old_link` without revalidation, captures it
        // in the relay closures, starts the sockets, and pauses right before final publication.
        let m_repair = Arc::clone(&mgr);
        let repair_task = tokio::spawn(async move {
            m_repair.health_tick().await;
        });

        let captured_wait = Arc::clone(&captured);
        tokio::task::spawn_blocking(move || {
            let mut flag = captured_wait.0.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !*flag {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for health repair to capture old link"
                );
                let (g, _) = captured_wait.1.wait_timeout(flag, rem).unwrap();
                flag = g;
            }
        })
        .await
        .unwrap();

        // While health repair is paused holding `old_link`, edit `n-retry` endpoint & password
        // in PG and trigger a promotion retry.
        let mut edited = node_spec("n-retry", 2222);
        edited.host = "127.0.0.2".to_owned();
        edited.password = Some("rotated-retry-pass".to_owned());
        repo.update("n-retry", &edited, &initial_rec.updated_at())
            .await
            .unwrap()
            .expect("same-ID node edit must succeed");

        let m_promote = Arc::clone(&mgr);
        let promote_task = tokio::spawn(async move { m_promote.promote_to_leader().await });

        // Wait until promotion has rejected `old_link`'s fingerprint, stopped `old_link`, and
        // installed the NEW winning link in `self.links` (before releasing the paused repair!).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let winning_link = loop {
            if let Some(cur) = mgr.link("n-retry")
                && !Arc::ptr_eq(&cur, &old_link)
            {
                break cur;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for promotion retry to replace old_link"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(
            !mgr.has_slot_relays("vm-retry"),
            "paused stale repair must not have published before barrier release"
        );

        // Release the paused health repair: atomic publication check MUST reject `old_link`,
        // clean up its sockets, and let promotion publish a pair bound to `winning_link`.
        {
            let mut go = release.0.lock().unwrap();
            *go = true;
            release.1.notify_all();
        }

        let (repair_res, promote_res) = tokio::time::timeout(Duration::from_secs(10), async {
            (repair_task.await, promote_task.await.unwrap())
        })
        .await
        .expect("paused repair + promotion retry must complete without deadlock");
        repair_res.unwrap();
        promote_res.expect("promotion retry must succeed");
        *mgr.before_slot_publish_hook.lock() = None;

        // (a) Stale repair MUST NOT leave `old_link` bound, and (b) the published relay pair
        // MUST use `winning_link` and accept connections on disk.
        assert!(
            mgr.link("n-retry")
                .is_some_and(|cur| Arc::ptr_eq(&cur, &winning_link)),
            "winning_link must remain active in self.links"
        );
        assert!(
            mgr.slot_relays.lock().get("vm-retry").is_some_and(|r| {
                r.node_id == "n-retry"
                    && Arc::ptr_eq(&r.link, &winning_link)
                    && !Arc::ptr_eq(&r.link, &old_link)
                    && r.kernel.alive()
                    && r.worker.alive()
            }),
            "published slot relay pair must be bound to winning_link, never stopped old_link"
        );
        let (kp, wp) = mgr.slot_relay_paths("n-retry", "vm-retry");
        assert!(kp.exists() && wp.exists());
        let _kconn = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("winning kernel.sock must accept connections");
        let _wconn = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("winning worker.sock must accept connections");

        // Also verify reuse check directly rejects a mismatched `SshLink` even when sockets are
        // alive: simulate a stale `SlotRelays.link` pointing at `old_link`, verify
        // `slot_bridge_alive` reports unhealthy and `ensure_slot_relays` rebinds to `winning_link`.
        mgr.slot_relays.lock().get_mut("vm-retry").unwrap().link = old_link.clone();
        assert!(
            !mgr.slot_bridge_alive("n-retry", "vm-retry").1,
            "slot_bridge_alive must treat relay bound to outdated SshLink as unhealthy"
        );
        let (kp2, wp2) = mgr.ensure_slot_relays("n-retry", "vm-retry").await.unwrap();
        assert!(
            mgr.slot_relays
                .lock()
                .get("vm-retry")
                .is_some_and(|r| Arc::ptr_eq(&r.link, &winning_link)
                    && r.kernel.alive()
                    && r.worker.alive()),
            "ensure_slot_relays must NOT reuse a relay bound to an outdated SshLink"
        );
        let _kconn2 = tokio::net::UnixStream::connect(&kp2)
            .await
            .expect("rebound kernel.sock must accept connections");
        let _wconn2 = tokio::net::UnixStream::connect(&wp2)
            .await
            .expect("rebound worker.sock must accept connections");

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round22_p1_two_manager_demoted_repair_drains_and_never_deletes_successor_sockets() {
        let tmp = short_test_socket_dir("r22bg");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-bg", 1)).await.unwrap();

        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-bg".to_owned(), vec!["vm-bg".to_owned()]);
        let blue_hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: slots_by_node.clone(),
        });
        let green_hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(false),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });

        let blue = ClusterManager::new(
            repo.clone(),
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            blue_hooks.clone(),
        );
        let green = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: "127.0.0.1".to_owned(),
            },
            green_hooks.clone(),
        );
        blue.set_leader(true);
        green.set_leader(false);

        // Blue starts as Leader, then drops `vm-bg` so `vm-bg` is unpublished when Blue's
        // health repair binds both sockets and pauses before publication.
        blue.promote_to_leader().await.unwrap();
        blue.drop_slot_relays("vm-bg");
        assert!(!blue.has_slot_relays("vm-bg"));

        let bound_blue = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release_blue = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let fired = Arc::new(AtomicBool::new(false));
        {
            let bound_blue = Arc::clone(&bound_blue);
            let release_blue = Arc::clone(&release_blue);
            let fired = Arc::clone(&fired);
            *blue.before_slot_publish_hook.lock() = Some(Arc::new(
                move |nid: &str, vid: &str, _link: &Arc<SshLink>| {
                    if nid == "n-bg" && vid == "vm-bg" && !fired.swap(true, Ordering::AcqRel) {
                        {
                            let mut flag = bound_blue.0.lock().unwrap();
                            *flag = true;
                            bound_blue.1.notify_all();
                        }
                        let mut go = release_blue.0.lock().unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !*go {
                            let rem = deadline.saturating_duration_since(std::time::Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            let (g, _) = release_blue.1.wait_timeout(go, rem).unwrap();
                            go = g;
                        }
                    }
                },
            ));
        }

        // 1. Start Blue's health repair and wait until it has bound both sockets on disk and
        //    paused right before final publication.
        let blue_for_repair = Arc::clone(&blue);
        let repair_task = tokio::spawn(async move {
            blue_for_repair.health_tick().await;
        });
        let bound_wait = Arc::clone(&bound_blue);
        tokio::task::spawn_blocking(move || {
            let mut flag = bound_wait.0.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !*flag {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for Blue health repair to bind sockets"
                );
                let (g, _) = bound_wait.1.wait_timeout(flag, rem).unwrap();
                flag = g;
            }
        })
        .await
        .unwrap();

        // 2. Call `blue.demote_relays(false)` on another thread: it MUST flip Blue out of Leader
        //    immediately AND wait to drain Blue's in-flight bind before returning.
        blue_hooks.leader.store(false, Ordering::Release);
        let blue_for_demote = Arc::clone(&blue);
        let demote_task = tokio::task::spawn_blocking(move || {
            blue_for_demote.demote_relays(false);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !blue.is_leader(),
            "blue.demote_relays must clear leadership immediately"
        );
        assert!(
            !demote_task.is_finished(),
            "blue.demote_relays(false) must drain in-flight slot relay bind before returning"
        );

        // 3. Even if Green promotes and binds new live sockets at the exact same shared paths
        //    BEFORE Blue's stale repair resumes and runs its failure cleanup:
        green_hooks.leader.store(true, Ordering::Release);
        green.promote_to_leader().await.unwrap();
        let (kp, wp) = green.slot_relay_paths("n-bg", "vm-bg");
        assert!(kp.exists() && wp.exists());
        assert!(
            green.slot_bridge_alive("n-bg", "vm-bg").1,
            "Green slot bridge must be alive right after promotion"
        );
        let _gk1 = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("Green kernel.sock must accept connections before Blue resumes");
        let _gw1 = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("Green worker.sock must accept connections before Blue resumes");

        // 4. Release Blue's paused repair: Blue fails final validation, runs inode-owned `stop` +
        //    empty-only `remove_dir` (NOT `remove_dir_all`), and `demote_task` completes.
        {
            let mut go = release_blue.0.lock().unwrap();
            *go = true;
            release_blue.1.notify_all();
        }
        let (repair_res, demote_res) = tokio::time::timeout(Duration::from_secs(10), async {
            (repair_task.await, demote_task.await)
        })
        .await
        .expect("Blue repair and demote_relays must drain cleanly without deadlock");
        repair_res.unwrap();
        demote_res.unwrap();
        *blue.before_slot_publish_hook.lock() = None;

        // 5. Verify Green's live sockets survived untouched and accept fresh connections!
        assert!(
            !blue.has_slot_relays("vm-bg"),
            "demoted Blue must not publish stale repair"
        );
        assert!(
            kp.exists() && wp.exists(),
            "Green kernel.sock and worker.sock must survive demoted Blue cleanup"
        );
        assert!(
            green.slot_bridge_alive("n-bg", "vm-bg").1,
            "Green slot_bridge_alive must stay true after Blue repair exits"
        );
        let _gk2 = tokio::net::UnixStream::connect(&kp)
            .await
            .expect("Green kernel.sock must accept fresh connections after Blue repair exits");
        let _gw2 = tokio::net::UnixStream::connect(&wp)
            .await
            .expect("Green worker.sock must accept fresh connections after Blue repair exits");

        // 6. Cross-color public `drop_slot_relays` safety: even if Blue still had an entry for a
        //    shared slot path that Green rebound with new inodes, `blue.drop_slot_relays` MUST
        //    NOT delete Green's sockets or directory.
        blue_hooks.leader.store(true, Ordering::Release);
        blue.set_leader(true);
        let _ = blue.ensure_slot_relays("n-bg", "vm-bg2").await.unwrap();
        let (kp2, wp2) = green.ensure_slot_relays("n-bg", "vm-bg2").await.unwrap();
        blue.drop_slot_relays("vm-bg2");
        assert!(
            kp2.exists() && wp2.exists(),
            "cross-color blue.drop_slot_relays must not remove Green's rebound sockets"
        );
        assert!(
            green.slot_bridge_alive("n-bg", "vm-bg2").1,
            "Green vm-bg2 relay must remain alive after Blue's public drop_slot_relays"
        );
        let _gk3 = tokio::net::UnixStream::connect(&kp2)
            .await
            .expect("Green vm-bg2 kernel.sock must accept fresh connections");
        let _gw3 = tokio::net::UnixStream::connect(&wp2)
            .await
            .expect("Green vm-bg2 worker.sock must accept fresh connections");

        green.stop(true).await;
        blue.stop(false).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Which Blue repair path the Round 23 two-manager test drives.
    #[derive(Clone, Copy, Debug)]
    enum R23Repair {
        HealthTick,
        HealSlotBridges,
    }

    /// Round 23 P1 harness: two managers share one socket root; Blue's Docker bridge repair is
    /// paused at `stage` (`pre_guard` = after reading Leader but before taking the bridge guard,
    /// `pre_bind` = inside the guard right before `bridge.start()`), Blue is demoted, Green is
    /// promoted and serves `docker.sock`, then Blue is released. Green's `docker.sock` must survive
    /// and accept fresh connections after Blue's repair exits.
    async fn round23_two_manager_bridge_case(repair: R23Repair, stage: &'static str) {
        let tmp = short_test_socket_dir("r23br");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-br", 1)).await.unwrap();

        let mut slots_by_node = BTreeMap::new();
        slots_by_node.insert("n-br".to_owned(), vec!["vm-br".to_owned()]);
        let blue_hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(true),
            overlap: AtomicBool::new(false),
            slots_by_node: slots_by_node.clone(),
        });
        let green_hooks = Arc::new(ToggleHooks {
            leader: AtomicBool::new(false),
            overlap: AtomicBool::new(false),
            slots_by_node,
        });
        let cfg = || ManagerConfig {
            socket_dir: tmp.clone(),
            public_ip: "127.0.0.1".to_owned(),
        };
        let blue = ClusterManager::new(repo.clone(), cfg(), blue_hooks.clone());
        let green = ClusterManager::new(repo, cfg(), green_hooks.clone());
        blue.set_leader(true);
        green.set_leader(false);

        blue.promote_to_leader().await.unwrap();
        let sock = blue.bridge_socket_path("n-br");
        assert_eq!(sock, green.bridge_socket_path("n-br"));
        assert!(sock.exists());
        // Kill Blue's bridge (path removed) so the next repair rebinds `docker.sock`.
        blue.bridges.lock().get("n-br").unwrap().stop(true);
        assert!(!sock.exists());

        let paused = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let fired = Arc::new(AtomicBool::new(false));
        {
            let paused = Arc::clone(&paused);
            let release = Arc::clone(&release);
            let fired = Arc::clone(&fired);
            *blue.bridge_op_hook.lock() = Some(Arc::new(move |nid: &str, at: &'static str| {
                if nid == "n-br" && at == stage && !fired.swap(true, Ordering::AcqRel) {
                    {
                        let mut flag = paused.0.lock().unwrap();
                        *flag = true;
                        paused.1.notify_all();
                    }
                    let mut go = release.0.lock().unwrap();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !*go {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = release.1.wait_timeout(go, rem).unwrap();
                        go = g;
                    }
                }
            }));
        }

        // 1. Blue's repair reads Leader and pauses at `stage`.
        let blue_repair = Arc::clone(&blue);
        let repair_task = tokio::spawn(async move {
            match repair {
                R23Repair::HealthTick => {
                    blue_repair.health_tick().await;
                    Ok(Vec::new())
                }
                R23Repair::HealSlotBridges => {
                    blue_repair.heal_slot_bridges("n-br", "vm-br", false).await
                }
            }
        });
        let paused_wait = Arc::clone(&paused);
        tokio::task::spawn_blocking(move || {
            let mut flag = paused_wait.0.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !*flag {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for Blue bridge repair at {stage}"
                );
                let (g, _) = paused_wait.1.wait_timeout(flag, rem).unwrap();
                flag = g;
            }
        })
        .await
        .unwrap();

        // 2. Demote Blue on another thread. Inside the bridge guard (`pre_bind`) demotion MUST
        //    wait for the in-flight bind to drain; before the guard (`pre_guard`) it may return,
        //    and Blue's resumed repair must then be rejected inside the guard before binding.
        blue_hooks.leader.store(false, Ordering::Release);
        let blue_demote = Arc::clone(&blue);
        let demote_task = tokio::task::spawn_blocking(move || blue_demote.demote_relays(false));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !blue.is_leader(),
            "demote_relays must clear leadership immediately"
        );
        let pending_demote = if stage == "pre_bind" {
            assert!(
                !demote_task.is_finished(),
                "demote_relays(false) must drain Blue's in-flight Docker bridge bind ({repair:?})"
            );
            Some(demote_task)
        } else {
            tokio::time::timeout(Duration::from_secs(5), demote_task)
                .await
                .expect("demote_relays must not block on a repair that has not taken the guard")
                .unwrap();
            None
        };

        // 3. Promote Green: it binds the shared `docker.sock` and accepts a live connection.
        green_hooks.leader.store(true, Ordering::Release);
        green.set_leader(true);
        green.promote_to_leader().await.unwrap();
        assert!(sock.exists());
        assert!(green.bridges.lock().get("n-br").is_some_and(|b| b.alive()));
        let _g1 = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("Green docker.sock must accept connections before Blue resumes");

        // 4. Release Blue's paused repair; everything must drain without deadlock.
        {
            let mut go = release.0.lock().unwrap();
            *go = true;
            release.1.notify_all();
        }
        let repair_res = tokio::time::timeout(Duration::from_secs(10), repair_task)
            .await
            .expect("Blue repair must finish without deadlock")
            .unwrap();
        if let Some(t) = pending_demote {
            tokio::time::timeout(Duration::from_secs(10), t)
                .await
                .expect("demote_relays must complete once Blue's bridge guard is released")
                .unwrap();
        }
        *blue.bridge_op_hook.lock() = None;
        if let R23Repair::HealSlotBridges = repair {
            let err = repair_res.expect_err("demoted heal_slot_bridges must be rejected");
            assert_eq!(err.code, "not_leader");
        }

        // 5. Green's `docker.sock` survives Blue's stale repair and accepts FRESH connections.
        assert!(
            blue.bridges.lock().is_empty(),
            "demoted Blue must not publish a bridge"
        );
        assert!(
            sock.exists(),
            "Green docker.sock must survive Blue's stale repair ({repair:?} @ {stage})"
        );
        assert!(
            green.bridges.lock().get("n-br").is_some_and(|b| b.alive()),
            "Green Docker bridge must stay alive after Blue's repair exits ({repair:?} @ {stage})"
        );
        let _g2 = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("Green docker.sock must accept fresh connections after Blue's repair exits");
        assert!(
            green.slot_bridge_alive("n-br", "vm-br").1,
            "Green slot_bridge_alive must stay true after Blue's repair exits ({repair:?} @ {stage})"
        );

        green.stop(true).await;
        blue.stop(false).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round23_p1_two_manager_demoted_bridge_repair_never_unlinks_successor_docker_sock() {
        round23_two_manager_bridge_case(R23Repair::HealthTick, "pre_guard").await;
        round23_two_manager_bridge_case(R23Repair::HealthTick, "pre_bind").await;
        round23_two_manager_bridge_case(R23Repair::HealSlotBridges, "pre_guard").await;
        round23_two_manager_bridge_case(R23Repair::HealSlotBridges, "pre_bind").await;
    }

    struct WedgedSession {
        id: u64,
        closed: std::sync::atomic::AtomicBool,
    }

    impl SshSession for WedgedSession {
        fn conn_id(&self) -> u64 {
            self.id
        }
        fn exec(
            &self,
            _command: &str,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<crate::ssh::session::ExecChannel, crate::error::SshError>,
        > {
            Box::pin(async { Err(crate::error::SshError::new("exec timed out")) })
        }
        fn streamlocal(
            &self,
            _socket_path: &str,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("streamlocal timed out")) })
        }
        fn direct_tcpip(
            &self,
            _host: &str,
            _port: u16,
        ) -> crate::ssh::session::BoxFut<'_, Result<BoxIo, crate::error::SshError>> {
            Box::pin(async { Err(crate::error::SshError::new("direct_tcpip timed out")) })
        }
        fn sftp(
            &self,
        ) -> crate::ssh::session::BoxFut<
            '_,
            Result<Arc<dyn crate::ssh::sftp::Sftp>, crate::error::SshError>,
        > {
            Box::pin(async { Err(crate::error::SshError::new("sftp timed out")) })
        }
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
        fn closed(&self) -> crate::ssh::session::BoxFut<'_, ()> {
            // Simulates a keepalive-alive session whose channel opens are deadlocked:
            // `closed()` never fires on its own!
            Box::pin(std::future::pending())
        }
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn wedged_ssh_session_reconnects_after_two_consecutive_failed_health_checks() {
        let tmp = short_test_socket_dir("wedged-wd");
        let repo = Arc::new(MemoryRepo::default());
        repo.insert(&node_spec("n-wedged", 1)).await.unwrap();
        let mgr = ClusterManager::new(
            repo,
            ManagerConfig {
                socket_dir: tmp.clone(),
                public_ip: String::new(),
            },
            Arc::new(ToggleHooks {
                leader: AtomicBool::new(true),
                overlap: AtomicBool::new(false),
                slots_by_node: BTreeMap::new(),
            }),
        );
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wedged = Arc::new(WedgedSession {
            id: 777,
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        mgr.install_test_link("n-wedged", wedged.clone(), reconnects.clone());

        // Strike 1: records failure, does not tear down yet (guards against single transient blip).
        mgr.check_health("n-wedged").await;
        assert_eq!(reconnects.load(Ordering::SeqCst), 0);
        assert!(!wedged.is_closed());

        // Strike 2: forces link.reconnect(), closing the wedged session and dialing fresh.
        mgr.check_health("n-wedged").await;
        tokio::task::yield_now().await;
        assert_eq!(reconnects.load(Ordering::SeqCst), 1);
        assert!(wedged.is_closed());

        mgr.stop(true).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
