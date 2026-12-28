use super::credential::Credential;
use super::*;
use crate::journal::{self, JournalState};
use crate::refresh::{EnsureOptions, FileLock, RefreshCoordinator, SlotRef, go_lock_path};
use crate::reset_redeem::{ResetHost, ResetTransport, redeem_reset_credit};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

struct Fixture {
    root: PathBuf,
    file: PathBuf,
    target: SlotRef,
    executor: WorkerExecutor,
    listener: TcpListener,
}

impl Fixture {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("oauth-{}", uuid::Uuid::new_v4()));
        let home = root.join("vm-1/cli-home");
        let file = credfile::slot_worker_credential_path(&home);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, json!({"claudeAiOauth":{"accessToken":"fixture-access", "refreshToken":"fixture-refresh"}}).to_string()).unwrap();
        let target = SlotRef {
            vm_id: "vm-1".into(),
            home_dir: home,
            egress: EgressView::Local(Ok(String::new())),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut executor = WorkerExecutor::new(&root);
        executor.test_addr = Some(listener.local_addr().unwrap());
        Self {
            root,
            file,
            target,
            executor,
            listener,
        }
    }

    fn write(&self, value: Value) {
        credfile::write_refresh_file(&self.file, value.to_string().as_bytes()).unwrap();
    }

    async fn refresh(&self) -> Value {
        self.executor
            .run_refresh_guarded(&self.target, true, Some(4000))
            .await
    }

    async fn accept(&self) -> (TcpStream, String) {
        let (mut stream, _) = timeout(Duration::from_secs(4), self.listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = Vec::new();
        loop {
            let n = stream.read_buf(&mut request).await.unwrap();
            assert_ne!(n, 0);
            let text = std::str::from_utf8(&request).unwrap();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .map(|s| s.parse::<usize>().unwrap())
                    .unwrap_or_default();
                if body.len() >= len {
                    return (stream, text.to_owned());
                }
            }
        }
    }

    async fn reply(&self, status: u16, body: &str) -> String {
        let (mut socket, request) = self.accept().await;
        respond(&mut socket, status, "", body.as_bytes()).await;
        request
    }

    async fn assert_idle(&self) {
        assert!(
            timeout(Duration::from_millis(40), self.listener.accept())
                .await
                .is_err()
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

async fn respond(socket: &mut TcpStream, status: u16, headers: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
}

#[tokio::test]
async fn monitor_clears_only_the_old_worker_park_without_refreshing() {
    use crate::monitor::{MonitorHost, RefreshMonitor};
    use crate::refresh::{SlotRecordWriter, VmUpdate};

    struct Records(parking_lot::Mutex<Vec<Value>>);

    impl MonitorHost for Records {
        fn list_targets(&self) -> Vec<Value> {
            self.0.lock().clone()
        }
        fn slot_ref(&self, _: &Value) -> Option<SlotRef> {
            None
        }
        fn ipv6_enabled(&self) -> bool {
            false
        }
        fn dead_slot_reap(&self) -> crate::revocation::DeadSlotReapConfig {
            Default::default()
        }
    }

    #[async_trait::async_trait]
    impl SlotRecordWriter for Records {
        async fn update_vm(&self, id: &str, update: VmUpdate) -> Result<(), String> {
            let mut rows = self.0.lock();
            let vm = rows.iter_mut().find(|vm| vm["id"] == id).unwrap();
            if id == "changed" {
                vm["claude"]["refresh_error"] = json!("refresh_outcome_unknown");
            }
            update(vm);
            Ok(())
        }
    }

    let rows = ["parked", "changed"]
        .into_iter()
        .map(|id| {
            json!({
                "id": id, "proxy": {"id": "px-local"},
                "claude": {"has_refresh": true, "refresh_error": "worker_upgrade_required"}
            })
        })
        .collect();
    let records = Arc::new(Records(parking_lot::Mutex::new(rows)));
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let executor = Arc::new(WorkerExecutor::new(&root));
    let run = RefreshMonitor::new(
        Default::default(),
        Arc::new(RefreshCoordinator::new(&root, executor)),
        Arc::new(crate::leader::StaticLeader::new(true)),
        records.clone(),
        records.clone(),
        Arc::new(crate::lifecycle::NoLifecycle),
    )
    .run_once()
    .await;
    assert_eq!(run.due, 0);
    assert_eq!(run.revived, ["parked"]);
    let rows = records.0.lock();
    assert_eq!(rows[0]["claude"]["refresh_error"], Value::Null);
    assert_eq!(
        rows[1]["claude"]["refresh_error"],
        "refresh_outcome_unknown"
    );
}

#[tokio::test]
async fn rotation_preserves_unknown_fields_and_generation_strips_email_and_reseals() {
    let fx = Fixture::new().await;
    fx.write(
        json!({"email":"a", "extra":42, "kin_generation":9000000000000_i64,
        "claudeAiOauth":{"emailAddress":"a", "email_address":"b", "custom":true,
        "access_token":"fixture-access", "refresh_token":"fixture-refresh", "_token_version":7,
        "expires_at":1700000000, "scope":"user:inference user:profile", "type":"setup-token"}}),
    );
    let before = Credential::load(&fx.file).unwrap();
    assert_eq!(before.expires, 1700000000000);
    assert_eq!(before.generation, 7);
    let server = async {
        let (mut stream, request) = fx.accept().await;
        assert!(matches!(
            journal::journal_state(&fx.file, "fixture-refresh").unwrap(),
            JournalState::Pending {
                attempt_id: Some(_),
                started_at: Some(_)
            }
        ));
        assert!(
            FileLock::acquire(&go_lock_path(&fx.file), Duration::ZERO)
                .await
                .unwrap()
                .is_none()
        );
        let body = r#"{"client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","grant_type":"refresh_token","refresh_token":"fixture-refresh"}"#;
        assert_eq!(
            request,
            format!(
                "POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nUser-Agent: axios/1.15.2\r\nContent-Length: {}\r\nAccept: application/json, text/plain, */*\r\nContent-Type: application/json\r\nAccept-Encoding: gzip, compress, deflate, br\r\n\r\n{body}",
                body.len()
            )
        );
        respond(
            &mut stream,
            200,
            "",
            br#"{"access_token":"fixture-new","refresh_token":"fixture-next"}"#,
        )
        .await;
    };
    let (out, ()) = tokio::join!(fx.refresh(), server);
    assert_eq!(out["body"]["refreshed"], true);
    assert!(!out.to_string().contains("fixture-"));
    assert!(!journal::journal_path(&fx.file).exists());
    let raw = fs::read_to_string(&fx.file).unwrap();
    assert!(raw.ends_with('\n') && !raw.contains("email"));
    let doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["extra"], 42);
    assert_eq!(doc["kinGeneration"], 9000000000001_i64);
    let oauth = &doc["claudeAiOauth"];
    assert_eq!(oauth["kinGeneration"], doc["kinGeneration"]);
    assert_eq!(oauth["custom"], true);
    assert_eq!(oauth["type"], "setup-token");
    assert_eq!(oauth["scopes"], json!(["user:inference", "user:profile"]));
    assert_eq!(oauth["refreshToken"], "fixture-next");
    assert_eq!(
        fs::metadata(&fx.file).unwrap().permissions().mode() & 0o222,
        0
    );
    let (out, _) = tokio::join!(
        fx.refresh(),
        fx.reply(200, r#"{"access_token":"fixture-again","scope":"s"}"#)
    );
    assert_eq!(out["ok"], true);
    let current = Credential::load(&fx.file).unwrap();
    assert_eq!(current.refresh, "fixture-next");
    assert_eq!(current.scopes, ["s"]);
    assert!(current.expires > js::now_ms() + 7 * 3_600_000);
}

#[tokio::test]
async fn setup_and_api_key_import_roundtrip_schemes_and_type_switches() {
    let fx = Fixture::new().await;
    let home = &fx.target.home_dir;
    let key = format!("{}{}", "sk-ant-api03-", "fixture");
    let crate::import::ImportPlan::Direct(import) =
        crate::import::plan_import(&json!({"api_key":key}), false, js::now_ms())
    else {
        panic!("API key import")
    };
    let write = |v: &Value| {
        credfile::write_worker_credential_file(home, v, &Default::default())
            .unwrap()
            .unwrap()
    };
    write(&import);
    let api = Credential::load(&fx.file).unwrap();
    assert_eq!(api.access, key);
    assert!(!api.due(0));
    assert_eq!(api.scheme, "x_api_key");
    assert_eq!(fx.refresh().await["body"]["refreshed"], false);
    write(&json!({"type":"apikey", "api_key":key,"auth_scheme":"bearer"}));
    assert_eq!(
        Credential::load(&fx.file).unwrap().scheme,
        "authorization_bearer"
    );
    let oauth = json!({"type":"oauth","access_token":"fixture-access","refresh_token":"fixture-refresh", "scope":"user:profile"});
    write(&oauth);
    assert_eq!(Credential::load(&fx.file).unwrap().kind, "oauth");
    for kind in ["setup-token", "official-setup-token"] {
        fx.write(json!({"type":kind,"claudeAiOauth":{"accessToken":"a","scopes":["user:profile","user:inference"]}}));
        let mut setup = Credential::load(&fx.file).unwrap();
        assert_eq!(setup.kind, kind);
        assert!(!setup.due(0));
        setup.expires = 1;
        assert!(setup.due(0));
        if kind == "official-setup-token" {
            setup.refresh = "unused".into();
        }
        setup.save(&fx.file).unwrap();
        assert!(Credential::load(&fx.file).unwrap().refresh.is_empty());
        write(&oauth);
        assert_eq!(Credential::load(&fx.file).unwrap().kind, "oauth");
    }
    fx.assert_idle().await;
}

#[tokio::test]
async fn journal_atomic_replace_stale_cleanup_bad_journal_and_rename_failure() {
    let fx = Fixture::new().await;
    let path = journal::journal_path(&fx.file);
    fs::create_dir(&path).unwrap();
    assert!(journal::write(&fx.file, "fixture-refresh", "id").is_err());
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
    fs::remove_dir(&path).unwrap();
    fs::write(&path, b"{").unwrap();
    assert_eq!(
        fx.refresh().await["body"]["error"]["code"],
        "refresh_outcome_unknown"
    );
    journal::write(&fx.file, "old", "id").unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (out, _) = tokio::join!(
        fx.refresh(),
        fx.reply(
            400,
            r#"{"error":"invalid_grant","error_description":"private-text"}"#
        )
    );
    assert_eq!(out["body"]["grant_rejected"], true);
    assert_eq!(out["status"], 400);
    assert!(!out.to_string().contains("private-text"));
    assert!(!path.exists());
    fx.assert_idle().await;
}

#[tokio::test]
async fn truncated_503_retries_then_success_clears_journal() {
    let fx = Fixture::new().await;
    let server = async {
        let (mut stream, _) = fx.accept().await;
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 99\r\n\r\n{")
            .await
            .unwrap();
        drop(stream);
        fx.reply(
            200,
            r#"{"access_token":"fixture-new","refresh_token":"fixture-next"}"#,
        )
        .await;
    };
    let (out, ()) = tokio::join!(fx.refresh(), server);
    assert_eq!(out["ok"], true);
    assert_eq!(out["body"]["refreshed"], true);
    assert_eq!(Credential::load(&fx.file).unwrap().refresh, "fixture-next");
    assert!(!journal::journal_path(&fx.file).exists());
}

#[tokio::test]
async fn truncated_success_invalid_json_or_missing_access_never_replayed() {
    for body in ["", "{", "{}"] {
        let fx = Fixture::new().await;
        let server = async {
            let (mut stream, _) = fx.accept().await;
            if body.is_empty() {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{")
                    .await
                    .unwrap();
            } else {
                respond(&mut stream, 200, "", body.as_bytes()).await;
            }
        };
        let (out, ()) = tokio::join!(fx.refresh(), server);
        for result in [out, fx.refresh().await] {
            assert_eq!(result["body"]["error"]["code"], "refresh_outcome_unknown");
        }
        assert!(
            journal::journal_state(&fx.file, "fixture-refresh")
                .unwrap()
                .blocks_refresh()
        );
        fx.assert_idle().await;
    }
}

#[tokio::test]
async fn lock_wait_times_out_then_reloads_credential_under_lock() {
    let fx = Fixture::new().await;
    let lock = FileLock::acquire(&go_lock_path(&fx.file), Duration::ZERO)
        .await
        .unwrap()
        .unwrap();
    let now = Instant::now();
    let out = fx
        .executor
        .run_refresh_guarded(&fx.target, true, Some(60))
        .await;
    assert_eq!(out["body"]["error"]["code"], "worker_timeout");
    assert!(now.elapsed() >= Duration::from_millis(55));
    let release = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        fx.write(json!({"access_token":"fixture-access", "expires_at":js::now_ms()+3600000}));
        drop(lock);
    };
    let (out, ()) = tokio::join!(
        fx.executor
            .run_refresh_guarded(&fx.target, false, Some(1000)),
        release
    );
    assert_eq!(out["body"]["refreshed"], false);
    fx.assert_idle().await;
}

#[tokio::test]
async fn timeout_after_send_keeps_journal_and_never_commits_late_answer() {
    let fx = Fixture::new().await;
    let before = fs::read(&fx.file).unwrap();
    let server = async {
        let (mut stream, _) = fx.accept().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"access_token\":\"x\"}")
            .await;
    };
    let (out, ()) = tokio::join!(
        fx.executor.run_refresh_guarded(&fx.target, true, Some(100)),
        server
    );
    assert_eq!(out["body"]["error"]["code"], "refresh_outcome_unknown");
    assert_eq!(before, fs::read(&fx.file).unwrap());
    assert!(journal::journal_path(&fx.file).exists());
}

#[tokio::test]
async fn read_only_requests_match_wire_contract_and_ignore_slot_endpoint_overrides() {
    let fx = Fixture::new().await;
    let run = fx.root.join("vm-1/run");
    fs::create_dir(&run).unwrap();
    fs::write(run.join("worker.json"),json!({"oauth_user_agent":"fixture-cli", "cookie":"private",
        "test_endpoints":true,"anthropic_base_url":"http://wrong.invalid", "oauth_token_url":"https://user@wrong.invalid"}).to_string()).unwrap();
    let original = fs::read(&fx.file).unwrap();
    let call = WorkerCall {
        body: Some(
            json!({"organization_uuid":"AAAAAAAA-1111-2222-3333-444444444444",
        "grant_id":"grant_1","request_id":"A-2"}),
        ),
        ..Default::default()
    };
    for (op, line) in [
        (WorkerOp::Usage, "GET /api/oauth/usage"),
        (WorkerOp::Profile, "GET /api/oauth/profile"),
        (WorkerOp::Models, "GET /v1/models?limit=1000"),
        (
            WorkerOp::ResetStatus,
            "GET /api/oauth/usage?cedar_ember=1&skip_spend=1",
        ),
        (
            WorkerOp::ResetRedeem,
            "POST /api/organizations/aaaaaaaa-1111-2222-3333-444444444444/reset_rate_limits",
        ),
    ] {
        let (out, wire) = tokio::join!(
            fx.executor.run_read_only(&fx.target, op, &call),
            fx.reply(401, "{}")
        );
        assert_eq!(out["ok"], false);
        assert_eq!(out["status"], 401);
        let reset = matches!(op, WorkerOp::ResetRedeem | WorkerOp::ResetStatus);
        let ua = if reset {
            "claude-cli/2.1.354 (external, cli)"
        } else {
            "fixture-cli"
        };
        let mut expected =
            format!("{line} HTTP/1.1\r\nHost: api.anthropic.com\r\nUser-Agent: {ua}\r\n");
        let mut payload = "";
        if op == WorkerOp::ResetRedeem {
            payload = r#"{"grant_id":"grant_1","program":"cedar_ember","request_id":"A-2"}"#;
            expected.push_str(&format!("Content-Length: {}\r\n", payload.len()));
        }
        let oauth_read = matches!(
            op,
            WorkerOp::Usage | WorkerOp::Profile | WorkerOp::ResetStatus
        );
        if oauth_read {
            expected.push_str(
                "Accept: application/json, text/plain, */*\r\nAnthropic-Beta: oauth-2025-04-20\r\nAuthorization: Bearer fixture-access\r\n",
            );
        } else {
            expected.push_str(
                "Accept: application/json\r\nAnthropic-Beta: oauth-2025-04-20\r\nAnthropic-Version: 2023-06-01\r\nAuthorization: Bearer fixture-access\r\n",
            );
        }
        if !payload.is_empty() {
            expected.push_str("Content-Type: application/json\r\n");
        }
        if reset {
            expected.push_str("X-App: cli\r\n");
        }
        expected.push_str("Accept-Encoding: gzip, compress, deflate, br\r\n\r\n");
        expected.push_str(payload);
        assert_eq!(wire, expected);
    }
    assert_eq!(fs::read(&fx.file).unwrap(), original);
    assert!(!journal::journal_path(&fx.file).exists());
}

#[tokio::test]
async fn validation_blocks_bad_grants_missing_credentials_and_bad_proxies_before_network() {
    let mut fx = Fixture::new().await;
    for (key, value) in [
        ("grant_id", "UPPER"),
        ("request_id", "bad/url"),
        ("organization_uuid", "00000000-0000-0000-0000-000000000000"),
    ] {
        let mut input = json!({"organization_uuid":"aaaaaaaa-1111-2222-3333-444444444444","grant_id":"ok","request_id":"Test"});
        input[key] = json!(value);
        let call = WorkerCall {
            body: Some(input),
            ..Default::default()
        };
        let r = fx
            .executor
            .run_read_only(&fx.target, WorkerOp::ResetRedeem, &call)
            .await;
        assert_eq!(r["body"]["error"]["code"], "invalid_arguments");
    }
    assert!(WorkerOp::parse("not-an-operation").is_none());
    assert!(WorkerOp::parse("guard-probe").is_none());
    for url in [
        "",
        " ",
        "socks5://invalid:0",
        "socks5h://invalid:65536",
        "https://invalid:88",
    ] {
        fx.target.egress = EgressView::Bound(url.into());
        assert!(Client::new(&fx.executor, &fx.target).is_err());
    }
    fx.target.egress = EgressView::Unbound;
    assert_eq!(
        fx.refresh().await["body"]["error"]["code"],
        "proxy_required"
    );
    fx.target.egress = EgressView::Explicit(String::new());
    fs::remove_file(&fx.file).unwrap();
    assert_eq!(
        fx.refresh().await["body"]["error"]["code"],
        "credential_required"
    );
    fx.assert_idle().await;
}

#[tokio::test]
async fn api_key_bearer_gzip_safe_headers_utf8_limit_and_no_redirect() {
    let fx = Fixture::new().await;
    let call = WorkerCall::default();
    let query = || {
        fx.executor
            .run_read_only(&fx.target, WorkerOp::Usage, &call)
    };
    fx.write(json!({"anthropicApiKey":{"api_key":"fixture-key"}}));
    let server = async {
        let (mut socket, req) = fx.accept().await;
        assert!(req.contains("X-Api-Key: fixture-key\r\n") && !req.contains("Authorization:"));
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(br#"{"used":1}"#).unwrap();
        respond(&mut socket,200,"Content-Encoding: gzip\r\nSet-Cookie: hidden\r\nAuthorization: hidden\r\nX-Api-Key: hidden\r\nX-Test: a\r\nX-Test: b\r\n",&gzip.finish().unwrap()).await;
    };
    let (out, ()) = tokio::join!(query(), server);
    assert_eq!(out["body"]["used"], 1);
    assert_eq!(out["headers"], json!({"x-test":"a, b"}));
    fx.write(json!({"auth_scheme":"bearer","anthropicApiKey":{"apiKey":"fixture-key"}}));
    let (out, req) = tokio::join!(query(), fx.reply(302, "{}"));
    assert!(!req.contains("X-Api-Key:") && req.contains("Authorization: Bearer fixture-key\r\n"));
    assert_eq!(out["status"], 302);
    let text = format!("{}界", "x".repeat(299));
    let (out, _) = tokio::join!(query(), fx.reply(200, &text));
    assert_eq!(out["body"]["error"]["code"], "non_json");
    assert_eq!(out["body"]["error"]["message"], "x".repeat(299));
    let server = async {
        let (mut socket, _) = fx.accept().await;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&vec![b'x'; (4 << 20) + 1]).unwrap();
        respond(
            &mut socket,
            200,
            "Content-Encoding: gzip\r\n",
            &gzip.finish().unwrap(),
        )
        .await;
    };
    let (out, ()) = tokio::join!(query(), server);
    assert_eq!(out["status"], 200);
    assert_eq!(out["body"]["error"]["code"], "upstream_transport_error");
}

#[tokio::test]
async fn authenticated_socks_sends_domain_http1_alpn_and_retries_only_before_submission() {
    let mut fx = Fixture::new().await;
    fx.executor.test_addr = None;
    fx.target.egress = EgressView::Bound(format!(
        "socks5h://{}:{}@{}",
        "node",
        "fixture",
        fx.listener.local_addr().unwrap()
    ));
    let proxy = async {
        for _ in 0..3 {
            let (mut socket, _) = timeout(Duration::from_secs(3), fx.listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 5);
            let mut methods = vec![0; socket.read_u8().await.unwrap() as usize];
            socket.read_exact(&mut methods).await.unwrap();
            assert!(methods.contains(&2));
            socket.write_all(&[5, 2]).await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 1);
            for len in [4, 7] {
                assert_eq!(socket.read_u8().await.unwrap(), len);
                socket.read_exact(&mut vec![0; len as usize]).await.unwrap();
            }
            socket.write_all(&[1, 0]).await.unwrap();
            assert_eq!(socket.read_u32().await.unwrap(), 0x05010003);
            let mut host = vec![0; socket.read_u8().await.unwrap() as usize];
            socket.read_exact(&mut host).await.unwrap();
            assert_eq!(host, b"platform.claude.com");
            assert_eq!(socket.read_u16().await.unwrap(), 443);
            socket
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 22);
            socket.read_u16().await.unwrap();
            let mut hello = vec![0; socket.read_u16().await.unwrap() as usize];
            socket.read_exact(&mut hello).await.unwrap();
            assert!(
                hello
                    .windows(15)
                    .any(|s| s == b"\x00\x10\x00\x0b\x00\x09\x08http/1.1")
            );
        }
    };
    let (out, ()) = tokio::join!(fx.refresh(), proxy);
    assert_eq!(out["body"]["error"]["code"], "upstream_transport_error");
    assert!(!journal::journal_path(&fx.file).exists());
    fx.executor.test_addr = Some(fx.listener.local_addr().unwrap());
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
    fx.target.egress = EgressView::Bound(format!("http://{}", unused.local_addr().unwrap()));
    drop(unused);
    let r = fx
        .executor
        .run_read_only(&fx.target, WorkerOp::Usage, &WorkerCall::default())
        .await;
    assert_eq!(r["body"]["error"]["code"], "proxy_required");
    fx.assert_idle().await;
}

