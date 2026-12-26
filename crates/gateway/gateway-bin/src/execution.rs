//! State Redis owns the finite units of each physical node, across pools and
//! gateway processes. Rust still owns compatibility, priority and lease lifetime.
use crate::GatewayConfig;
use futures_util::StreamExt;
use gateway_store::StoreError;
use parking_lot::Mutex;
use redis::{
    AsyncCommands, Client,
    aio::{ConnectionManager, ConnectionManagerConfig},
};
use scheduler_core::execution::{
    Claim, ExecutionBoard, ExecutionPermit, ExecutionUnavailable, ExecutionWait, ReleaseAck,
};
use scheduler_proto::NodeKey;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::timeout,
};

mod queue;
use queue::{Queue, queue_lua};

const CLAIM: &str = r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return -1 end
local limit=redis.call('HGET',KEYS[2],'limit')
if limit and limit ~= ARGV[2] then return -2 end
if redis.call('HEXISTS',KEYS[2],ARGV[3]) == 1 then return 1 end
if redis.call('HLEN',KEYS[2]) > tonumber(ARGV[2])+tonumber(ARGV[4] or 0) then return 0 end
if #ARGV[3]==64 then
    local request=string.sub(ARGV[3],1,32)
    if redis.call('HSETNX',KEYS[3],request,ARGV[3]) == 0 then return -3 end
end
-- The limit is immutable while owners remain. Journal it once per
-- nonempty interval, retaining the epoch, cap and owner checks above.
if limit then
    redis.call('HSET',KEYS[2],ARGV[3],1)
else
    redis.call('HSET',KEYS[2],'limit',ARGV[2],ARGV[3],1)
end
if ARGV[5] and redis.call('HLEN',KEYS[2]) == tonumber(ARGV[2])+1 then
    if ARGV[5] == 'last' then return 2 end
    redis.call('PUBLISH',ARGV[5],ARGV[2]..':'..ARGV[6])
end
return 1
"#;
// A missing or replaced owner is never authority to claim again. Only
// the exact nonce, generation, capacity and request index prove success.
const READ_CLAIM: &str = r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return 0 end
if redis.call('HGET',KEYS[2],'limit') ~= ARGV[2] then return 0 end
if redis.call('HGET',KEYS[2],ARGV[3]) ~= '1' then return 0 end
if #ARGV[3] == 64 and redis.call('HGET',KEYS[3],string.sub(ARGV[3],1,32)) ~= ARGV[3] then return 0 end
if redis.call('HLEN',KEYS[2]) == tonumber(ARGV[2])+1 then return 2 end
return 1
"#;

fn read_claim(board: &str, epoch: &str, node: &str, capacity: u32, owner: &str) -> redis::Cmd {
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(READ_CLAIM)
        .arg(3)
        .arg(format!("{board}:epoch"))
        .arg(format!("{board}:{node}"))
        .arg(format!("{board}:owners"))
        .arg(epoch)
        .arg(capacity)
        .arg(owner);
    cmd
}

