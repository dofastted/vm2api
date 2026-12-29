use super::*;
use gateway_store::LogSink;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

fn request(connection: &str) -> String {
    let body = serde_json::json!({
        "model":"claude-sonnet-4-6", "max_tokens":16, "stream":false,
        "metadata":{"user_id":format!("user_{}_account_aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee_session_aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff", "a".repeat(64))},
        "messages":[{"role":"user","content":"hello"}]
    }).to_string();
    format!(
        "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nConnection: {connection}\r\nx-api-key: {KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

async fn serve_requests(
    pg: &TestPg,
    dir: &TempDir,
) -> (
    std::net::SocketAddr,
    mpsc::Receiver<watch::Sender<bool>>,
    WiredGatewayRuntime,
    Arc<SchedulerEngine>,
    tokio::task::JoinSet<()>,
) {
    let mut servers = tokio::task::JoinSet::new();
    let (tx, pending) = mpsc::channel(1);
    let upstream = Router::new().route(
        "/v1/messages",
        post(move || {
            let tx = tx.clone();
            async move {
                let (finish, gate) = watch::channel(false);
                tx.send(finish).await.unwrap();
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    gated_sse_body(gate),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    seed_e2e_pg(
        &pg.pool,
        KEY,
        &format!("http://{}", listener.local_addr().unwrap()),
    )
    .await;
    servers.spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let db = pg.pool.get().await.unwrap();
    db.batch_execute("UPDATE api_keys SET max_concurrency=1")
        .await
        .unwrap();
    let (app, wired, engine) = wired_app(&dir.path, pg.url.clone(), pg.schema.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    servers.spawn(async move {
        axum::serve(
            GatewayListener(listener),
            app.into_make_service_with_connect_info::<GatewayConnection>(),
        )
        .await
        .unwrap();
    });
    (addr, pending, wired, engine, servers)
}

#[tokio::test]
async fn disconnect_cancels_upstream_and_releases_same_session() {
    let Some(pg) = TestPg::open("nonstream").await else {
        return;
    };
    let dir = TempDir::new("nonstream");
    let (addr, mut pending, mut wired, engine, servers) = serve_requests(&pg, &dir).await;
    // The prefix of the next request suppresses Hyper's own EOF check.
    for (extra, reset) in [
        ("", false),
        ("GET /health HTTP/1.1\r\n", false),
        ("GET /", true),
    ] {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all((request("keep-alive") + extra).as_bytes())
            .await
            .unwrap();
        let finish = timeout(Duration::from_secs(5), pending.recv())
            .await
            .unwrap()
            .unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(engine.health().active_leases, 1);
        assert!(!finish.is_closed());
        if reset {
            client.set_zero_linger().unwrap();
        }
        drop(client);
        timeout(Duration::from_secs(1), finish.closed())
            .await
            .unwrap_or_else(|_| panic!("upstream still running with trailing bytes {extra:?}"));
        assert_eq!(engine.health().active_leases, 0);
        let mut retry = TcpStream::connect(addr).await.unwrap();
        retry.write_all(request("close").as_bytes()).await.unwrap();
        let finish = timeout(Duration::from_secs(1), pending.recv())
            .await
            .expect("same key and session must dispatch immediately")
            .unwrap();
        finish.send(true).unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(2), retry.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }
    wired
        .store
        .logs
        .drain(Duration::from_secs(5))
        .await
        .unwrap();
    let db = pg.pool.get().await.unwrap();
    let rows = db
        .query(
            "SELECT status, error_code, input_tokens, scheduler_session_id
                FROM usage_logs ORDER BY status",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 6);
    let session: String = rows[0].get(3);
    assert!(!session.is_empty());
    for row in &rows {
        assert_eq!(row.get::<_, String>(3), session);
    }
    for row in &rows[3..] {
        assert_eq!(row.get::<_, i32>(0), 499);
        assert_eq!(row.get::<_, String>(1), "client_cancelled");
        assert_eq!(row.get::<_, i64>(2), 10);
    }
    drop(servers);
    wired.stop_background_jobs();
    drop(db);
    pg.cleanup().await;
}

#[tokio::test]
async fn slow_responses_survive_pipeline_close_and_write_half_close() {
    let Some(pg) = TestPg::open("slow_nonstream").await else {
        return;
    };
    let dir = TempDir::new("slow-nonstream");
    let (addr, mut pending, mut wired, _, servers) = serve_requests(&pg, &dir).await;
    enum Client {
        Pipeline,
        HalfCloseDuringDispatch,
        HalfCloseAfterUpload,
    }
    use Client::*;
    for mode in [Pipeline, HalfCloseDuringDispatch, HalfCloseAfterUpload] {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(request("keep-alive").as_bytes())
            .await
            .unwrap();
        if matches!(mode, HalfCloseAfterUpload) {
            client.shutdown().await.unwrap();
        }
        let finish = timeout(Duration::from_secs(5), pending.recv())
            .await
            .unwrap()
            .unwrap();
        match mode {
            HalfCloseDuringDispatch => client.shutdown().await.unwrap(),
            Pipeline => client.write_all(request("close").as_bytes()).await.unwrap(),
            HalfCloseAfterUpload => {}
        }
        sleep(Duration::from_millis(250)).await;
        finish.send(true).expect("client is still reading");
        if matches!(mode, Pipeline) {
            let second = timeout(Duration::from_secs(2), pending.recv())
                .await
                .expect("pipelined request must dispatch")
                .unwrap();
            sleep(Duration::from_millis(250)).await;
            second
                .send(true)
                .expect("Connection: close still needs its response");
        }
        let mut response = String::new();
        timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        let replies = if matches!(mode, Pipeline) { 2 } else { 1 };
        assert_eq!(
            response.matches("HTTP/1.1 200").count(),
            replies,
            "{response}"
        );
        assert_eq!(response.matches("end_turn").count(), replies, "{response}");
    }
    drop(servers);
    wired.stop_background_jobs();
    pg.cleanup().await;
}