#[derive(Default)]
struct Published(parking_lot::Mutex<Vec<Value>>);

#[async_trait::async_trait]
impl RefreshPublisher for Published {
    fn publish_subscription(&self, _: &str, profile: &Value) {
        self.0.lock().push(profile.clone());
    }
    async fn after_refresh(&self, _: &str, _: &Path, _: bool) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn cancelled_leader_finishes_once_and_follower_uses_rotation_then_forced_refresh_runs() {
    let fx = Fixture::new().await;
    let mut executor = WorkerExecutor::new(&fx.root);
    executor.test_addr = fx.executor.test_addr;
    let published = Arc::new(Published::default());
    executor.publisher = published.clone();
    let coordinator = Arc::new(RefreshCoordinator::new(&fx.root, Arc::new(executor)));
    let start = |force| {
        let c = coordinator.clone();
        let s = fx.target.clone();
        tokio::spawn(async move {
            c.ensure(
                &s,
                &EnsureOptions {
                    force,
                    ..Default::default()
                },
            )
            .await
        })
    };
    let leader = start(false);
    let (mut stream, _) = fx.accept().await;
    let follower = start(false);
    leader.abort();
    respond(
        &mut stream,
        200,
        "",
        br#"{"access_token":"fixture-new","refresh_token":"fixture-next"}"#,
    )
    .await;
    assert!(fx.reply(200,r#"{"account":{"uuid":"a"},"organization":{"uuid":"o","organization_type":"claude_team","seat_tier":"team_premium"}}"#).await.starts_with("GET /api/oauth/profile "));
    assert!(follower.await.unwrap().ok());
    assert_eq!(coordinator.spawned_refreshes(), 1);
    assert_eq!(Credential::load(&fx.file).unwrap().access, "fixture-new");
    let cached = start(false);
    let forced = start(true);
    assert!(
        fx.reply(200, r#"{"access_token":"fixture-last"}"#)
            .await
            .starts_with("POST /v1/oauth/token ")
    );
    assert!(
        fx.reply(503, "{}")
            .await
            .starts_with("GET /api/oauth/profile ")
    );
    assert!(cached.await.unwrap().ok());
    assert!(forced.await.unwrap().ok());
    assert_eq!(coordinator.spawned_refreshes(), 2);
    let profiles = published.0.lock();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0]["subscription_type"], "team");
}

#[derive(Default)]
struct Events(parking_lot::Mutex<Vec<AttemptEvent>>);

#[async_trait::async_trait]
impl AttemptTelemetry for Events {
    async fn post(&self, _: &str, event: &AttemptEvent) -> bool {
        self.0.lock().push(event.clone());
        true
    }
}

#[tokio::test]
async fn retryable_statuses_share_one_attempt_and_revocation_is_terminal() {
    let mut fx = Fixture::new().await;
    let events = Arc::new(Events::default());
    fx.executor.telemetry = events.clone();
    let server = async {
        for status in [429, 503] {
            fx.reply(status, "{}").await;
        }
        fx.reply(403, r#"{"error":"invalid_refresh_token"}"#).await;
    };
    let (out, ()) = tokio::join!(fx.refresh(), server);
    assert_eq!(out["body"]["grant_rejected"], true);
    assert_eq!(out["status"], 403);
    assert!(!journal::journal_path(&fx.file).exists());
    let recorded = events.0.lock();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].phase, "start");
    assert_eq!(recorded[0].attempt_id, recorded[1].attempt_id);
    assert_eq!(recorded[1].phase, "failure");
    assert_eq!(
        recorded[1].error_code.as_deref(),
        Some("invalid_refresh_token")
    );
}

#[tokio::test]
async fn failed_commit_keeps_attempt_and_newer_generation_wins_over_rejection() {
    let fx = Fixture::new().await;
    let server = async {
        let (mut stream, _) = fx.accept().await;
        fx.write(json!({"access_token":"other", "refresh_token":"other-next",
            "expires_at":js::now_ms()+3600000,"kin_generation":77}));
        respond(&mut stream, 400, "", br#"{"error":"invalid_grant"}"#).await;
    };
    let (out, ()) = tokio::join!(fx.refresh(), server);
    assert_eq!(out["body"]["refreshed"], false);
    assert_eq!(out["ok"], true);
    let server = async {
        let (mut stream, _) = fx.accept().await;
        fs::remove_file(&fx.file).unwrap();
        fs::create_dir(&fx.file).unwrap();
        respond(&mut stream, 200, "", br#"{"access_token":"rotated"}"#).await;
    };
    let (out, ()) = tokio::join!(fx.refresh(), server);
    assert_eq!(out["body"]["error"]["code"], "refresh_outcome_unknown");
    assert!(
        journal::journal_state(&fx.file, "other-next")
            .unwrap()
            .blocks_refresh()
    );
}

#[tokio::test]
async fn stale_cli_2_1_348_upgrades_and_brotli_response_decompresses() {
    assert_eq!(
        normalize_panel_cli_version(Some(&json!("2.1.348"))),
        CURRENT_OAUTH_CLI_VERSION
    );
    assert_eq!(
        normalize_panel_oauth_user_agent(Some(&json!("claude-cli/2.1.348 (external, cli)"))),
        format!("claude-cli/{CURRENT_OAUTH_CLI_VERSION} (external, cli)")
    );
    let fx = Fixture::new().await;
    let server = async {
        let (mut socket, req) = fx.accept().await;
        assert!(req.contains("Accept-Encoding: gzip, compress, deflate, br\r\n"));
        assert!(!req.contains("Anthropic-Version:"));
        let mut compressed = Vec::new();
        {
            let mut enc = brotli::CompressorWriter::new(&mut compressed, 4096, 4, 22);
            enc.write_all(br#"{"account":{"uuid":"acct-br"}}"#).unwrap();
        }
        respond(&mut socket, 200, "Content-Encoding: br\r\n", &compressed).await;
    };
    let call = WorkerCall::default();
    let (out, ()) = tokio::join!(
        fx.executor
            .run_read_only(&fx.target, WorkerOp::Profile, &call),
        server
    );
    assert_eq!(out["ok"], true);
    assert_eq!(out["body"]["account"]["uuid"], "acct-br");
}

#[tokio::test]
async fn duplicate_refresh_token_across_slots_refuses_before_network_and_marks_dual_write_on_reject()
 {
    let fx = Fixture::new().await;
    let home2 = fx.root.join("vm-2/cli-home");
    let file2 = credfile::slot_worker_credential_path(&home2);
    fs::create_dir_all(file2.parent().unwrap()).unwrap();
    fs::write(
        &file2,
        json!({"source":"sub2api-account-export","claudeAiOauth":{"accessToken":"fixture-access","refreshToken":"fixture-refresh"}})
            .to_string(),
    )
    .unwrap();
    let slot2 = SlotRef {
        vm_id: "vm-2".into(),
        home_dir: home2,
        egress: EgressView::Local(Ok(String::new())),
    };
    let mut executor = WorkerExecutor::new(&fx.root);
    executor.test_addr = fx.executor.test_addr;
    let coord = RefreshCoordinator::new(&fx.root, Arc::new(executor));

    // Seed vm-1 ownership via import, then attempt vm-2 refresh with the exact same RT.
    coord
        .import_credential(
            &fx.target,
            &json!({"type":"oauth","access_token":"fixture-access","refresh_token":"fixture-refresh"}),
            &Default::default(),
        )
        .await
        .unwrap();
    let dup = coord
        .ensure(
            &slot2,
            &EnsureOptions {
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert!(!dup.ok());
    assert_eq!(dup.mapped["error"]["code"], "oauth_duplicate_refresh_token");
    assert_eq!(dup.mapped["conflict_slot_id"], "vm-1");
    assert_eq!(
        crate::revocation::classify_credential_refresh(&dup.mapped),
        "retryable"
    );
    fx.assert_idle().await;

    // Now test grant_rejected from external export source surfaces upstream_error + dual-write alert.
    let force_opts = EnsureOptions {
        force: true,
        ..Default::default()
    };
    let (rejected, _) = tokio::join!(
        coord.ensure(&fx.target, &force_opts),
        fx.reply(400, r#"{"error":"invalid_grant"}"#)
    );
    assert_eq!(rejected.mapped["grant_rejected"], true);
    assert_eq!(rejected.mapped["upstream_error"], "invalid_grant");
    let mut vm = json!({
        "id": "vm-1",
        "status": "running",
        "claude": { "source": "sub2api-account-export" }
    });
    let mark = crate::revocation::mark_vm_refresh_error(
        &mut vm,
        "vm-1",
        &rejected.mapped,
        &Default::default(),
        js::now_ms(),
    );
    assert!(mark.fatal);
    assert_eq!(
        vm["unschedulable"]["detail"]["upstream_error"],
        "invalid_grant"
    );
    assert_eq!(
        vm["unschedulable"]["detail"]["credential_source"],
        "sub2api-account-export"
    );
    assert_eq!(
        vm["unschedulable"]["detail"]["external_dual_refresh_suspected"],
        true
    );

    // Once vm-1's credential file is removed (slot deleted/migrated), vm-2 must reclaim ownership
    // cleanly on disk revalidation without getting stuck on a stale in-memory owner entry.
    fs::remove_file(&fx.file).unwrap();
    let (reclaimed, _) = tokio::join!(
        coord.ensure(&slot2, &force_opts),
        fx.reply(
            200,
            r#"{"access_token":"vm2-new-access","refresh_token":"vm2-new-refresh"}"#
        )
    );
    assert!(
        reclaimed.ok(),
        "vm-2 must succeed after vm-1 is deleted/migrated: {:?}",
        reclaimed.mapped
    );
}

#[tokio::test]
async fn usage_probe_routes_profile_via_crag_kernel_with_fallback() {
    use crate::usage_probe::{ProbeExec, UsagePorts, call_profile_get};
    struct MockPorts {
        kernel_status: u16,
    }
    #[async_trait::async_trait]
    impl UsagePorts for MockPorts {
        fn crag_usage_kernel(&self, _exec: &ProbeExec) -> bool {
            true
        }
        async fn kernel_usage_get(&self, _exec: &ProbeExec, _timeout_ms: u64) -> Value {
            json!({ "ok": true, "status": 200, "body": {}, "headers": {}, "via": "go-worker" })
        }
        async fn kernel_profile_get(&self, _exec: &ProbeExec, _timeout_ms: u64) -> Option<Value> {
            Some(json!({
                "ok": self.kernel_status == 200,
                "status": self.kernel_status,
                "body": { "account": { "uuid": "from-kernel" } },
                "headers": {},
                "via": "go-worker",
            }))
        }
        async fn slot_oauth(&self, _exec: &ProbeExec, _op: &str, _timeout_ms: u64) -> Value {
            json!({ "ok": true, "status": 200, "body": { "account": { "uuid": "from-fallback" } }, "headers": {}, "via": "panel-worker" })
        }
        fn fable_hop_available(&self, _exec: &ProbeExec) -> bool {
            false
        }
        async fn fable_hop(
            &self,
            _exec: &ProbeExec,
            _body: &Value,
            _identity: Option<&Value>,
            _timeout_ms: u64,
        ) -> Value {
            json!({})
        }
    }
    let exec = ProbeExec {
        vm_id: "vm-1".into(),
        home_dir: PathBuf::from("/tmp/vm-1/cli-home"),
        vm: json!({ "id": "vm-1" }),
    };
    let via_kernel = call_profile_get(&MockPorts { kernel_status: 200 }, &exec, 5000).await;
    assert_eq!(via_kernel["via"], "crag-kernel");
    assert_eq!(via_kernel["body"]["account"]["uuid"], "from-kernel");
    let via_fallback = call_profile_get(&MockPorts { kernel_status: 404 }, &exec, 5000).await;
    assert_eq!(via_fallback["via"], "panel-worker");
    assert_eq!(via_fallback["body"]["account"]["uuid"], "from-fallback");
}

/// Reset-card redeems of one slot against the fixture's upstream.
struct ResetRig {
    fx: Fixture,
    vm_id: String,
    org: String,
    /// The exit the redeem call finds instead of the slot's own.
    redeem_exit: parking_lot::Mutex<Option<EgressView>>,
}

#[async_trait::async_trait]
impl ResetTransport for ResetRig {
    async fn call(&self, _: &str, op: &str, body: Option<&Value>, ms: u64) -> Result<Value, ()> {
        let op = WorkerOp::parse(op).ok_or(())?;
        let mut target = self.fx.target.clone();
        if op == WorkerOp::ResetRedeem
            && let Some(exit) = self.redeem_exit.lock().clone()
        {
            target.egress = exit;
        }
        let call = WorkerCall {
            body: body.cloned(),
            timeout_ms: Some(ms),
            ..Default::default()
        };
        Ok(self.fx.executor.run_read_only(&target, op, &call).await)
    }
}

impl ResetHost for ResetRig {
    fn vm(&self, id: &str) -> Option<Value> {
        Some(json!({"id": id, "claude": {"scopes": ["user:profile"]}}))
    }
    fn persist_credits(&self, _: &str, _: &Value) {}
    fn state_path(&self) -> PathBuf {
        self.fx.root.join("claude-reset-state.json")
    }
    fn now_ms(&self) -> i64 {
        js::now_ms()
    }
}

impl ResetRig {
    /// The redeem leases are process-wide: every rig has its own slot and organization.
    async fn new() -> Self {
        Self {
            fx: Fixture::new().await,
            vm_id: format!("vm-{}", uuid::Uuid::new_v4()),
            org: uuid::Uuid::new_v4().to_string(),
            redeem_exit: parking_lot::Mutex::new(None),
        }
    }

    async fn redeem(&self, key: &str) -> Value {
        redeem_reset_credit(self, self, &self.vm_id, Some(key), &Value::Null, &|_| {}).await
    }

    async fn reply_profile(&self) {
        let body = json!({"organization": {"uuid": self.org}}).to_string();
        let request = self.fx.reply(200, &body).await;
        assert!(request.starts_with("GET /api/oauth/profile "), "{request}");
    }

    async fn reply_status(&self) {
        let body = json!({"cedar_ember": {
            "eligible": true, "at_limit": true, "next_grant_id": "grant_1",
            "grants": [{"id": "grant_1", "clears": ["five_hour"], "resets_left": 1, "usable_now": true}],
        }});
        let request = self.fx.reply(200, &body.to_string()).await;
        assert!(request.contains("cedar_ember=1"), "{request}");
    }

    fn fences(&self) -> Value {
        let state = fs::read(self.state_path()).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["fences"].clone()
    }
}

/// The exit goes away between the queries and the redeem: nothing was sent, so nothing is locked.
#[tokio::test]
async fn redeem_without_an_exit_can_be_retried_at_once() {
    let rig = ResetRig::new().await;
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refusing = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    let queries = || async {
        rig.reply_profile().await;
        rig.reply_status().await;
    };
    let blocked = EgressView::Blocked("ipv6_disabled".into());
    for (key, exit) in [
        ("key-1", blocked.clone()),
        ("key-2", EgressView::Bound(refusing)),
    ] {
        *rig.redeem_exit.lock() = Some(exit);
        let (out, ()) = tokio::join!(rig.redeem(key), queries());
        assert_eq!(
            out["error"], "CLAUDE_RESET_PROXY_UNAVAILABLE",
            "{key}: {out}"
        );
        assert_eq!(out["status"], 503, "{key}: {out}");
        assert_eq!(rig.fences(), json!({}), "{key}");
    }

    *rig.redeem_exit.lock() = None;
    let upstream = async {
        queries().await;
        let request = rig.fx.reply(200, r#"{"result":"reset"}"#).await;
        assert!(request.starts_with("POST "), "{request}");
        rig.reply_status().await;
    };
    let (out, ()) = tokio::join!(rig.redeem("key-1"), upstream);
    assert_eq!(out["outcome"], "reset", "{out}");
    assert_eq!(out["replayed"], false, "{out}");

    // The fence of the earlier redeem comes back, not an empty place.
    let before = rig.fences();
    *rig.redeem_exit.lock() = Some(blocked);
    let (out, ()) = tokio::join!(rig.redeem("key-3"), queries());
    assert_eq!(out["error"], "CLAUDE_RESET_PROXY_UNAVAILABLE", "{out}");
    assert_eq!(rig.fences(), before);
    rig.fx.assert_idle().await;
}

/// A redeem that went out may have used the card: no second one, whatever the answer looked like.
#[tokio::test]
async fn redeem_with_a_lost_answer_stays_fenced() {
    for answer in [None, Some(r#"{"error":{"code":"proxy_required"}}"#)] {
        let rig = ResetRig::new().await;
        let upstream = async {
            rig.reply_profile().await;
            rig.reply_status().await;
            let (mut socket, request) = rig.fx.accept().await;
            assert!(request.starts_with("POST "), "{request}");
            if let Some(body) = answer {
                respond(&mut socket, 502, "", body.as_bytes()).await;
            }
        };
        let (out, ()) = tokio::join!(rig.redeem("key-1"), upstream);
        assert_eq!(out["outcome"], "unknown", "{answer:?}: {out}");

        let (out, ()) = tokio::join!(rig.redeem("key-2"), rig.reply_profile());
        assert_eq!(out["error"], "CLAUDE_RESET_UNRESOLVED", "{answer:?}: {out}");
        rig.fx.assert_idle().await;
    }
}