// Every mode offers the unit to the shared line, so a queueing peer need not
// wait for its next heartbeat. Without a line this is one EXISTS per release.
const RELEASE: &str = queue_lua!(
    r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return -1 end
local released = 0
for i = 2,#KEYS-1 do
    local key = KEYS[i]
    local owner = ARGV[2*i-1]
    local limit = redis.call('HGET',key,'limit')
    if redis.call('HDEL',key,owner) == 1 then
        if #owner==64 then
            local request=string.sub(owner,1,32)
            if redis.call('HGET',KEYS[#KEYS],request)==owner then
                redis.call('HDEL',KEYS[#KEYS],request)
            end
        end
        if redis.call('HLEN',key) == 1 then redis.call('DEL',key) end
        redis.call('PUBLISH',ARGV[2],ARGV[2*i])
        offer(ARGV[2*i],limit)
        released = released + 1
    end
end
return released
"#
);

const RELEASE_BATCH: usize = 64;
const MAX_HINTS: usize = 8192;

// Hints can only suppress a redundant probe. Initially allow up to the node
// capacity in flight, then one new local contender per released owner.
struct Hint {
    capacity: u32,
    probes: u32,
    version: u64,
    saturated: bool,
}

#[derive(Default)]
struct Hints {
    nodes: HashMap<NodeKey, Hint>,
    // In flex mode leave the sole/last candidate's probe budget untouched.
    full_for_flex: HashMap<NodeKey, u32>,
    version: u64,
    // Value is true when the last plan found just this one blocked candidate.
    waiters: HashMap<NodeKey, BTreeMap<u64, bool>>,
    next_ticket: u64,
}

impl Hints {
    fn prefer_alternative(&self, node: &NodeKey, capacity: u32, flex: bool) -> bool {
        // The board would suppress this probe anyway. A newer release or
        // capacity change must immediately make the node eligible again.
        self.nodes
            .get(node)
            .is_some_and(|h| h.capacity == capacity && h.probes == 0)
            || (flex && self.full_for_flex.get(node) == Some(&capacity))
    }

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
            saturated: false,
        });
        if hint.capacity != capacity {
            *hint = Hint {
                capacity,
                probes: capacity,
                version: self.version,
                saturated: false,
            };
        }
        hint.probes = hint.probes.checked_sub(1)?;
        Some(hint.version)
    }

    fn observe_full(&mut self, node: &NodeKey, version: u64) -> u32 {
        // A release may arrive before either a busy or a last-grant reply.
        if let Some(hint) = self.nodes.get_mut(node)
            && hint.version == version
        {
            return std::mem::take(&mut hint.probes);
        }
        0
    }

    // The last grant and each real release publish on the same Redis server.
    // Process both on one subscription, in wire order. A full notice only
    // suppresses probes. A release restores one chance to ask Redis.
    fn saturated(&mut self, node: NodeKey, capacity: u32) {
        if self.nodes.len() >= MAX_HINTS && !self.nodes.contains_key(&node) {
            return;
        }
        self.version = self.version.wrapping_add(1);
        self.nodes.insert(
            node,
            Hint {
                capacity,
                probes: 0,
                version: self.version,
                saturated: true,
            },
        );
    }

    fn mark_for_flex(&mut self, node: NodeKey, capacity: u32) {
        if self.full_for_flex.len() < MAX_HINTS || self.full_for_flex.contains_key(&node) {
            self.full_for_flex.insert(node, capacity);
        }
    }

    fn reset(&mut self) {
        self.nodes.clear();
        self.full_for_flex.clear();
    }

    fn released(&mut self, node: &NodeKey) {
        self.full_for_flex.remove(node);
        if let Some(hint) = self.nodes.get_mut(node) {
            self.version = self.version.wrapping_add(1);
            hint.version = self.version;
            hint.saturated = false;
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
    queue: Option<&'a Queue>,
}

impl ExecutionWait for Interest<'_> {
    fn update_full(&mut self, blocked: &[NodeKey], full: &[NodeKey]) {
        let Some(queue) = self.queue else {
            return self.update(blocked);
        };
        let full = &full[..full.len().min(queue::MAX_LINES)];
        queue.update(self.ticket, full, blocked.len() == 1);
        // The local order is only for nodes which wait on something else than
        // the board. A queued ticket there would hide a waiter which can run.
        let full: std::collections::HashSet<_> = full.iter().collect();
        let local: Vec<_> = blocked
            .iter()
            .filter(|n| !full.contains(n))
            .cloned()
            .collect();
        self.update(&local);
    }

    fn ticket(&self) -> u64 {
        self.queue.map_or(0, |_| self.ticket)
    }

    fn take_turns(&mut self) -> Vec<NodeKey> {
        self.queue
            .map(|q| q.take_turns(self.ticket))
            .unwrap_or_default()
    }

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
        if let Some(queue) = self.queue
            && queue.registered(self.ticket, node)
        {
            return queue.has_turn(self.ticket, node);
        }
        self.hints.lock().ready(node, self.ticket)
    }
}

impl Drop for Interest<'_> {
    fn drop(&mut self) {
        self.update(&[]);
        if let Some(queue) = self.queue {
            queue.cancel(self.ticket);
        }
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
    recovery: tokio::task::JoinHandle<()>,
    command_timeout: Duration,
    full_topic: Option<String>,
    flex: bool,
    last_grant: bool,
    queue: Option<(Arc<Queue>, tokio::task::JoinHandle<()>)>,
}

impl Drop for Board {
    fn drop(&mut self) {
        if let Some((_, writer)) = &self.queue {
            writer.abort();
        }
        self.listener.abort();
        self.recovery.abort();
    }
}

// A response and its board claims can finish on different tasks. Carry
// ownership across the release queue itself, including cancelled EVALs.
// The permit is Send but its FnOnce drop callback is not Sync.
type Admission = Arc<Mutex<gateway_store::ConcurrencyPermit>>;
tokio::task_local! {
    static ADMISSION: Admission;
}

pub(crate) fn with_admission<F: std::future::Future>(
    permit: gateway_store::ConcurrencyPermit,
    exec: F,
) -> (Admission, impl std::future::Future<Output = F::Output>) {
    let response = Arc::new(Mutex::new(permit));
    let scoped = ADMISSION.scope(response.clone(), exec);
    (response, scoped)
}

struct Release {
    // Keep renewing until both the HTTP body and every release finish.
    // On unavailable Redis the existing durable PG handoff is the fallback.
    _admission: Option<Admission>,
    node: NodeKey,
    owner: String,
    queued: Option<Instant>,
    ack: Option<oneshot::Sender<bool>>,
}

// Keep the existing opaque hash field and one fresh nonce per attempt. A
// surviving owner can be joined to scheduler evidence after a gateway crash,
// without copying arbitrary client text or another Redis command. The UUID
// prefix alone is never a release token.
fn execution_owner(request_id: &str) -> String {
    let nonce = uuid::Uuid::new_v4().simple();
    match uuid::Uuid::try_parse(request_id) {
        Ok(id) => format!("{}{nonce}", id.simple()),
        Err(_) => nonce.to_string(),
    }
}

fn release_command(prefix: &str, epoch: &str, channel: &str, batch: &[Release]) -> redis::Cmd {
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(RELEASE)
        .arg(batch.len() + 2)
        .arg(format!("{prefix}:epoch"));
    for msg in batch {
        cmd.arg(format!("{prefix}:{}", msg.node));
    }
    cmd.arg(format!("{prefix}:owners")).arg(epoch).arg(channel);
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
    command_timeout: Duration,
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

    fn release_unbound(mut self: Box<Self>) -> ReleaseAck {
        let (tx, rx) = oneshot::channel();
        if let Some((_, msg)) = &mut self.pending {
            msg.ack = Some(tx);
        }
        self.enqueue();
        // Allow the batch writer its four bounded attempts and backoff.
        // Timing out never cancels the release or authorizes another claim.
        let limit = self
            .command_timeout
            .saturating_mul(4)
            .saturating_add(Duration::from_secs(2));
        Box::pin(async move {
            match timeout(limit, rx).await {
                Ok(Ok(true)) => Ok(()),
                _ => Err(unavailable()),
            }
        })
    }
}
impl Drop for Grant {
    fn drop(&mut self) {
        if !self.authorized {
            if let Some((_, msg)) = &self.pending {
                tracing::debug!(target:"gateway_execution::unconfirmed",node=%msg.node,
                    request_prefix=msg.owner.get(..32).filter(|_|msg.owner.len()==64),
                    "returning unconfirmed claim");
            }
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
    fn prefer_alternative(&self, node: &NodeKey, capacity: u32) -> bool {
        self.hints
            .lock()
            .prefer_alternative(node, capacity, self.flex)
    }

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
            queue: self.queue.as_ref().map(|(q, _)| q.as_ref()),
        }))
    }

    fn claim<'a>(&'a self, node: &'a NodeKey, capacity: u32) -> Claim<'a> {
        self.claim_for_request(node, capacity, 0, "")
    }

    fn claim_for_request<'a>(
        &'a self,
        node: &'a NodeKey,
        capacity: u32,
        overflow: u32,
        request_id: &'a str,
    ) -> Claim<'a> {
        self.claim_waiting(node, capacity, overflow, request_id, 0, false)
    }

    fn shares_queue(&self) -> bool {
        self.queue.is_some()
    }

    fn claim_waiting<'a>(
        &'a self,
        node: &'a NodeKey,
        capacity: u32,
        overflow: u32,
        request_id: &'a str,
        ticket: u64,
        offered: bool,
    ) -> Claim<'a> {
        Box::pin(async move {
            if !offered
                && overflow == 0
                && let Some((queue, _)) = &self.queue
                && queue.not_our_turn(ticket, node)
            {
                tracing::debug!(target:"gateway_execution::suppressed", %node, %request_id);
                return Ok(None);
            }
            // Hints only know the ordinary limit. A returning session always asks Redis,
            // and so does a waiter whose turn it is.
            let version = if overflow > 0 || offered {
                Some(0)
            } else {
                let mut hints = self.hints.lock();
                let version = hints.begin(node, capacity);
                if version.is_none() && hints.nodes.get(node).is_some_and(|h| h.saturated) {
                    tracing::debug!(target:"gateway_execution::redirect", %node, %request_id);
                }
                version
            };
            let Some(version) = version else {
                tracing::debug!(target:"gateway_execution::suppressed", %node, %request_id);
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
            let owner = execution_owner(request_id);
            let mut grant = Grant {
                authorized: false,
                command_timeout: self.command_timeout,
                pending: Some((
                    tx,
                    Release {
                        node: node.clone(),
                        owner: owner.clone(),
                        queued: None,
                        _admission: ADMISSION.try_with(Arc::clone).ok(),
                        ack: None,
                    },
                )),
            };
            let mut conn = self.conn.clone();
            let start = std::time::Instant::now();
            // EVAL sends exactly one command, including on a cold server. There
            // is no deferred EVALSHA retry after a cancelled command.
            let mut cmd = redis::cmd("EVAL");
            let script = if self.queue.is_some() {
                queue::CLAIM
            } else {
                CLAIM
            };
            cmd.arg(script)
                .arg(3)
                .arg(format!("{}:epoch", self.namespace))
                .arg(format!("{}:{}", self.namespace, node))
                .arg(format!("{}:owners", self.namespace))
                .arg(&self.epoch)
                .arg(capacity)
                .arg(&owner)
                .arg(overflow);
            if let Some((queue, _)) = &self.queue {
                cmd.arg(node.as_str()).arg(queue.member(ticket));
            } else if let Some(topic) = &self.full_topic {
                cmd.arg(topic).arg(node.as_str());
            } else if self.last_grant {
                cmd.arg("last");
            }
            // A prior attempt can still be waiting for a batched release on a
            // different node. Subscribe before EVAL to avoid missing that event.
            let mut changes = self.events.subscribe();
            let reply = timeout(self.command_timeout, async {
                loop {
                    let verify = async {
                        let mut reader = self.conn.clone();
                        let n = read_claim(&self.namespace, &self.epoch, node.as_str(), capacity, &owner)
                            .query_async::<i32>(&mut reader).await?;
                        Ok(matches!(n, 1 | 2).then_some(n))
                    };
                    let (result,recovered) = gateway_store::confirm_redis_write(
                        self.command_timeout,cmd.query_async::<i32>(&mut conn),verify,
                    ).await.map_err(|_|unavailable())?;
                    if result != -3 {
                        if recovered {
                            tracing::debug!(target:"gateway_execution::recovered",%node,%request_id);
                            return Ok(if self.last_grant {result} else {1});
                        }
                        return Ok::<_, ExecutionUnavailable>(result);
                    }
                    if matches!(
                        changes.recv().await,
                        Err(broadcast::error::RecvError::Closed)
                    ) {
                        return Err(unavailable());
                    }
                }
            })
            .await
            .map_err(|_| unavailable())??;
            // A peer may own the other slots. The last grant is still a
            // success, but spare local probes would just hit a full board.
            let (outcome, retired) = if self.last_grant && reply == 2 {
                (1, self.hints.lock().observe_full(node, version))
            } else {
                (reply, 0)
            };
            tracing::debug!(target:"gateway_execution",%node,capacity,outcome,retired,claim_us=start.elapsed().as_micros() as u64,%request_id);
            match outcome {
                1 => {
                    probe.completed = true;
                    grant.authorized = true;
                    if let Some((queue, _)) = &self.queue {
                        queue.granted(ticket);
                    }
                    Ok(Some(Box::new(grant) as Box<dyn ExecutionPermit>))
                }
                0 => {
                    self.hints.lock().observe_full(node, version);
                    probe.completed = true;
                    grant.pending.take();
                    Ok(None)
                }
                -4 => {
                    // Free, but promised to earlier tickets. They may leave
                    // without a release, so do not remember this as full.
                    self.hints.lock().nodes.remove(node);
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

async fn subscribe(
    client: &Client,
    channel: &str,
    full: Option<&str>,
) -> redis::RedisResult<redis::aio::PubSub> {
    let mut sub = client.get_async_pubsub().await?;
    sub.subscribe(channel).await?;
    if let Some(full) = full {
        sub.subscribe(full).await?;
    }
    Ok(sub)
}

// Store only already requested releases. An absent heartbeat cannot prove
// that an upstream stream ended. Replaying the exact epoch and nonce is safe
// even if Redis executed the first release but the reply was lost.
async fn save_releases(
    pool: &gateway_store::PgPool,
    board: &str,
    epoch: &str,
    batch: &[Release],
) -> Result<(), StoreError> {
    let owners: Vec<_> = batch.iter().map(|r| r.owner.as_str()).collect();
    let nodes: Vec<_> = batch.iter().map(|r| r.node.as_str()).collect();
    let mut db = pool.get().await.map_err(release_db_error)?;
    let tx = db.transaction().await.map_err(release_db_error)?;
    tx.batch_execute("SET LOCAL synchronous_commit=on")
        .await
        .map_err(release_db_error)?;
    tx.execute(
        "INSERT INTO execution_release_retries(board,epoch,owner_id,node_id)
        SELECT $1,$2,t.owner,t.node FROM unnest($3::text[],$4::text[]) t(owner,node)
        ON CONFLICT DO NOTHING",
        &[&board, &epoch, &owners, &nodes],
    )
    .await
    .map_err(release_db_error)?;
    tx.commit().await.map_err(release_db_error)
}

fn release_db_error(err: impl std::fmt::Display) -> StoreError {
    StoreError::Database(format!("execution release recovery: {err}"))
}

// If both stores are unavailable, keep ownership of this bounded batch in
// the existing writer. Never turn journal success into a Redis release ACK.
// No detached retries per request: the bounded sender applies backpressure.
async fn retain_failed_releases(
    pool: &gateway_store::PgPool,
    board: &str,
    epoch: &str,
    batch: &[Release],
    cmd: &redis::Cmd,
    writer: &mut ConnectionManager,
    command_timeout: Duration,
) -> bool {
    let mut delay = Duration::from_millis(250);
    loop {
        if matches!(
            timeout(
                Duration::from_secs(2),
                save_releases(pool, board, epoch, batch)
            )
            .await,
            Ok(Ok(()))
        ) {
            tracing::warn!(
                batch = batch.len(),
                "execution releases journaled for recovery"
            );
            return false;
        }
        tracing::error!(
            batch = batch.len(),
            "release journal unavailable, retaining fenced owners"
        );
        tokio::time::sleep(delay).await;
        let response = timeout(command_timeout, cmd.query_async::<i32>(writer)).await;
        if matches!(response, Ok(Ok(n)) if n >= 0 && n as usize <= batch.len()) {
            return true;
        }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

async fn retry_releases(
    pool: &gateway_store::PgPool,
    conn: &mut ConnectionManager,
    board: &str,
    epoch: &str,
) -> Result<usize, StoreError> {
    let db = pool.get().await.map_err(release_db_error)?;
    let rows = db
        .query(
            "WITH due AS (
        SELECT owner_id FROM execution_release_retries
        WHERE board=$1 AND epoch=$2 AND retry_at<=statement_timestamp()
        ORDER BY retry_at LIMIT $3 FOR UPDATE SKIP LOCKED
    ) UPDATE execution_release_retries r SET retry_at=clock_timestamp()+interval '15 seconds'
      FROM due WHERE r.board=$1 AND r.epoch=$2 AND r.owner_id=due.owner_id
      RETURNING r.owner_id,r.node_id",
            &[&board, &epoch, &(RELEASE_BATCH as i64)],
        )
        .await
        .map_err(release_db_error)?;
    drop(db);
    if rows.is_empty() {
        return Ok(0);
    }
    let batch: Vec<_> = rows
        .iter()
        .map(|row| Release {
            owner: row.get(0),
            node: NodeKey::from(row.get::<_, String>(1)),
            queued: None,
            _admission: None,
            ack: None,
        })
        .collect();
    let n = release_command(board, epoch, &format!("{board}:available"), &batch)
        .query_async::<i32>(conn)
        .await
        .map_err(|_| startup_error())?;
    if n < 0 || n as usize > batch.len() {
        return Err(StoreError::Redis("execution release epoch mismatch".into()));
    }
    let owners: Vec<_> = batch.iter().map(|r| r.owner.as_str()).collect();
    let db = pool.get().await.map_err(release_db_error)?;
    db.execute("DELETE FROM execution_release_retries WHERE board=$1 AND epoch=$2 AND owner_id=ANY($3::text[])",
        &[&board,&epoch,&owners]).await.map_err(release_db_error)?;
    Ok(batch.len())
}

fn spawn_release_recovery(
    pool: gateway_store::PgPool,
    mut conn: ConnectionManager,
    board: String,
    epoch: String,
    limit: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            match timeout(
                limit + Duration::from_secs(2),
                retry_releases(&pool, &mut conn, &board, &epoch),
            )
            .await
            {
                Ok(Ok(_)) => (),
                Ok(Err(err)) => tracing::warn!(%err,"release recovery deferred"),
                Err(_) => tracing::warn!("release recovery timed out"),
            }
        }
    })
}

// PG remembers the first Redis generation, including when both gateways
// restart. Serialise initial registration, never restore a missing epoch
// from PG: doing so would re-enable stale owners on an empty board.
async fn pinned_epoch(
    pool: &gateway_store::PgPool,
    conn: &mut ConnectionManager,
    ns: &str,
) -> Result<String, StoreError> {
    let mut db = pool.get().await.map_err(release_db_error)?;
    let tx = db.transaction().await.map_err(release_db_error)?;
    tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='2s'")
        .await
        .map_err(release_db_error)?;
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&ns],
    )
    .await
    .map_err(release_db_error)?;
    let saved = tx
        .query_opt(
            "SELECT epoch FROM execution_board_epochs WHERE board=$1",
            &[&ns],
        )
        .await
        .map_err(release_db_error)?;
    let key = format!("{ns}:epoch");
    if saved.is_none() {
        let _: bool = conn
            .set_nx(&key, uuid::Uuid::new_v4().simple().to_string())
            .await
            .map_err(|_| startup_error())?;
    }
    let epoch: Option<String> = conn.get(&key).await.map_err(|_| startup_error())?;
    let mismatch = || {
        StoreError::Redis("execution board generation missing or changed; reconcile outstanding owners before restart".into())
    };
    let epoch = epoch.filter(|v| !v.is_empty()).ok_or_else(mismatch)?;
    if let Some(row) = saved {
        if row.get::<_, String>(0) != epoch {
            return Err(mismatch());
        }
    } else {
        tx.execute(
            "INSERT INTO execution_board_epochs(board,epoch) VALUES ($1,$2)",
            &[&ns, &epoch],
        )
        .await
        .map_err(release_db_error)?;
    }
    tx.commit().await.map_err(release_db_error)?;
    Ok(epoch)
}

pub(crate) async fn connect(
    cfg: &GatewayConfig,
    pool: gateway_store::PgPool,
) -> Result<Arc<dyn ExecutionBoard>, StoreError> {
    let url = cfg.redis_state_url.as_deref().ok_or_else(startup_error)?;
    let client = Client::open(url).map_err(|_| startup_error())?;
    let ns = format!("{}:{{execution}}:v1", cfg.redis_key_prefix);
    let channel = format!("{ns}:available");
    // Keep the release protocol compatible with gateways running the
    // original board. Silence on the extra channel means normal probing.
    let mut queue = None;
    let (full_topic, flex, last_grant) = match std::env::var("KIN_EXECUTION_MATCH").as_deref() {
        Ok(mode @ ("live" | "flex")) => (Some(format!("{ns}:full")), mode == "flex", false),
        Ok("last") => (None, false, true),
        Ok("queue") => {
            queue = Some(Arc::new(Queue::new(&ns)));
            (None, false, true)
        }
        Ok("off") | Err(std::env::VarError::NotPresent) => (None, false, false),
        _ => {
            return Err(StoreError::Redis(
                "KIN_EXECUTION_MATCH must be off, last, live, flex or queue".into(),
            ));
        }
    };
    let turn_topic = queue.as_ref().map(|q| q.topic());
    let extra_topic = full_topic.clone().or_else(|| turn_topic.clone());
    let command_timeout = Duration::from_millis(cfg.redis_command_timeout_ms.max(1));
    let connect_timeout = Duration::from_millis(cfg.redis_connect_timeout_ms.max(1));
    let (conn, epoch, mut subscriber) = timeout(connect_timeout, async {
        // The default backoff multiplies by 100: after a one second retry fails,
        // the next one is minutes away and every claim times out until then.
        let retry = ConnectionManagerConfig::new()
            .set_connection_timeout(connect_timeout)
            .set_max_delay(250);
        let mut conn = ConnectionManager::new_with_config(client.clone(), retry)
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
        let epoch = pinned_epoch(&pool, &mut conn, &ns).await?;
        let sub = subscribe(&client, &channel, extra_topic.as_deref())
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
    let full = full_topic.clone();
    let line = queue.clone();
    let listener = tokio::spawn(async move {
        loop {
            while let Some(msg) = subscriber.on_message().next().await {
                if let Ok(node) = msg.get_payload::<String>() {
                    if let Some(line) = &line
                        && Some(msg.get_channel_name()) == turn_topic.as_deref()
                    {
                        if let Some(node) = line.notice(&node) {
                            tracing::debug!(target: "gateway_execution::turn", %node);
                            let _ = wake.send(node);
                        }
                        continue;
                    }
                    if Some(msg.get_channel_name()) == full.as_deref() {
                        if let Some((limit, key)) = node.split_once(':')
                            && let Ok(capacity) = limit.parse::<u32>()
                            && capacity > 0
                            && !key.is_empty()
                        {
                            if flex {
                                published.lock().mark_for_flex(NodeKey::from(key), capacity);
                            } else {
                                published.lock().saturated(NodeKey::from(key), capacity);
                            }
                            tracing::debug!(target: "gateway_execution::full", node = %key);
                        }
                        continue;
                    }
                    let node = NodeKey::from(node);
                    published.lock().released(&node);
                    tracing::debug!(target: "gateway_execution::notice", %node);
                    let _ = wake.send(node);
                }
            }
            // An interrupted subscription can miss releases. A single rescan
            // after SUBSCRIBE closes that window; there is no capacity timer.
            if full.is_some() {
                published.lock().reset();
            }
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(Ok(s)) = timeout(
                    connect_timeout,
                    subscribe(&client, &topic, extra_topic.as_deref()),
                )
                .await
                {
                    subscriber = s;
                    published.lock().reset();
                    if let Some(line) = &line {
                        line.resubscribed();
                    }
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
    let recovery = spawn_release_recovery(
        pool.clone(),
        conn.clone(),
        ns.clone(),
        epoch.clone(),
        command_timeout,
    );
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(RELEASE_BATCH);
        // Drain only what is already queued. Never delay an isolated release
        // to fill a batch, and retry the same fenced owners after an ambiguous reply.
        while rx.recv_many(&mut batch, RELEASE_BATCH).await != 0 {
            let started = Instant::now();
            let cmd = release_command(&prefix, &generation, &channel, &batch);
            let mut released = false;
            for delay in [0, 50, 250, 1000] {
                if delay == 50 {
                    // Only the first unconfirmed attempt, and never the nonce.
                    for msg in &batch {
                        tracing::debug!(target: "gateway_execution::release_unconfirmed",
                            request_prefix = msg.owner.get(..32).filter(|_| msg.owner.len() == 64));
                    }
                }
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
                released = retain_failed_releases(
                    &pool,
                    &prefix,
                    &generation,
                    &batch,
                    &cmd,
                    &mut writer,
                    command_timeout,
                )
                .await;
            }
            // An epoch-checked script returning zero also confirms absence:
            // a previous attempt may already have deleted this exact owner.
            for msg in &mut batch {
                if let Some(ack) = msg.ack.take() {
                    let _ = ack.send(released);
                }
            }
            tracing::debug!(target: "gateway_execution::release",
                batch = batch.len() as u64, release_us = started.elapsed().as_micros() as u64,
                lag_us = batch[0].queued.map_or(0, |t| started.saturating_duration_since(t).as_micros() as u64));
            batch.clear();
        }
    });
    let queue = queue.map(|q| {
        let writer = tokio::spawn(q.clone().run(conn.clone(), command_timeout));
        (q, writer)
    });
    Ok(Arc::new(Board {
        conn,
        epoch,
        namespace: ns,
        releases,
        hints,
        events,
        listener,
        recovery,
        command_timeout,
        full_topic,
        flex,
        last_grant,
        queue,
    }))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[ignore = "isolated migrated PG and state Redis on loopback"]
    async fn cold_peers_share_epoch_and_reject_lost_or_replaced_board() {
        let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
        let pg = std::env::var("VM2API_TEST_PG_URL").unwrap();
        assert!(url.starts_with("redis://127.0.0.1:"));
        assert!(pg.starts_with("postgres://postgres@127.0.0.1:"));
        let pool = gateway_store::build_pg_pool(&pg, 2).unwrap();
        let client = Client::open(url).unwrap();
        let mut a = client.get_connection_manager().await.unwrap();
        let mut b = client.get_connection_manager().await.unwrap();
        let ns = format!("test:{}:{{execution}}:v1", uuid::Uuid::new_v4());
        let key = format!("{ns}:epoch");
        let (x, y) = tokio::join!(
            pinned_epoch(&pool, &mut a, &ns),
            pinned_epoch(&pool, &mut b, &ns)
        );
        let original = x.unwrap();
        assert_eq!(original, y.unwrap());
        let _: usize = a.del(&key).await.unwrap();
        assert!(pinned_epoch(&pool, &mut b, &ns).await.is_err());
        assert!(!a.exists::<_, bool>(&key).await.unwrap());
        let _: () = a.set(&key, "other").await.unwrap();
        assert!(pinned_epoch(&pool, &mut b, &ns).await.is_err());
        let _: () = a.set(&key, &original).await.unwrap();
        assert_eq!(pinned_epoch(&pool, &mut b, &ns).await.unwrap(), original);
    }

    #[tokio::test]
    #[ignore = "isolated migrated PG and state Redis on loopback"]
    async fn ambiguous_claim_is_verified_without_a_second_grant() {
        let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
        assert!(url.starts_with("redis://127.0.0.1:"));
        let client = Client::open(url).unwrap();
        let mut c = client.get_connection_manager().await.unwrap();
        let mut reader = client.get_connection_manager().await.unwrap();
        let board = format!("test:{}:{{execution}}:v1", uuid::Uuid::new_v4());
        let epoch = format!("{board}:epoch");
        let key = format!("{board}:A");
        let owner = execution_owner(&uuid::Uuid::new_v4().to_string());
        let _: () = c.set_ex(&epoch, "e1", 120).await.unwrap();
        let lost = async {
            let reply = redis::cmd("EVAL")
                .arg(CLAIM)
                .arg(3)
                .arg(&epoch)
                .arg(&key)
                .arg(format!("{board}:owners"))
                .arg("e1")
                .arg(1)
                .arg(&owner)
                .query_async::<i32>(&mut c)
                .await?;
            assert_eq!(reply, 1);
            Err::<i32, _>(redis::RedisError::from(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            )))
        };
        let proof = async {
            let n = read_claim(&board, "e1", "A", 1, &owner)
                .query_async::<i32>(&mut reader)
                .await?;
            Ok((n == 2).then_some(n))
        };
        let result = timeout(
            Duration::from_secs(2),
            gateway_store::confirm_redis_write(Duration::from_secs(2), lost, proof),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, (2, true));
        assert_eq!(c.hlen::<_, usize>(&key).await.unwrap(), 2);
        let batch = [Release {
            node: NodeKey::from("A"),
            owner: owner.clone(),
            queued: None,
            _admission: None,
            ack: None,
        }];
        assert_eq!(
            release_command(&board, "e1", "test:available", &batch)
                .query_async::<i32>(&mut c)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            read_claim(&board, "e1", "A", 1, &owner)
                .query_async::<i32>(&mut reader)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    #[ignore = "isolated migrated PG and state Redis on loopback"]
    async fn competing_nodes_and_persisted_release_recovery() {
        let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
        let pg = std::env::var("VM2API_TEST_PG_URL").unwrap();
        assert!(url.starts_with("redis://127.0.0.1:"));
        assert!(pg.starts_with("postgres://postgres@127.0.0.1:"));
        let pool = gateway_store::build_pg_pool(&pg, 2).unwrap();
        let peer = gateway_store::build_pg_pool(&pg, 2).unwrap();
        let client = Client::open(url).unwrap();
        let mut c = client.get_connection_manager().await.unwrap();
        let mut other = client.get_connection_manager().await.unwrap();
        let board = format!("test:{}:{{execution}}:v1", uuid::Uuid::new_v4());
        let epoch = format!("{board}:epoch");
        let _: () = c.set(&epoch, "e1").await.unwrap();
        let request = uuid::Uuid::new_v4().to_string();
        let grant = |name: &str, owner: &str| {
            let mut cmd = redis::cmd("EVAL");
            cmd.arg(CLAIM)
                .arg(3)
                .arg(&epoch)
                .arg(format!("{board}:{name}"))
                .arg(format!("{board}:owners"))
                .arg("e1")
                .arg(2)
                .arg(owner);
            cmd
        };
        let a = execution_owner(&request);
        let b = execution_owner(&request);
        let left = grant("A", &a);
        let right = grant("B", &b);
        let (x, y) = tokio::join!(
            left.query_async::<i32>(&mut c),
            right.query_async::<i32>(&mut other)
        );
        let (node, owner) = match (x.unwrap(), y.unwrap()) {
            (1, -3) => ("A", a),
            (-3, 1) => ("B", b),
            other => panic!("unexpected authorization {other:?}"),
        };
        // Model a lost reply. The other client sees exactly the original
        // grant. No new EVAL of CLAIM is needed or permitted.
        let different = execution_owner(&request);
        for (generation, cap, token, expected) in [
            ("e1", 2, &owner, 1),
            ("e2", 2, &owner, 0),
            ("e1", 1, &owner, 0),
            ("e1", 2, &different, 0),
        ] {
            assert_eq!(
                read_claim(&board, generation, node, cap, token)
                    .query_async::<i32>(&mut other)
                    .await
                    .unwrap(),
                expected
            );
        }
        let batch = [Release {
            node: NodeKey::from(node),
            owner,
            queued: None,
            _admission: None,
            ack: None,
        }];
        let cmd = release_command(&board, "e1", "test:available", &batch);
        assert!(
            !retain_failed_releases(
                &pool,
                &board,
                "e1",
                &batch,
                &cmd,
                &mut c,
                Duration::from_secs(1)
            )
            .await
        );
        save_releases(&pool, &board, "e1", &batch).await.unwrap();
        drop(pool);
        let _: () = c.set(&epoch, "e2").await.unwrap();
        assert!(
            retry_releases(&peer, &mut other, &board, "e1")
                .await
                .is_err()
        );
        assert_eq!(
            c.hlen::<_, usize>(format!("{board}:{node}")).await.unwrap(),
            2
        );
        let _: () = c.set(&epoch, "e1").await.unwrap();
        peer.get()
            .await
            .unwrap()
            .execute(
                "UPDATE execution_release_retries SET retry_at=now() WHERE board=$1",
                &[&board],
            )
            .await
            .unwrap();
        assert_eq!(
            retry_releases(&peer, &mut other, &board, "e1")
                .await
                .unwrap(),
            1
        );
        let replacement = execution_owner(&request);
        assert_eq!(
            grant("B", &replacement)
                .query_async::<i32>(&mut c)
                .await
                .unwrap(),
            1
        );
        save_releases(&peer, &board, "e1", &batch).await.unwrap();
        assert_eq!(
            retry_releases(&peer, &mut other, &board, "e1")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            grant("A", &execution_owner(&request))
                .query_async::<i32>(&mut c)
                .await
                .unwrap(),
            -3
        );
        let extra = execution_owner(&uuid::Uuid::new_v4().to_string());
        assert_eq!(
            grant("B", &extra)
                .query_async::<i32>(&mut other)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            grant("B", &extra).query_async::<i32>(&mut c).await.unwrap(),
            1
        );
        assert_eq!(
            grant("B", &execution_owner(&uuid::Uuid::new_v4().to_string()))
                .query_async::<i32>(&mut c)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            c.hget::<_, _, String>(format!("{board}:B"), "limit")
                .await
                .unwrap(),
            "2"
        );
        let extra_release = [Release {
            node: NodeKey::from("B"),
            owner: extra,
            queued: None,
            _admission: None,
            ack: None,
        }];
        assert_eq!(
            release_command(&board, "e1", "test:available", &extra_release)
                .query_async::<i32>(&mut other)
                .await
                .unwrap(),
            1
        );
        let second = [Release {
            node: NodeKey::from("B"),
            owner: replacement,
            queued: None,
            _admission: None,
            ack: None,
        }];
        // Lose both release routes, then restore Redis while PG is still
        // unavailable. A stale epoch can never free the replacement owner.
        let unavailable_pg = gateway_store::build_pg_pool(&pg, 1).unwrap();
        unavailable_pg.close();
        let _: () = c.set(&epoch, "e2").await.unwrap();
        let cmd = release_command(&board, "e1", &format!("{board}:available"), &second);
        let recovery = retain_failed_releases(
            &unavailable_pg,
            &board,
            "e1",
            &second,
            &cmd,
            &mut other,
            Duration::from_secs(1),
        );
        tokio::pin!(recovery);
        assert!(
            timeout(Duration::from_millis(400), &mut recovery)
                .await
                .is_err()
        );
        assert_eq!(c.hlen::<_, usize>(format!("{board}:B")).await.unwrap(), 2);
        let _: () = c.set(&epoch, "e1").await.unwrap();
        assert!(timeout(Duration::from_secs(3), recovery).await.unwrap());
        assert!(
            !c.exists::<_, bool>(format!("{board}:owners"))
                .await
                .unwrap()
        );
    }

    use super::*;

    struct Line {
        board: String,
        conn: ConnectionManager,
        turns: redis::aio::PubSub,
    }

    impl Line {
        async fn open() -> Self {
            let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
            assert!(url.starts_with("redis://127.0.0.1:"));
            let client = Client::open(url).unwrap();
            let board = format!("test:{}:{{execution}}:v1", uuid::Uuid::new_v4());
            let mut conn = client.get_connection_manager().await.unwrap();
            let _: () = conn
                .set_ex(format!("{board}:epoch"), "e1", 120)
                .await
                .unwrap();
            let turns = subscribe(&client, &format!("{board}:queue:turn"), None)
                .await
                .unwrap();
            Self { board, conn, turns }
        }

        async fn claim(&mut self, node: &str, cap: u32, over: u32, ticket: &str) -> (i32, String) {
            let owner = execution_owner(&uuid::Uuid::new_v4().to_string());
            let reply = redis::cmd("EVAL")
                .arg(queue::CLAIM)
                .arg(3)
                .arg(format!("{}:epoch", self.board))
                .arg(format!("{}:{node}", self.board))
                .arg(format!("{}:owners", self.board))
                .arg("e1")
                .arg(cap)
                .arg(&owner)
                .arg(over)
                .arg(node)
                .arg(ticket)
                .query_async(&mut self.conn)
                .await
                .unwrap();
            (reply, owner)
        }

        async fn release(&mut self, node: &str, owner: String) {
            let batch = [Release {
                node: NodeKey::from(node),
                owner,
                queued: None,
                _admission: None,
                ack: None,
            }];
            let n: i32 = release_command(&self.board, "e1", "unused", &batch)
                .query_async(&mut self.conn)
                .await
                .unwrap();
            assert_eq!(n, 1);
        }

        async fn sync(&mut self, queue: &Queue) {
            assert!(
                queue
                    .sync(&mut self.conn, Duration::from_secs(2), false)
                    .await
                    .is_ok()
            );
        }

        async fn turn(&mut self) -> String {
            timeout(Duration::from_secs(2), self.turns.on_message().next())
                .await
                .expect("no turn notice")
                .unwrap()
                .get_payload()
                .unwrap()
        }

        async fn quiet(&mut self) {
            assert!(
                timeout(Duration::from_millis(100), self.turns.on_message().next())
                    .await
                    .is_err()
            );
        }

        async fn leftovers(&mut self) -> Vec<String> {
            let keys: Vec<String> = redis::cmd("KEYS")
                .arg(format!(
                    "{}:queue:*",
                    self.board.replace('{', "\\{").replace('}', "\\}")
                ))
                .query_async(&mut self.conn)
                .await
                .unwrap();
            keys.into_iter()
                .filter(|k| k.contains(":queue:n:") || k.contains(":queue:t:"))
                .collect()
        }
    }

    #[test]
    fn an_offered_round_asks_only_for_the_offered_node() {
        let q = Queue::new("b");
        let nodes = [NodeKey::from("m"), NodeKey::from("n")];
        q.update(1, &nodes, false);
        assert!(q.take_turns(1).is_empty());
        assert!(!q.not_our_turn(1, &nodes[0]), "no offer, so ask freely");
        q.notice(&format!("n {}", q.member(1)));
        assert_eq!(q.take_turns(1), [nodes[1].clone()]);
        assert!(q.not_our_turn(1, &nodes[0]));
        assert!(
            !q.not_our_turn(1, &NodeKey::from("new")),
            "not in that line"
        );
        assert!(q.take_turns(1).is_empty());
        assert!(
            !q.not_our_turn(1, &nodes[0]),
            "the next round starts afresh"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn line_spans_gateways_and_newcomers_cannot_overtake_it() {
        let mut l = Line::open().await;
        let (a, b) = (Queue::new(&l.board), Queue::new(&l.board));
        let node = NodeKey::from("n");
        let (one, first) = l.claim("n", 1, 0, "").await;
        assert_eq!(one, 2);
        assert_eq!(l.claim("n", 1, 0, "").await.0, 0);
        a.update(1, std::slice::from_ref(&node), true);
        l.sync(&a).await;
        b.update(1, std::slice::from_ref(&node), true);
        l.sync(&b).await;
        l.quiet().await;
        // Released through one gateway, offered to the oldest ticket of the other.
        l.release("n", first).await;
        let notice = l.turn().await;
        assert_eq!(notice, format!("n {}", a.member(1)));
        assert_eq!(a.notice(&notice), Some(node.clone()));
        assert_eq!(b.notice(&notice), None);
        assert!(a.has_turn(1, &node) && !b.has_turn(1, &node));
        // The unit is free, but neither a newcomer nor the second may take it.
        assert_eq!(l.claim("n", 1, 0, "").await.0, -4);
        assert_eq!(l.claim("n", 1, 0, &b.member(1)).await.0, -4);
        // A returning session above the ordinary limit does not queue.
        let (over, extra) = l.claim("n", 1, 1, "").await;
        assert_eq!(over, 2);
        assert_eq!(l.claim("n", 1, 0, &a.member(1)).await.0, 0);
        l.release("n", extra).await;
        assert_eq!(l.turn().await, format!("n {}", a.member(1)));
        let (won, owner) = l.claim("n", 1, 0, &a.member(1)).await;
        assert_eq!(won, 2);
        a.granted(1);
        a.cancel(1);
        l.sync(&a).await;
        l.release("n", owner).await;
        assert_eq!(l.turn().await, format!("n {}", b.member(1)));
        assert_eq!(l.claim("n", 1, 0, &b.member(1)).await.0, 2);
        assert_eq!(l.leftovers().await, Vec::<String>::new());
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn joining_cancelling_and_crashing_never_strand_a_free_unit() {
        let mut l = Line::open().await;
        let (a, b) = (Queue::new(&l.board), Queue::new(&l.board));
        let nodes = [NodeKey::from("m"), NodeKey::from("n")];
        let (_, m) = l.claim("m", 1, 0, "").await;
        let (_, n) = l.claim("n", 1, 0, "").await;
        // The release came before the registration: joining offers the unit.
        l.release("m", m).await;
        l.quiet().await;
        a.update(1, &nodes, false);
        l.sync(&a).await;
        assert_eq!(l.turn().await, format!("m {}", a.member(1)));
        b.update(1, &nodes, false);
        l.sync(&b).await;
        l.turn().await;
        // Cancelled with the offer in hand: the next ticket gets it.
        a.cancel(1);
        l.sync(&a).await;
        assert_eq!(l.turn().await, format!("m {}", b.member(1)));
        // One grant leaves every line, so it cannot be offered a second unit.
        let (won, m) = l.claim("m", 1, 0, &b.member(1)).await;
        assert_eq!(won, 2);
        assert_eq!(l.leftovers().await, Vec::<String>::new());
        l.release("n", n).await;
        l.quiet().await;
        // A dead gateway: its lease is gone, and the next look drops its ticket.
        let (_, n) = l.claim("n", 1, 0, "").await;
        a.update(2, &nodes, false);
        l.sync(&a).await;
        b.granted(1);
        b.update(1, &nodes, false);
        l.sync(&b).await;
        let _: () = l
            .conn
            .del(format!(
                "{}:queue:g:{}",
                l.board,
                a.member(2).split(':').next().unwrap()
            ))
            .await
            .unwrap();
        l.release("n", n).await;
        assert_eq!(l.turn().await, format!("n {}", b.member(1)));
        l.release("m", m).await;
        assert_eq!(l.turn().await, format!("m {}", b.member(1)));
        b.cancel(1);
        l.sync(&b).await;
        assert_eq!(l.leftovers().await, Vec::<String>::new());
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn narrow_requests_go_first_without_starving_the_oldest() {
        let mut l = Line::open().await;
        let q = Queue::new(&l.board);
        let node = NodeKey::from("n");
        let (_, mut owner) = l.claim("n", 1, 0, "").await;
        q.update(1, &[node.clone(), NodeKey::from("other")], false);
        l.sync(&q).await;
        for ticket in 2..5 {
            q.update(ticket, std::slice::from_ref(&node), true);
            l.sync(&q).await;
        }
        // Capacity one: only the next ticket is inside the window of the oldest.
        for expected in [2, 1, 3, 4] {
            while timeout(Duration::from_millis(50), l.turns.on_message().next())
                .await
                .is_ok()
            {}
            l.release("n", owner).await;
            assert_eq!(l.turn().await, format!("n {}", q.member(expected)));
            let (won, next) = l.claim("n", 1, 0, &q.member(expected)).await;
            assert_eq!(won, 2);
            q.granted(expected);
            q.cancel(expected);
            l.sync(&q).await;
            owner = next;
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
    async fn two_gateways_never_exceed_a_full_board_and_serve_every_waiter() {
        const CAP: u32 = 2;
        let mut l = Line::open().await;
        let client = Client::open(std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap()).unwrap();
        let nodes = [NodeKey::from("m"), NodeKey::from("n")];
        let running: Arc<[std::sync::atomic::AtomicU32; 2]> = Default::default();
        let mut work = tokio::task::JoinSet::new();
        let mut writers = Vec::new();
        for _ in 0..2 {
            let queue = Arc::new(Queue::new(&l.board));
            writers.push(tokio::spawn(
                queue.clone().run(l.conn.clone(), Duration::from_secs(2)),
            ));
            let (events, _) = broadcast::channel(1024);
            let mut sub = subscribe(&client, &queue.topic(), None).await.unwrap();
            let (q, tx) = (queue.clone(), events.clone());
            writers.push(tokio::spawn(async move {
                while let Some(m) = sub.on_message().next().await {
                    if let Some(node) = q.notice(&m.get_payload::<String>().unwrap()) {
                        let _ = tx.send(node);
                    }
                }
            }));
            for ticket in 1..=60_u64 {
                let (queue, nodes, running) = (queue.clone(), nodes.clone(), running.clone());
                let mut rx = events.subscribe();
                let mut line = Line {
                    board: l.board.clone(),
                    conn: l.conn.clone(),
                    turns: client.get_async_pubsub().await.unwrap(),
                };
                work.spawn(async move {
                    queue.update(ticket, &nodes, false);
                    if ticket % 6 == 0 {
                        tokio::time::sleep(Duration::from_millis(ticket)).await;
                        queue.cancel(ticket);
                        return 0;
                    }
                    loop {
                        for node in queue.take_turns(ticket) {
                            let member = queue.member(ticket);
                            let (won, owner) = line.claim(&node, CAP, 0, &member).await;
                            if won < 1 {
                                continue;
                            }
                            queue.granted(ticket);
                            let slot = &running[usize::from(node == nodes[1])];
                            let now = slot.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            assert!(now < CAP, "duplicate authorization");
                            tokio::time::sleep(Duration::from_millis(3)).await;
                            slot.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            line.release(&node, owner).await;
                            queue.cancel(ticket);
                            return 1;
                        }
                        let _ = rx.recv().await;
                    }
                });
            }
        }
        let mut served = 0;
        timeout(Duration::from_secs(20), async {
            while let Some(n) = work.join_next().await {
                served += n.unwrap();
            }
        })
        .await
        .expect("a waiter was never offered a free unit");
        assert_eq!(served, 100);
        timeout(Duration::from_secs(3), async {
            while !l.leftovers().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("cancelled tickets remain in line");
        for w in writers {
            w.abort();
        }
    }

    #[test]
    fn owner_correlates_without_reusing_authority_or_storing_client_text() {
        let request = uuid::Uuid::new_v4();
        let a = execution_owner(&request.to_string());
        let b = execution_owner(&request.to_string());
        assert_eq!(a.len(), 64);
        assert!(a.starts_with(&request.simple().to_string()));
        assert_ne!(a, b);
        let opaque = execution_owner("arbitrary-client-value");
        assert_eq!(opaque.len(), 32);
        assert!(!opaque.contains("client"));
    }

    #[tokio::test]
    async fn admission_survives_disconnect_and_out_of_order_board_releases() {
        for disconnect_first in [true, false] {
            let (done, mut returned) = oneshot::channel();
            let permit = gateway_store::ConcurrencyPermit::new(
                "key",
                "token",
                Some(Box::new(move || {
                    let _ = done.send(());
                })),
            );
            let (body, exec) = with_admission(permit, async {
                let claim = || Release {
                    node: NodeKey::from("node"),
                    owner: String::new(),
                    queued: None,
                    _admission: ADMISSION.try_with(Arc::clone).ok(),
                    ack: None,
                };
                (claim(), claim())
            });
            let (first, second) = tokio::spawn(exec).await.unwrap();
            drop(second);
            if disconnect_first {
                drop(body);
                assert!(matches!(
                    returned.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                drop(first);
            } else {
                drop(first);
                assert!(matches!(
                    returned.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                drop(body);
            }
            assert_eq!(returned.try_recv(), Ok(()));
        }
    }

    #[tokio::test]
    async fn unbound_release_needs_positive_ack_and_survives_waiter_cancellation() {
        for reply in [Some(true), Some(false), None] {
            let (tx, mut rx) = mpsc::channel(1);
            let grant = Box::new(Grant {
                authorized: true,
                command_timeout: Duration::from_millis(20),
                pending: Some((
                    tx.try_reserve_owned().unwrap(),
                    Release {
                        owner: "old".into(),
                        node: NodeKey::from("node"),
                        queued: None,
                        _admission: None,
                        ack: None,
                    },
                )),
            });
            let ack = grant.release_unbound();
            if let Some(ok) = reply {
                let msg = rx.try_recv().unwrap();
                msg.ack.unwrap().send(ok).unwrap();
                assert_eq!(ack.await.is_ok(), ok);
            } else {
                drop(ack);
                assert_eq!(rx.try_recv().unwrap().owner, "old");
            }
        }
    }

    #[test]
    fn last_grant_only_retires_unused_probes_of_the_same_generation() {
        let mut hints = Hints::default();
        let node = NodeKey::from("n");
        let version = hints.begin(&node, 2).unwrap();
        assert_eq!(hints.observe_full(&node, version), 1);
        assert!(hints.begin(&node, 2).is_none());
        hints.released(&node);
        assert_eq!(hints.observe_full(&node, version), 0);
        let next = hints.begin(&node, 2).unwrap();
        assert!(hints.begin(&node, 2).is_none());
        hints.reset();
        assert!(hints.begin(&node, 2).is_some());
        assert_eq!(hints.observe_full(&node, next), 0);
        assert!(hints.begin(&node, 2).is_some());
    }

    #[test]
    fn flex_hint_cannot_consume_the_last_candidates_probe() {
        let mut hints = Hints::default();
        let node = NodeKey::from("n");
        hints.mark_for_flex(node.clone(), 2);
        assert_eq!(hints.full_for_flex.get(&node), Some(&2));
        assert!(hints.begin(&node, 2).is_some());
        hints.released(&node);
        assert!(!hints.full_for_flex.contains_key(&node));
        hints.mark_for_flex(node.clone(), 2);
        hints.reset();
        assert!(hints.full_for_flex.is_empty());
    }

    #[test]
    fn exhausted_local_probes_redirect_only_for_the_observed_capacity() {
        let mut hints = Hints::default();
        let node = NodeKey::from("a");
        assert!(hints.begin(&node, 2).is_some());
        assert!(!hints.prefer_alternative(&node, 2, false));
        assert!(hints.begin(&node, 2).is_some());
        assert!(hints.prefer_alternative(&node, 2, false));
        assert!(!hints.prefer_alternative(&node, 3, false));
        hints.released(&node);
        assert!(!hints.prefer_alternative(&node, 2, false));
    }

    #[test]
    fn saturation_deflects_until_release_and_cannot_override_new_capacity() {
        let node = NodeKey::from("primary");
        let mut hints = Hints::default();
        let in_flight = hints.begin(&node, 2).unwrap();
        hints.saturated(node.clone(), 2);
        assert!(hints.begin(&node, 2).is_none());
        assert!(hints.begin(&NodeKey::from("other"), 1).is_some());
        hints.released(&node);
        hints.observe_full(&node, in_flight);
        assert!(hints.begin(&node, 2).is_some());
        assert!(hints.begin(&node, 2).is_none());
        hints.saturated(node.clone(), 2);
        assert!(hints.begin(&node, 3).is_some());
    }

    #[test]
    fn cancelled_head_relays_unused_node_without_another_publish() {
        let hints = Mutex::new(Hints::default());
        let (events, mut rx) = broadcast::channel(8);
        let new = |ticket| Interest {
            hints: &hints,
            events: &events,
            ticket,
            nodes: Vec::new(),
            queue: None,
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
        hints.observe_full(&node, pending);
        let next = hints.begin(&node, 2).unwrap();
        assert!(hints.begin(&node, 2).is_none());
        hints.observe_full(&node, next);
        assert!(hints.begin(&node, 2).is_none());
        assert!(hints.begin(&node, 3).is_some());
        hints.observe_full(&node, next);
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
                _admission: None,
                ack: None,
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
