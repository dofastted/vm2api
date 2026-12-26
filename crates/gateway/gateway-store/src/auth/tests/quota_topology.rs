//! Two independent PG pools and caches. Only the test-owned loopback relays
//! disconnect; servers, their configuration and other clients are untouched.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const PEER: &str = "VM2_TEST_QUOTA_PEER_PORT";
const PREFIX: &str = "VM2_TEST_QUOTA_PREFIX";
const TEST: &str = "auth::request_quota_tests::topology::two_process_recovery";

pub(super) async fn listen() -> TcpListener {
    TcpListener::bind(("127.0.0.1", 0)).await.unwrap()
}

pub(super) fn port(server: &TcpListener) -> u16 {
    server.local_addr().unwrap().port()
}

fn redis_port(name: &str) -> u16 {
    let url = std::env::var(name).expect("loopback Redis URL required");
    url.strip_prefix("redis://127.0.0.1:")
        .and_then(|s| s.strip_suffix("/0"))
        .and_then(|s| s.parse().ok())
        .expect("test requires a numeric loopback port and DB 0")
}

// The watch generation also invalidates sockets accepted just before a cut.
async fn relay(target: u16, mut offline: watch::Receiver<bool>) -> String {
    let server = listen().await;
    let url = format!("redis://127.0.0.1:{}/0", port(&server));
    tokio::spawn(async move {
        let mut links = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                change = offline.changed() => if change.is_err() { break },
                Some(done) = links.join_next(), if !links.is_empty() => done.unwrap(),
                req = server.accept(), if links.len() < 16 => {
                    let (mut local, _) = req.unwrap();
                    let mut state = offline.clone();
                    if *state.borrow_and_update() {continue;}
                    links.spawn(async move {
                        tokio::select! {
                            _ = state.changed() => {},
                            _ = async {
                                let mut remote = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                                // Reset/broken pipe is expected when the test partitions the relay.
                                let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                            } => {}
                        }
                    });
                }
            }
        }
    });
    url
}

pub(super) async fn barrier(peer: &mut TcpStream, value: u8) -> u8 {
    peer.write_u8(value).await.unwrap();
    peer.read_u8().await.unwrap()
}

async fn healthy(cache: &GatewayCache) -> (bool, bool) {
    let primary = cache.ping_redis().await.is_some_and(|p| p.0);
    let state = match cache.state_redis_connection() {
        Some(mut conn) => {
            cache
                .state_redis_op(async { redis::cmd("PING").query_async::<String>(&mut conn).await })
                .await
                .as_deref()
                == Some("PONG")
        }
        None => false,
    };
    (primary, state)
}

