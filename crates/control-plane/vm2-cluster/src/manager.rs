use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::direct::{self, GateLink, GateStage};
use crate::error::{ClusterError, ClusterResult};
use crate::node_host::NodeHost;
use crate::relay::{ConnSource, SocketRelay};
use crate::repo::{NodeRecord, NodeRepo};
use crate::ssh::backoff::READY_TIMEOUT_MS;
use crate::ssh::client::{HostKey, connect_ssh};
use crate::ssh::link::{Conn, ConnectFut, LinkClock, LinkState, SshLink, SystemLinkClock};
use crate::ssh::session::{BoxIo, SshSession};

mod health;
mod links;
mod nodes;
mod relays;

pub use nodes::{is_hostname, is_pinned_digest, is_username, js_string, parse_node_input};
pub use relays::{parent, remote_slot_dir, remote_slot_owner};

pub const HEALTH_INTERVAL_MS: u64 = 30_000;
pub const HEALTH_STALE_MS: i64 = 2 * HEALTH_INTERVAL_MS as i64;
pub const HEALTH_DEADLINE_MS: u64 = 25_000;
pub const HEALTH_RECONNECT_STRIKES: u32 = 2;
pub const NODE_GONE_CHECK_MS: u64 = READY_TIMEOUT_MS + 5_000;
pub const DIRECT_LINK_BACKOFF_MS: i64 = 30_000;
pub const DIRECT_PROBE_INTERVAL_MS: u64 = 5_000;
pub const DIRECT_PROBE_FRESH_MS: i64 =
    2 * DIRECT_PROBE_INTERVAL_MS as i64 + direct::GATE_DIAL_TIMEOUT_MS as i64;
pub const INSTALL_LOG_MAX: usize = 64 * 1024;

pub const INSTALL_SCRIPT: &str = "set -e\nif [ \"$(id -u)\" = 0 ]; then S=\"\"; else S=\"sudo -n\"; fi\nif ! command -v docker >/dev/null 2>&1; then curl -fsSL https://get.docker.com | $S sh; fi\n$S systemctl enable --now docker\nif [ \"$(id -u)\" != 0 ]; then $S usermod -aG docker \"$(id -un)\"; fi\ndocker --version || $S docker --version";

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

struct SlotRelays {
    node_id: String,
    link: Arc<SshLink>,
    kernel: Arc<SocketRelay>,
    worker: Arc<SocketRelay>,
    activation_epoch: u64,
}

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

