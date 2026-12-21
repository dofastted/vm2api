//! State Redis owns the finite units of each physical node, across pools and
//! gateway processes. Rust still owns compatibility, priority and lease lifetime.
use crate::GatewayConfig;
use futures_util::StreamExt;
use gateway_store::StoreError;
use parking_lot::Mutex;
use redis::{AsyncCommands, Client, aio::ConnectionManager};
use scheduler_core::execution::{
    Claim, ExecutionBoard, ExecutionPermit, ExecutionUnavailable, ExecutionWait,
};
use scheduler_proto::NodeKey;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc},
    time::timeout,
};

const CLAIM: &str = r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return -1 end
local limit=redis.call('HGET',KEYS[2],'limit')
if limit and limit ~= ARGV[2] then return -2 end
if redis.call('HEXISTS',KEYS[2],ARGV[3]) == 1 then return 1 end
if redis.call('HLEN',KEYS[2]) > tonumber(ARGV[2]) then return 0 end
redis.call('HSET',KEYS[2],'limit',ARGV[2],ARGV[3],1)
return 1
"#;
const RELEASE: &str = r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return -1 end
local released = 0
for i = 2,#KEYS do
    local key = KEYS[i]
    if redis.call('HDEL',key,ARGV[2*i-1]) == 1 then
        if redis.call('HLEN',key) == 1 then redis.call('DEL',key) end
        redis.call('PUBLISH',ARGV[2],ARGV[2*i])
        released = released + 1
    end
end
return released
"#;

const RELEASE_BATCH: usize = 64;
const MAX_HINTS: usize = 8192;

// Hints can only suppress a redundant probe. Initially allow up to the node
// capacity in flight, then one new local contender per released owner.
struct Hint {
    capacity: u32,
    probes: u32,
    version: u64,
}

#[derive(Default)]
struct Hints {
    nodes: HashMap<NodeKey, Hint>,
    version: u64,
    // Value is true when the last plan found just this one blocked candidate.
    waiters: HashMap<NodeKey, BTreeMap<u64, bool>>,
    next_ticket: u64,
}

impl Hints {
    fn ready(&self, node: &NodeKey, ticket: u64) -> bool {
        let Some(queue) = self.waiters.get(node) else {
            return false;
        };
        let Some((&first, _)) = queue.first_key_value() else {
            return false;
        };
        let (room, width) = self
            .nodes
            .get(node)
            .map_or((1, 1), |h| (h.probes as usize, h.capacity));
        // Let requests without an alternative try the scarce node first, but
        // only within one capacity window of the oldest waiting ticket. Later
        // arrivals cannot keep extending the window while that ticket waits.
        let end = first.saturating_add(u64::from(width));
        let constrained = queue.range(..=end).filter(|(_, narrow)| **narrow);
        let rest = queue.iter().filter(|(id, narrow)| **id > end || !**narrow);
        constrained
            .chain(rest)
            .take(room)
            .any(|(&id, _)| id == ticket)
    }

    fn begin(&mut self, node: &NodeKey, capacity: u32) -> Option<u64> {
        if self.nodes.len() >= MAX_HINTS && !self.nodes.contains_key(node) {
            // Forgetting a hint forces another Redis check. It cannot authorize.
            self.nodes.clear();
        }
        self.version = self.version.wrapping_add(1);
        let hint = self.nodes.entry(node.clone()).or_insert(Hint {
            capacity,
            probes: capacity,
            version: self.version,
        });
        if hint.capacity != capacity {
            *hint = Hint {
                capacity,
                probes: capacity,
                version: self.version,
            };
        }
        hint.probes = hint.probes.checked_sub(1)?;
        Some(hint.version)
    }

    fn busy(&mut self, node: &NodeKey, version: u64) {
        // A release may arrive before an older busy EVAL reply.
        if let Some(hint) = self.nodes.get_mut(node)
            && hint.version == version
        {
            hint.probes = 0;
        }
    }

    fn released(&mut self, node: &NodeKey) {
        if let Some(hint) = self.nodes.get_mut(node) {
            self.version = self.version.wrapping_add(1);
            hint.version = self.version;
            hint.probes = hint.probes.saturating_add(1).min(hint.capacity);
        }
    }
}

// Only registered, compatible waiters compete for a release. This order is
// local to one gateway and node; the scheduler still chooses the best node.
struct Interest<'a> {
    hints: &'a Mutex<Hints>,
    events: &'a broadcast::Sender<NodeKey>,
    ticket: u64,
    nodes: Vec<NodeKey>,
}