async fn compete(
    pg: crate::PgPool,
    config: GatewayCacheConfig,
    mut peer: TcpStream,
    cut: Option<&watch::Sender<bool>>,
) {
    let enabled = config.redis_url.is_some();
    let dual = config.redis_state_url.is_some();
    let cache = Arc::new(GatewayCache::connect(config).await);
    let auth = GatewayAuthStore::new(
        StoreDatabase::Postgres(pg.clone()),
        cache.clone(),
        AuthStoreConfig::default(),
    );
    assert_eq!(cache.has_separate_state_redis(), dual);
    assert_eq!(healthy(&cache).await, (enabled, enabled));
    assert_eq!(barrier(&mut peer, 1).await, 1);
    if let Some(tx) = cut {
        tx.send_replace(true);
    }
    assert_eq!(barrier(&mut peer, 2).await, 2);
    while healthy(&cache).await != (false, false) {
        tokio::task::yield_now().await;
    }
    let metric = |slot: &str| cache.metrics_snapshot(false)[slot].clone();
    if enabled {
        assert_eq!(metric("l2_redis")["recovery_pending"], true);
        if dual {
            assert_eq!(metric("l2_redis_state")["recovery_pending"], true);
        }
    }
    assert_eq!(barrier(&mut peer, 3).await, 3);
    let hold = auth
        .reserve_request_quota("k", "shared-caller-id")
        .await
        .unwrap();
    let won = u8::from(hold.is_some());
    assert_eq!(won + barrier(&mut peer, won).await, 1);
    let db = pg.get().await.unwrap();
    let op: String = db
        .query_one(
            "SELECT op_id FROM request_quota_holds WHERE api_key_id='k'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    if let Some(tx) = cut {
        tx.send_replace(false);
    }
    assert_eq!(barrier(&mut peer, 4).await, 4);
    if enabled {
        while healthy(&cache).await != (true, true) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for slot in ["l2_redis", "l2_redis_state"]
            .iter()
            .take(if dual { 2 } else { 1 })
        {
            let metrics = metric(slot);
            assert_eq!(metrics["recoveries"], 1);
            assert_eq!(metrics["recovery_pending"], false);
        }
    }
    assert!(
        auth.reserve_after_admission("k", "reconnect", true)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(barrier(&mut peer, 5).await, 5);
    let replay = [operation(&op), operation(&op)];
    let applied = auth
        .commit_billing_ops_to_db(&replay, &now_iso(), false)
        .await
        .unwrap()
        .len() as u8;
    assert_eq!(applied + barrier(&mut peer, applied).await, 1);
    drop(hold);
    assert!(
        auth.reserve_after_admission("k", "settled", true)
            .await
            .unwrap()
            .is_none()
    );
    let valid: bool = db
        .query_one(
            "SELECT requests=1 AND quota_requests_used=1 AND tokens_in=21
        AND tokens_out=8 AND (SELECT count(*) FROM billing_applied_ops)=1
        AND NOT EXISTS(SELECT FROM request_quota_holds) FROM api_keys WHERE id='k'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(valid);
    eprintln!(
        "topology pid={} redis={enabled} dual={dual} won={won} settled={applied}",
        std::process::id()
    );
}

fn config(prefix: String, primary: Option<String>, state: Option<String>) -> GatewayCacheConfig {
    GatewayCacheConfig {
        key_prefix: prefix,
        redis_url: primary,
        redis_state_url: state,
        circuit_failure_threshold: 1,
        circuit_cooldowns_ms: vec![100],
        ..Default::default()
    }
}

async fn scenario(topology: u8) {
    let pg = fixture().await.expect("isolated PG required");
    let (gate, rx) = watch::channel(false);
    let primary = match topology {
        0 => None,
        1 => Some(relay(redis_port("VM2API_TEST_REDIS_STATE_URL"), rx.clone()).await),
        _ => Some(relay(redis_port("VM2API_TEST_REDIS_URL"), rx.clone()).await),
    };
    let state = if topology == 2 {
        Some(relay(redis_port("VM2API_TEST_REDIS_STATE_URL"), rx).await)
    } else {
        None
    };
    let server = listen().await;
    let prefix = format!("topology:{}:", uuid::Uuid::new_v4().simple());
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", TEST, "--nocapture"])
        // Its own result line must not count as another passed case.
        .stdout(std::process::Stdio::null())
        .env(PEER, port(&server).to_string())
        .env(PREFIX, &prefix)
        .env("VM2API_TEST_PG_URL", &pg.url);
    for (k, v) in [
        ("VM2API_TEST_REDIS_URL", &primary),
        ("VM2API_TEST_REDIS_STATE_URL", &state),
    ] {
        cmd.env_remove(k);
        if let Some(url) = v {
            cmd.env(k, url);
        }
    }
    let mut child = cmd.spawn().unwrap();
    let (peer, _) = server.accept().await.unwrap();
    compete(
        pg.pool.clone(),
        config(prefix, primary, state),
        peer,
        Some(&gate),
    )
    .await;
    assert!(child.wait().await.unwrap().success());
    pg.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated loopback PG and two Redis instances"]
async fn two_process_recovery() {
    let url = crate::db::test_pg::test_pg_url().unwrap();
    assert!(crate::db::test_pg::is_loopback(&url));
    if let Ok(p) = std::env::var(PEER) {
        assert!(url.contains("search_path%3Dt_reqhold_"));
        let local = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|_| format!("redis://127.0.0.1:{}/0", redis_port(name)))
        };
        let cfg = config(
            std::env::var(PREFIX).unwrap(),
            local("VM2API_TEST_REDIS_URL"),
            local("VM2API_TEST_REDIS_STATE_URL"),
        );
        let peer = TcpStream::connect(("127.0.0.1", p.parse::<u16>().unwrap()))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(18),
            compete(crate::build_pg_pool(&url, 2).unwrap(), cfg, peer, None),
        )
        .await
        .unwrap();
        return;
    }
    for topology in 0..=2 {
        tokio::time::timeout(Duration::from_secs(20), scenario(topology))
            .await
            .expect("topology failed to converge");
    }
}