#[cfg(test)]
type BridgeOpHook = Arc<dyn Fn(&str, &'static str) + Send + Sync>;
#[cfg(test)]
type AfterSlotDropRemoveHook = Arc<dyn Fn(&str) + Send + Sync>;
#[cfg(test)]
type BeforeSlotPublishHook = Arc<dyn Fn(&str, &str, &Arc<SshLink>) + Send + Sync>;

#[derive(Clone, Debug, PartialEq)]
pub struct InstallJob {
    pub status: String,
    pub log: String,
    pub exit_code: Option<i64>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataPath {
    Ssh,
    Direct,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeGone {
    pub state: String,
    pub error: Option<String>,
}

pub struct ManagerConfig {
    pub socket_dir: PathBuf,
    pub public_ip: String,
}

pub trait ManagerHooks: Send + Sync {
    fn vms_on_node(&self, node_id: &str) -> Vec<String>;
    fn nodes_changed(&self) {}
    fn link_state(&self, node_id: &str, state: LinkState) {
        let _ = (node_id, state);
    }
    fn is_leader(&self) -> bool {
        true
    }
    fn handover_overlap(&self) -> bool {
        false
    }
    fn vm_records_on_node(&self, node_id: &str) -> Vec<Value> {
        self.vms_on_node(node_id)
            .into_iter()
            .map(|id| json!({ "id": id }))
            .collect()
    }
    fn assert_node_editable(&self, node_id: &str) -> ClusterResult<()> {
        let _ = node_id;
        Ok(())
    }
}

pub struct NoHooks;
impl ManagerHooks for NoHooks {
    fn vms_on_node(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

struct PrewarmedLink {
    link: Arc<SshLink>,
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
    link_fingerprints: Mutex<BTreeMap<String, String>>,
    link_watchers: Mutex<BTreeMap<String, Vec<tokio::task::JoinHandle<()>>>>,
    attach_locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Lock order: `node_attach_lock` -> (`bridge_lock` | `slot_relay_lock`) -> `links` -> (`bridges` | `slot_relays`).
    /// Never nest `bridge_lock`/`slot_relay_lock`, or `prewarmed` with `links`/`bridges`/`slot_relays`.
    slot_relay_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    bridge_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    bridges: Mutex<BTreeMap<String, Arc<SocketRelay>>>,
    slot_relays: Mutex<BTreeMap<String, SlotRelays>>,
    hosts: Mutex<BTreeMap<u64, NodeHost>>,
    host_facts: Mutex<BTreeMap<String, NodeHost>>,
    health: Mutex<BTreeMap<String, Health>>,
    health_failures: Mutex<BTreeMap<String, (u64, u32)>>,
    direct: Mutex<BTreeMap<String, DirectState>>,
    installs: Mutex<BTreeMap<String, InstallJob>>,
    prewarmed: Mutex<BTreeMap<String, PrewarmedLink>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    gate_bin: Mutex<Option<PathBuf>>,
    gate_writes: tokio::sync::RwLock<()>,
    deferred_gates: Mutex<DeferredGateState>,
    leader: AtomicBool,
    /// Monotonic epoch bumped on promotion/demotion so failed rollbacks never tear down newer listeners.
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

    fn bridge_node_ids(&self) -> std::collections::BTreeSet<String> {
        let mut ids: std::collections::BTreeSet<String> =
            self.bridge_locks.lock().keys().cloned().collect();
        ids.extend(self.bridges.lock().keys().cloned());
        ids
    }

    fn drop_bridge_locked(&self, id: &str, unlink: bool, guard: &BridgeGuard<'_>) {
        debug_assert_eq!(guard.node_id, id);
        if let Some(b) = self.bridges.lock().remove(id) {
            b.stop(unlink && b.snapshot().listening);
        }
    }

    pub fn is_leader(&self) -> bool {
        self.leader.load(Ordering::SeqCst) && self.hooks.is_leader()
    }

    fn is_leader_in(&self, epoch: u64) -> bool {
        self.is_leader() && self.activation_epoch.load(Ordering::SeqCst) == epoch
    }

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
        // Recheck right before bind because binding unlinks the existing `docker.sock` path.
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
        for orphan in std::mem::take(&mut *self.prewarmed.lock()).into_values() {
            orphan.link.stop();
        }
        for (id, link) in winning_links {
            let step_res = {
                let lock = self.node_attach_lock(&id);
                let _guard = lock.lock().await;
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

    /// Close admission before waiting on in-flight SSH/Docker/PG writes; keep bootstrap flock held until done.
    pub async fn demote(&self, unlink: bool) {
        self.demote_relays(unlink);
        drop(self.gate_writes.write().await);
    }

    fn demote_relays(&self, unlink: bool) {
        let demote_epoch = self.activation_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_leader(false);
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
        // Never nest `links` and `prewarmed` locks (avoids lock-order inversion with `prewarm_ready`).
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
        if bind_bridge && self.is_leader() {
            let _ = self.start_bridge_relay(&id, &link, None);
        }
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

    async fn direct_config_matches(&self, id: &str, cfg: &direct::GateLink) -> bool {
        matches!(self.repo.direct_link(id).await, Ok(Some(cur)) if cur == *cfg)
    }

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
        // Loop at most twice so an overlap->exclusive flip mid-flight re-runs instead of orphaning the deferred node.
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

    pub async fn refresh_gates(&self, skip: &[String]) {
        if !self.is_leader() {
            return;
        }
        let ids: Vec<String> = self.links.lock().keys().cloned().collect();
        for id in ids.iter().filter(|i| !skip.contains(i)) {
            let _ = self.ensure_gate(id, false).await;
        }
    }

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

    pub fn deferred_gate_ids(&self) -> Vec<String> {
        self.deferred_gates.lock().ids.iter().cloned().collect()
    }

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
}

#[cfg(test)]
mod standby_promotion_tests;