impl ExecutionWait for Interest<'_> {
    fn update(&mut self, nodes: &[NodeKey]) {
        if self.nodes == nodes {
            return;
        }
        let mut hints = self.hints.lock();
        for key in self.nodes.iter().filter(|key| !nodes.contains(key)) {
            let eligible = hints.ready(key, self.ticket);
            let Some(queue) = hints.waiters.get_mut(key) else {
                continue;
            };
            queue.remove(&self.ticket);
            if queue.is_empty() {
                hints.waiters.remove(key);
            } else if eligible {
                // The chosen waiter was cancelled or matched elsewhere. Relay
                // any unused opportunity without waiting for a future release.
                let _ = self.events.send(key.clone());
            }
        }
        for key in nodes {
            hints
                .waiters
                .entry(key.clone())
                .or_default()
                .insert(self.ticket, nodes.len() == 1);
        }
        self.nodes.clear();
        self.nodes.extend_from_slice(nodes);
    }

    fn retry_ready(&self, node: &NodeKey) -> bool {
        self.hints.lock().ready(node, self.ticket)
    }
}

impl Drop for Interest<'_> {
    fn drop(&mut self) {
        self.update(&[]);
    }
}

struct Probe<'a> {
    board: &'a Board,
    node: &'a NodeKey,
    completed: bool,
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        if !self.completed {
            // A cancelled or failed probe may never receive a release event.
            self.board.hints.lock().nodes.remove(self.node);
            let _ = self.board.events.send(self.node.clone());
        }
    }
}

struct Board {
    conn: ConnectionManager,
    epoch: String,
    namespace: String,
    releases: mpsc::Sender<Release>,
    events: broadcast::Sender<NodeKey>,
    hints: Arc<Mutex<Hints>>,
    listener: tokio::task::JoinHandle<()>,
    command_timeout: Duration,
}

impl Drop for Board {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

struct Release {
    node: NodeKey,
    owner: String,
    queued: Option<Instant>,
}

fn release_command(prefix: &str, epoch: &str, channel: &str, batch: &[Release]) -> redis::Cmd {
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(RELEASE)
        .arg(batch.len() + 1)
        .arg(format!("{prefix}:epoch"));
    for msg in batch {
        cmd.arg(format!("{prefix}:{}", msg.node));
    }
    cmd.arg(epoch).arg(channel);
    for msg in batch {
        cmd.arg(&msg.owner).arg(msg.node.as_str());
    }
    cmd
}

// Reserve space for cleanup *before* writing. Even cancellation while awaiting
// the Redis reply cannot silently discard a release under backpressure.
struct Grant {
    pending: Option<(mpsc::OwnedPermit<Release>, Release)>,
    authorized: bool,
}
impl Grant {
    fn enqueue(&mut self) {
        if let Some((tx, mut msg)) = self.pending.take() {
            msg.queued = Some(std::time::Instant::now());
            tx.send(msg);
        }
    }
}
impl ExecutionPermit for Grant {
    fn release(mut self: Box<Self>) {
        self.enqueue();
    }
}
impl Drop for Grant {
    fn drop(&mut self) {
        if !self.authorized {
            self.enqueue();
        } else if let Some((_, msg)) = &self.pending {
            // Lease expiry or shutdown is not proof of upstream completion.
            tracing::error!(node=%msg.node,owner=%msg.owner,"shared execution needs reconciliation");
        }
    }
}

fn unavailable() -> ExecutionUnavailable {
    tracing::warn!("shared execution capacity unavailable");
    ExecutionUnavailable
}
fn startup_error() -> StoreError {
    StoreError::Redis("shared execution requires reachable durable state Redis".into())
}

impl ExecutionBoard for Board {
    fn listen(&self) -> broadcast::Receiver<NodeKey> {
        self.events.subscribe()
    }

    fn waiter(&self) -> Option<Box<dyn ExecutionWait + '_>> {
        let mut hints = self.hints.lock();
        hints.next_ticket = hints.next_ticket.wrapping_add(1);
        Some(Box::new(Interest {
            hints: &self.hints,
            events: &self.events,
            ticket: hints.next_ticket,
            nodes: Vec::new(),
        }))
    }

