use super::{BTreeSet, Duration, HashMap, Mutex, NodeKey};
use redis::aio::ConnectionManager;
use std::sync::Arc;
use tokio::{sync::Notify, time::timeout};

const BEAT: Duration = Duration::from_secs(1);
const LEASE_MS: u64 = 5_000;
const SYNC_TICKETS: usize = 64;
const SYNC_NODES: usize = 2_048;
pub(super) const MAX_LINES: usize = 64;

macro_rules! queue_lua {
    ($body:literal) => {
        concat!(
            r#"
local P=string.sub(KEYS[1],1,-6)
local alive={}
local function live(t)
    local g=string.match(t,'^[^:]*')
    if alive[g]==nil then alive[g]=redis.call('EXISTS',P..'queue:g:'..g)==1 end
    return alive[g]
end
local function leave(t)
    local k=P..'queue:t:'..t
    local left={}
    for _,f in ipairs(redis.call('HKEYS',k)) do
        if f~='#' and f~='!' then
            redis.call('ZREM',P..'queue:n:'..f,t)
            left[#left+1]=f
        end
    end
    redis.call('DEL',k)
    return left
end
-- The first n live tickets. One with no other node goes first, but only within
-- one capacity window of the oldest ticket, so that ticket cannot starve.
local function turns(node,n,limit)
    local key=P..'queue:n:'..node
    local rows
    repeat
        local dead=false
        rows=redis.call('ZRANGE',key,0,math.max(n,limit),'WITHSCORES')
        for i=1,#rows,2 do
            if not live(rows[i]) then
                leave(rows[i])
                redis.call('ZREM',key,rows[i])
                dead=true
            end
        end
    until not dead
    local out,rest={},{}
    for i=1,#rows,2 do
        if tonumber(rows[i+1])<=tonumber(rows[2])+limit
            and redis.call('HGET',P..'queue:t:'..rows[i],'!')=='1' then
            out[#out+1]=rows[i]
        else
            rest[#rest+1]=rows[i]
        end
    end
    for _,t in ipairs(rest) do out[#out+1]=t end
    for i=#out,n+1,-1 do out[i]=nil end
    return out
end
-- An empty node has no stored limit. Then offer one turn; its CLAIM stores the
-- limit and offers the rest, so an idle node does not wake a whole line.
local function offer(node,cap)
    if redis.call('EXISTS',P..'queue:n:'..node)==0 then return end
    local limit=tonumber(redis.call('HGET',P..node,'limit') or cap or 1)
    local free=limit-math.max(redis.call('HLEN',P..node)-1,0)
    if free<1 then return end
    local t=turns(node,free,limit)
    if #t>0 then redis.call('PUBLISH',P..'queue:turn',node..' '..table.concat(t,',')) end
end
"#,
            $body
        )
    };
}
pub(super) use queue_lua;

pub(super) const CLAIM: &str = queue_lua!(
    r#"
if redis.call('GET',KEYS[1]) ~= ARGV[1] then return -1 end
local limit=redis.call('HGET',KEYS[2],'limit')
if limit and limit ~= ARGV[2] then return -2 end
if redis.call('HEXISTS',KEYS[2],ARGV[3]) == 1 then return 1 end
local cap,over=tonumber(ARGV[2]),tonumber(ARGV[4])
local free=cap+over-math.max(redis.call('HLEN',KEYS[2])-1,0)
if free<1 then return 0 end
if over==0 then
    local first=turns(ARGV[5],free,cap)
    local mine=#first<free
    for _,t in ipairs(first) do mine=mine or t==ARGV[6] end
    if not mine then return -4 end
end
if #ARGV[3]==64 then
    local request=string.sub(ARGV[3],1,32)
    if redis.call('HSETNX',KEYS[3],request,ARGV[3]) == 0 then return -3 end
end
if limit then
    redis.call('HSET',KEYS[2],ARGV[3],1)
else
    redis.call('HSET',KEYS[2],'limit',ARGV[2],ARGV[3],1)
end
local left=ARGV[6]~='' and leave(ARGV[6]) or {}
if not limit then offer(ARGV[5]) end
for _,node in ipairs(left) do
    if node~=ARGV[5] then offer(node) end
end
if redis.call('HLEN',KEYS[2]) == cap+1 then return 2 end
return 1
"#
);

const SYNC: &str = queue_lua!(
    r#"
local held=redis.call('SET',P..'queue:g:'..ARGV[1],1,'PX',ARGV[2],'GET')
alive[ARGV[1]]=true
local out={held and 1 or 0}
local seen,order={},{}
local function look(node)
    if not seen[node] then seen[node]=true; order[#order+1]=node end
end
for _,w in ipairs(cjson.decode(ARGV[3])) do
    local k=P..'queue:t:'..w.t
    local seq=tonumber(redis.call('HGET',k,'#') or w.seq)
    for _,node in ipairs(leave(w.t)) do look(node) end
    if #w.nodes>0 then
        if seq==0 then seq=redis.call('INCR',P..'queue:seq') end
        redis.call('HSET',k,'#',seq,'!',w.narrow and 1 or 0)
        for _,node in ipairs(w.nodes) do
            redis.call('HSET',k,node,1)
            redis.call('ZADD',P..'queue:n:'..node,seq,w.t)
            look(node)
        end
    end
    out[#out+1]=seq
end
for _,node in ipairs(cjson.decode(ARGV[4])) do look(node) end
for _,node in ipairs(order) do offer(node) end
return out
"#
);

#[derive(Default)]
struct Waiting {
    seq: u64,
    nodes: Vec<NodeKey>,
    narrow: bool,
    turns: BTreeSet<NodeKey>,
    offered: bool,
    version: u64,
    synced: u64,
    sent: bool,
    gone: bool,
}

#[derive(serde::Serialize)]
struct Change {
    t: String,
    seq: u64,
    narrow: bool,
    nodes: Vec<NodeKey>,
    #[serde(skip)]
    ticket: u64,
    #[serde(skip)]
    version: u64,
}

pub(super) struct Queue {
    gateway: String,
    board: String,
    tickets: Mutex<HashMap<u64, Waiting>>,
    changed: Notify,
}

impl Queue {
    pub(super) fn new(board: &str) -> Self {
        Self {
            gateway: uuid::Uuid::new_v4().simple().to_string(),
            board: board.to_owned(),
            tickets: Mutex::default(),
            changed: Notify::new(),
        }
    }

    pub(super) fn topic(&self) -> String {
        format!("{}:queue:turn", self.board)
    }

    pub(super) fn member(&self, ticket: u64) -> String {
        if ticket == 0 {
            return String::new();
        }
        format!("{}:{ticket}", self.gateway)
    }

    pub(super) fn update(&self, ticket: u64, nodes: &[NodeKey], narrow: bool) {
        let mut nodes = nodes.to_vec();
        nodes.sort_unstable();
        let mut tickets = self.tickets.lock();
        if nodes.is_empty() && !tickets.contains_key(&ticket) {
            return;
        }
        let w = tickets.entry(ticket).or_default();
        if w.nodes == nodes && w.narrow == narrow {
            return;
        }
        w.turns.retain(|n| nodes.binary_search(n).is_ok());
        w.nodes = nodes;
        w.narrow = narrow;
        w.version += 1;
        drop(tickets);
        self.changed.notify_one();
    }

    /// CLAIM removes this ticket from every line; still confirm empty set so an in-flight registration cannot re-add it.
    pub(super) fn granted(&self, ticket: u64) {
        if let Some(w) = self.tickets.lock().get_mut(&ticket) {
            w.nodes.clear();
            w.turns.clear();
            w.version += 1;
            self.changed.notify_one();
        }
    }

    pub(super) fn cancel(&self, ticket: u64) {
        let mut tickets = self.tickets.lock();
        let Some(w) = tickets.get_mut(&ticket) else {
            return;
        };
        if !w.sent {
            tickets.remove(&ticket);
            return;
        }
        w.nodes.clear();
        w.gone = true;
        w.version += 1;
        drop(tickets);
        self.changed.notify_one();
    }

    pub(super) fn registered(&self, ticket: u64, node: &NodeKey) -> bool {
        self.tickets
            .lock()
            .get(&ticket)
            .is_some_and(|w| w.nodes.binary_search(node).is_ok())
    }

    pub(super) fn has_turn(&self, ticket: u64, node: &NodeKey) -> bool {
        self.tickets
            .lock()
            .get(&ticket)
            .is_some_and(|w| w.turns.contains(node))
    }

    pub(super) fn take_turns(&self, ticket: u64) -> Vec<NodeKey> {
        let mut tickets = self.tickets.lock();
        let Some(w) = tickets.get_mut(&ticket) else {
            return Vec::new();
        };
        w.offered = !w.turns.is_empty();
        std::mem::take(&mut w.turns).into_iter().collect()
    }

    pub(super) fn not_our_turn(&self, ticket: u64, node: &NodeKey) -> bool {
        self.tickets
            .lock()
            .get(&ticket)
            .is_some_and(|w| w.offered && w.nodes.binary_search(node).is_ok())
    }

    pub(super) fn notice(&self, message: &str) -> Option<NodeKey> {
        let (node, members) = message.rsplit_once(' ')?;
        let node = NodeKey::from(node);
        let mut tickets = self.tickets.lock();
        let mut ours = false;
        for member in members.split(',') {
            let Some((gateway, ticket)) = member.split_once(':') else {
                continue;
            };
            if gateway == self.gateway
                && let Ok(ticket) = ticket.parse()
                && let Some(w) = tickets.get_mut(&ticket)
                && w.nodes.binary_search(&node).is_ok()
            {
                w.turns.insert(node.clone());
                ours = true;
            }
        }
        ours.then_some(node)
    }

    pub(super) fn resubscribed(&self) {
        self.forget_synced();
        self.changed.notify_one();
    }

    fn forget_synced(&self) {
        for w in self.tickets.lock().values_mut() {
            w.version += 1;
        }
    }

    fn changes(&self) -> Vec<Change> {
        let mut tickets = self.tickets.lock();
        let mut due: Vec<_> = tickets
            .iter()
            .filter(|(_, w)| w.version != w.synced)
            .map(|(&id, _)| id)
            .collect();
        due.sort_unstable();
        let mut size = 0;
        let mut out = Vec::new();
        for id in due.into_iter().take(SYNC_TICKETS) {
            let Some(w) = tickets.get_mut(&id) else {
                continue;
            };
            size += w.nodes.len();
            if size > SYNC_NODES && !out.is_empty() {
                break;
            }
            w.sent = true;
            out.push(Change {
                t: self.member(id),
                seq: w.seq,
                narrow: w.narrow,
                nodes: w.nodes.clone(),
                ticket: id,
                version: w.version,
            });
        }
        out
    }

    fn confirm(&self, changes: &[Change], reply: &[u64]) {
        let mut tickets = self.tickets.lock();
        for (change, &seq) in changes.iter().zip(reply) {
            if let Some(w) = tickets.get_mut(&change.ticket) {
                w.seq = seq;
                w.synced = change.version;
                if w.gone && w.version == w.synced {
                    tickets.remove(&change.ticket);
                }
            }
        }
    }

    fn waited_nodes(&self) -> BTreeSet<NodeKey> {
        self.tickets
            .lock()
            .values()
            .flat_map(|w| w.nodes.iter().cloned())
            .collect()
    }

    fn is_idle(&self) -> bool {
        self.tickets.lock().is_empty()
    }

    pub(super) async fn sync(
        &self,
        conn: &mut ConnectionManager,
        limit: Duration,
        sweep: bool,
    ) -> Result<bool, ()> {
        let changes = self.changes();
        let nodes = if sweep {
            self.waited_nodes()
        } else {
            BTreeSet::new()
        };
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(SYNC)
            .arg(1)
            .arg(format!("{}:epoch", self.board))
            .arg(&self.gateway)
            .arg(LEASE_MS)
            .arg(serde_json::to_string(&changes).map_err(drop)?)
            .arg(serde_json::to_string(&nodes).map_err(drop)?);
        let started = std::time::Instant::now();
        let reply = match timeout(limit, cmd.query_async::<Vec<u64>>(conn)).await {
            Ok(Ok(reply)) if reply.len() == changes.len() + 1 => reply,
            _ => return Err(()),
        };
        self.confirm(&changes, &reply[1..]);
        tracing::debug!(target:"gateway_execution::queue_sync",tickets=changes.len(),
            nodes=changes.iter().map(|c| c.nodes.len()).sum::<usize>(),sweep,
            sync_us=started.elapsed().as_micros() as u64);
        Ok(reply[0] == 1)
    }

    /// Single writer for this gateway's tickets so departures cannot be overtaken by earlier registrations.
    pub(super) async fn run(self: Arc<Self>, mut conn: ConnectionManager, limit: Duration) {
        let mut beat = tokio::time::interval(BEAT);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut leased = false;
        loop {
            let sweep = tokio::select! {
                _ = self.changed.notified() => false,
                _ = beat.tick() => true,
            };
            if self.is_idle() {
                leased = false;
                continue;
            }
            match self.sync(&mut conn, limit, sweep).await {
                Ok(held) => {
                    if leased && !held {
                        tracing::warn!("execution queue lease lapsed, registering again");
                        self.forget_synced();
                    }
                    leased = true;
                    if self.tickets.lock().values().any(|w| w.version != w.synced) {
                        self.changed.notify_one();
                    }
                }
                Err(()) => {
                    tracing::warn!("execution queue sync failed, retrying");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    self.changed.notify_one();
                }
            }
        }
    }
}
