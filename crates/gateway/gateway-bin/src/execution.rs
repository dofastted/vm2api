//! State Redis owns the finite units of each physical node, across pools and
//! gateway processes. Rust still owns compatibility, priority and lease lifetime.
use crate::GatewayConfig;
use futures_util::StreamExt;
use gateway_store::StoreError;
use redis::{AsyncCommands, Client, aio::ConnectionManager};
use scheduler_core::execution::{Claim, ExecutionBoard, ExecutionPermit, ExecutionUnavailable};
use scheduler_proto::NodeKey;
use std::{sync::Arc, time::Duration};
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
if redis.call('HDEL',KEYS[2],ARGV[2]) == 0 then return 0 end
if redis.call('HLEN',KEYS[2]) == 1 then redis.call('DEL',KEYS[2]) end
redis.call('PUBLISH',ARGV[3],ARGV[4])
return 1
"#;

struct Board {
    conn: ConnectionManager,
    epoch: String,
    namespace: String,
    releases: mpsc::Sender<Release>,
    events: broadcast::Sender<NodeKey>,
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
}

// Reserve space for cleanup *before* writing. Even cancellation while awaiting
// the Redis reply cannot silently discard a release under backpressure.
struct Grant {
    pending: Option<(mpsc::OwnedPermit<Release>, Release)>,
    authorized: bool,
}
impl Grant {
    fn enqueue(&mut self) {
        if let Some((tx, msg)) = self.pending.take() {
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

    fn claim<'a>(&'a self, node: &'a NodeKey, capacity: u32) -> Claim<'a> {
        Box::pin(async move {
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
                    grant.authorized = true;
                    Ok(Some(Box::new(grant) as Box<dyn ExecutionPermit>))
                }
                0 => {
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
    let wake = events.clone();
    let topic = channel.clone();
    let listener = tokio::spawn(async move {
        loop {
            while let Some(msg) = subscriber.on_message().next().await {
                if let Ok(node) = msg.get_payload::<String>() {
                    let _ = wake.send(node.into());
                }
            }
            // An interrupted subscription can miss releases. A single rescan
            // after SUBSCRIBE closes that window; there is no capacity timer.
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(Ok(s)) = timeout(connect_timeout, subscribe(&client, &topic)).await {
                    subscriber = s;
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
        while let Some(msg) = rx.recv().await {
            let mut released = false;
            for delay in [0, 50, 250, 1000] {
                if delay != 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let response = timeout(
                    command_timeout,
                    redis::cmd("EVAL")
                        .arg(RELEASE)
                        .arg(2)
                        .arg(format!("{prefix}:epoch"))
                        .arg(format!("{prefix}:{}", msg.node))
                        .arg(&generation)
                        .arg(&msg.owner)
                        .arg(&channel)
                        .arg(msg.node.as_str())
                        .query_async::<i32>(&mut writer),
                )
                .await;
                if matches!(response, Ok(Ok(0 | 1))) {
                    released = true;
                    break;
                }
            }
            if !released {
                tracing::error!(node=%msg.node,owner=%msg.owner,"shared execution needs reconciliation");
            }
        }
    });
    Ok(Arc::new(Board {
        conn,
        epoch,
        namespace: ns,
        releases,
        events,
        listener,
        command_timeout,
    }))
}