    fn claim<'a>(&'a self, node: &'a NodeKey, capacity: u32) -> Claim<'a> {
        Box::pin(async move {
            let Some(version) = self.hints.lock().begin(node, capacity) else {
                tracing::debug!(target:"gateway_execution::suppressed", %node);
                return Ok(None);
            };
            let mut probe = Probe {
                board: self,
                node,
                completed: false,
            };
            let tx = self
                .releases
                .clone()
                .try_reserve_owned()
                .map_err(|_| unavailable())?;
            let owner = uuid::Uuid::new_v4().simple().to_string();
            let mut grant = Grant {
                authorized: false,
                pending: Some((
                    tx,
                    Release {
                        node: node.clone(),
                        owner: owner.clone(),
                        queued: None,
                    },
                )),
            };
            let mut conn = self.conn.clone();
            let start = std::time::Instant::now();
            // EVAL sends exactly one command, including on a cold server. There
            // is no deferred EVALSHA retry after a cancelled command.
            let outcome = timeout(
                self.command_timeout,
                redis::cmd("EVAL")
                    .arg(CLAIM)
                    .arg(2)
                    .arg(format!("{}:epoch", self.namespace))
                    .arg(format!("{}:{}", self.namespace, node))
                    .arg(&self.epoch)
                    .arg(capacity)
                    .arg(&owner)
                    .query_async::<i32>(&mut conn),
            )
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
            tracing::debug!(target:"gateway_execution",%node,capacity,outcome,claim_us=start.elapsed().as_micros() as u64);
            match outcome {
                1 => {
                    probe.completed = true;
                    grant.authorized = true;
                    Ok(Some(Box::new(grant) as Box<dyn ExecutionPermit>))
                }
                0 => {
                    self.hints.lock().busy(node, version);
                    probe.completed = true;
                    grant.pending.take();
                    Ok(None)
                }
                _ => {
                    // Epoch and capacity mismatch reject before writing.
                    grant.pending.take();
                    Err(unavailable())
                }
            }
        })
    }
}

async fn subscribe(client: &Client, channel: &str) -> redis::RedisResult<redis::aio::PubSub> {
    let mut sub = client.get_async_pubsub().await?;
    sub.subscribe(channel).await?;
    Ok(sub)
}

pub(crate) async fn connect(cfg: &GatewayConfig) -> Result<Arc<dyn ExecutionBoard>, StoreError> {
    let url = cfg.redis_state_url.as_deref().ok_or_else(startup_error)?;
    let client = Client::open(url).map_err(|_| startup_error())?;
    let ns = format!("{}:{{execution}}:v1", cfg.redis_key_prefix);
    let channel = format!("{ns}:available");
    let command_timeout = Duration::from_millis(cfg.redis_command_timeout_ms.max(1));
    let connect_timeout = Duration::from_millis(cfg.redis_connect_timeout_ms.max(1));
    let (conn, epoch, mut subscriber) = timeout(connect_timeout, async {
        let mut conn = client
            .get_connection_manager()
            .await
            .map_err(|_| startup_error())?;
        let config: std::collections::HashMap<String, String> = redis::cmd("CONFIG")
            .arg("GET")
            .arg("appendonly")
            .arg("appendfsync")
            .arg("maxmemory-policy")
            .query_async(&mut conn)
            .await
            .map_err(|_| startup_error())?;
        for (k, v) in [
            ("appendonly", "yes"),
            ("appendfsync", "always"),
            ("maxmemory-policy", "noeviction"),
        ] {
            if config.get(k).map(String::as_str) != Some(v) {
                return Err(startup_error());
            }
        }
        let key = format!("{ns}:epoch");
        let _: bool = conn
            .set_nx(&key, uuid::Uuid::new_v4().simple().to_string())
            .await
            .map_err(|_| startup_error())?;
        let epoch: String = conn.get(&key).await.map_err(|_| startup_error())?;
        let sub = subscribe(&client, &channel)
            .await
            .map_err(|_| startup_error())?;
        Ok((conn, epoch, sub))
    })
    .await
    .map_err(|_| startup_error())??;
    let (events, _) = broadcast::channel(1024);
    let hints = Arc::new(Mutex::new(Hints::default()));
    let published = hints.clone();
    let wake = events.clone();
    let topic = channel.clone();
    let listener = tokio::spawn(async move {
        loop {
            while let Some(msg) = subscriber.on_message().next().await {
                if let Ok(node) = msg.get_payload::<String>() {
                    let node = NodeKey::from(node);
                    published.lock().released(&node);
                    let _ = wake.send(node);
                }
            }
            // An interrupted subscription can miss releases. A single rescan
            // after SUBSCRIBE closes that window; there is no capacity timer.
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(Ok(s)) = timeout(connect_timeout, subscribe(&client, &topic)).await {
                    subscriber = s;
                    published.lock().nodes.clear();
                    let _ = wake.send(NodeKey::default());
                    break;
                }
            }
        }
    });
    let (releases, mut rx) = mpsc::channel::<Release>(8192);
    let mut writer = conn.clone();
    let generation = epoch.clone();
    let prefix = ns.clone();
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(RELEASE_BATCH);
        // Drain only what is already queued. Never delay an isolated release
        // to fill a batch, and retry the same fenced owners after an ambiguous reply.
        while rx.recv_many(&mut batch, RELEASE_BATCH).await != 0 {
            let started = Instant::now();
            let cmd = release_command(&prefix, &generation, &channel, &batch);
            let mut released = false;
            for delay in [0, 50, 250, 1000] {
                if delay != 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let response = timeout(command_timeout, cmd.query_async::<i32>(&mut writer)).await;
                if matches!(response, Ok(Ok(n)) if n >= 0 && n as usize <= batch.len()) {
                    released = true;
                    break;
                }
            }
            if !released {
                for msg in &batch {
                    tracing::error!(node=%msg.node,owner=%msg.owner,"shared execution needs reconciliation");
                }
            }
            tracing::debug!(target: "gateway_execution::release",
                batch = batch.len() as u64, release_us = started.elapsed().as_micros() as u64,
                lag_us = batch[0].queued.map_or(0, |t| started.saturating_duration_since(t).as_micros() as u64));
            batch.clear();
        }
    });
    Ok(Arc::new(Board {
        conn,
        epoch,
        namespace: ns,
        releases,
        hints,
        events,
        listener,
        command_timeout,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_head_relays_unused_node_without_another_publish() {
        let hints = Mutex::new(Hints::default());
        let (events, mut rx) = broadcast::channel(8);
        let new = |ticket| Interest {
            hints: &hints,
            events: &events,
            ticket,
            nodes: Vec::new(),
        };
        let a = NodeKey::from("a");
        let b = NodeKey::from("b");
        let mut first = new(1);
        let mut next = new(2);
        first.update(std::slice::from_ref(&a));
        next.update(std::slice::from_ref(&a));
        assert!(first.retry_ready(&a));
        assert!(!next.retry_ready(&a));
        drop(first);
        assert_eq!(rx.try_recv().unwrap(), a);
        assert!(next.retry_ready(&a));
        assert!(!next.retry_ready(&b));
        drop(next);
        assert!(hints.lock().waiters.is_empty());
    }

    #[test]
    fn single_candidate_preference_is_bounded_by_oldest_ticket() {
        let mut hints = Hints::default();
        let node = NodeKey::from("n");
        assert!(hints.begin(&node, 2).is_some());
        let queue = hints.waiters.entry(node.clone()).or_default();
        queue.extend([(1, false), (2, true), (4, true)]);
        assert!(hints.ready(&node, 2));
        assert!(!hints.ready(&node, 1));
        hints.waiters.get_mut(&node).unwrap().remove(&2);
        assert!(hints.ready(&node, 1));
        assert!(!hints.ready(&node, 4));
    }

    #[test]
    fn stale_busy_cannot_consume_a_newer_release() {
        let mut hints = Hints::default();
        let node = NodeKey::from("n");
        let pending = hints.begin(&node, 2).unwrap();
        assert!(hints.begin(&node, 2).is_some());
        assert!(hints.begin(&node, 2).is_none());
        hints.released(&node);
        hints.busy(&node, pending);
        let next = hints.begin(&node, 2).unwrap();
        assert!(hints.begin(&node, 2).is_none());
        hints.busy(&node, next);
        assert!(hints.begin(&node, 2).is_none());
        assert!(hints.begin(&node, 3).is_some());
        hints.busy(&node, next);
        assert!(hints.begin(&node, 3).is_some());
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn batch_replay_preserves_replacement_owner_and_fences_epoch() {
        let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
        assert!(url.starts_with("redis://127.0.0.1:"));
        let mut conn = Client::open(url)
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let prefix = format!("test:{}:{{execution}}:v1", uuid::Uuid::new_v4());
        let epoch = format!("{prefix}:epoch");
        let channel = format!("{prefix}:available");
        let _: () = conn.set(&epoch, "current").await.unwrap();
        let mut batch = Vec::new();
        for i in 0..RELEASE_BATCH {
            let node = NodeKey::from(format!("node{}", i % 2));
            let owner = format!("owner{i}");
            let _: () = conn
                .hset_multiple(
                    format!("{prefix}:{node}"),
                    &[("limit", "32"), (owner.as_str(), "1")],
                )
                .await
                .unwrap();
            batch.push(Release {
                node,
                owner,
                queued: None,
            });
        }
        let stale = release_command(&prefix, "stale", &channel, &batch);
        assert_eq!(stale.query_async::<i32>(&mut conn).await.unwrap(), -1);
        let cmd = release_command(&prefix, "current", &channel, &batch);
        assert_eq!(
            cmd.query_async::<usize>(&mut conn).await.unwrap(),
            RELEASE_BATCH
        );
        let a = format!("{prefix}:node0");
        let b = format!("{prefix}:node1");
        let _: () = conn
            .hset_multiple(&a, &[("limit", "32"), ("replacement", "1")])
            .await
            .unwrap();
        assert_eq!(cmd.query_async::<usize>(&mut conn).await.unwrap(), 0);
        assert_eq!(conn.hlen::<_, usize>(&a).await.unwrap(), 2);
        assert!(conn.hexists::<_, _, bool>(&a, "replacement").await.unwrap());
        assert!(!conn.exists::<_, bool>(&b).await.unwrap());
        let _: usize = conn.del(&[a, epoch][..]).await.unwrap();
    }
}
