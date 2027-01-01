use super::*;

#[test]
fn inject_identity_pins_registered_installation_id_over_synthesized() {
    use gateway_platform::codex_oauth::CodexKernelOptions;
    let registered = "9c2aff04-451e-4a76-b550-4da28744764a";
    let identity = ResolvedCodexSlotIdentity {
        device_id: Some(registered.to_owned()),
        client_environment: None,
        telemetry_runtime: None,
    };
    let mut envelope = sample_codex_envelope();
    envelope.options = Some(CodexKernelOptions {
        installation_id: Some("00000000-0000-4000-8000-000000000001".to_owned()),
        ..Default::default()
    });
    inject_codex_identity_options(&mut envelope, &identity);
    assert_eq!(
        envelope
            .options
            .as_ref()
            .unwrap()
            .installation_id
            .as_deref(),
        Some(registered)
    );

    let unknown = ResolvedCodexSlotIdentity {
        device_id: None,
        client_environment: None,
        telemetry_runtime: None,
    };
    let mut envelope = sample_codex_envelope();
    envelope.options = Some(CodexKernelOptions {
        installation_id: Some("caller-id".to_owned()),
        ..Default::default()
    });
    inject_codex_identity_options(&mut envelope, &unknown);
    assert_eq!(
        envelope
            .options
            .as_ref()
            .unwrap()
            .installation_id
            .as_deref(),
        Some("caller-id")
    );
}
use crate::cluster_direct::ClusterDirectLinkConfig;
use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
use compact_str::CompactString;
use gateway_platform::codex_oauth::{CodexKernelAccount, CodexKernelSession, CodexOAuthPayload};
use gateway_store::{RoutingSnapshot, StoreError};
use http::Response;
use hyper::server::conn::http1 as srv_http1;
use hyper::service::service_fn;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};

struct DummyFleet;
impl FleetSnapshotStore for DummyFleet {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        Arc::new(RoutingSnapshot::default())
    }
    fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        None
    }
    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        vec![]
    }
    fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
        None
    }
    fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
        Ok(Arc::from("codex-slot-tok"))
    }
}

fn sample_codex_envelope() -> CodexKernelEnvelope {
    CodexKernelEnvelope {
        body: CodexOAuthPayload {
            model: "gpt-5.3-codex".to_owned(),
            instructions: None,
            input: vec![
                serde_json::json!({"role":"user","content":[{"type":"input_text","text":"hi"}]}),
            ],
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning: None,
            text: None,
            service_tier: None,
            prompt_cache_key: None,
            include: vec![],
            client_metadata: None,
            store: false,
            stream: true,
            raw_passthrough: None,
        },
        headers: BTreeMap::new(),
        stream: true,
        session: CodexKernelSession::default(),
        request_id: None,
        account: Some(CodexKernelAccount {
            account_ref: "acct-1".to_owned(),
            env_generation: 1,
            binding_generation: None,
        }),
        options: None,
    }
}

#[tokio::test]
async fn codex_uds_continuation_rechecks_dedicated_workspace_after_dial() {
    assert_dedicated_workspace_swap_blocked(false).await;
}

#[tokio::test]
async fn codex_uds_continuation_blocks_remote_only_workspace_swap_with_stale_fleet() {
    assert_dedicated_workspace_swap_blocked(true).await;
}

async fn assert_dedicated_workspace_swap_blocked(remote_only: bool) {
    use gateway_store::{RuntimeViewConfig, RuntimeViewStore};
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let slot = root.join("vms/remote");
    std::fs::create_dir_all(&slot).unwrap();
    let write_workspace = move |workspace: &str| {
        if !remote_only {
            std::fs::write(
                slot.join("codex-credentials.json"),
                serde_json::json!({"accounts":[{"access_token":"test","chatgpt_account_id":workspace}]}).to_string(),
            ).unwrap();
        }
        std::fs::write(
            slot.with_extension("json"),
            serde_json::json!({"id":"remote","codex":{"chatgpt_account_id":workspace}}).to_string(),
        )
        .unwrap();
    };
    write_workspace("W1");
    let fleet = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: root.clone(),
            routing_file: root.join("routing.json"),
            enable_watcher: false,
            mtime_fallback_interval: Duration::ZERO,
        },
        None,
        None,
    )
    .unwrap();
    let vm = fleet.get_vm("remote").unwrap();
    let owner = CodexResponseOwner {
        node_key: vm.node_key.clone(),
        account_id: Some("W1".into()),
        kernel_account: None,
    };
    let (cert, key, pin) = make_mock_gate_tls_identity(8001);
    let acceptor = build_mock_gate_acceptor(cert, key);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dialer = Arc::new(ClusterDirectDialer::new());
    dialer.upsert_link(ClusterDirectLinkConfig {
        node_id: "node-1".into(),
        address: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
        token: "c".repeat(64),
        cert_sha256: pin,
    });
    dialer.register_vm_node("remote", "node-1");
    let client = CodexUdsClient::new(
        root.clone(),
        fleet.clone(),
        Arc::new(ApiDirectClient::default()),
    )
    .with_direct_dialer(dialer);
    let gate = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = BufReader::new(acceptor.accept(tcp).await.unwrap());
        let mut line = String::new();
        tls.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("KSG1 "));
        let active_workspace = "W2";
        if !remote_only {
            write_workspace(active_workspace);
            fleet.refresh_files_now();
        }
        assert_eq!(
            fleet.get_vm("remote").unwrap().account_id.as_deref(),
            Some(if remote_only { "W1" } else { "W2" })
        );
        tls.write_all(b"OK\n").await.unwrap();
        if line.ends_with(" codex-continuation\n") {
            tls.write_all(&Sha256::digest(active_workspace))
                .await
                .unwrap();
        }
        tls.flush().await.unwrap();
        tls.read(&mut [0]).await
    });
    let mut envelope = sample_codex_envelope();
    envelope.account = None;
    let timeout = Duration::from_secs(3);
    let result = client
        .dispatch_responses_in_place(
            &vm,
            &mut envelope,
            Some(&owner),
            None,
            false,
            timeout,
            timeout,
            None,
            &mut None,
        )
        .await;
    let read = tokio::time::timeout(timeout, gate).await.unwrap().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(read, Ok(0))
            || read
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof),
        "unexpected bytes sent to W2: {read:?}"
    );
    assert!(matches!(
        result,
        Err(GatewayError::Blocked {
            http_status: 400,
            ..
        })
    ));
}

#[tokio::test]
async fn codex_uds_routes_remote_slot_via_tls13_gate_and_local_slot_via_uds() {
    let (cert, key, pin) = make_mock_gate_tls_identity(8001);
    let acceptor = build_mock_gate_acceptor(cert, key);
    let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gate_addr = tcp_listener.local_addr().unwrap();
    let gate_hits = Arc::new(AtomicUsize::new(0));
    let uds_hits = Arc::new(AtomicUsize::new(0));

    let gate_tok = "c".repeat(64);
    let srv_gate_tok = gate_tok.clone();
    let srv_gate_hits = Arc::clone(&gate_hits);
    let gate_task = tokio::spawn(async move {
        while let Ok((tcp, _)) = tcp_listener.accept().await {
            let acc = acceptor.clone();
            let tok = srv_gate_tok.clone();
            let hits = Arc::clone(&srv_gate_hits);
            tokio::spawn(async move {
                let Ok(mut tls) = acc.accept(tcp).await else {
                    return;
                };
                let mut line = Vec::new();
                let mut b = [0u8; 1];
                while tls.read(&mut b).await.unwrap_or(0) == 1 {
                    line.push(b[0]);
                    if b[0] == b'\n' {
                        break;
                    }
                }
                let parts: Vec<&str> = std::str::from_utf8(&line)
                    .unwrap_or("")
                    .split_whitespace()
                    .collect();
                if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != tok {
                    let _ = tls.write_all(b"ERR auth\n").await;
                    return;
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let _ = tls.write_all(b"OK\n").await;
                let _ = tls.flush().await;
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-codex-via", "gate")
                            .body(Full::new(Bytes::from_static(
                                b"event: response.completed\ndata: {}\n\n",
                            )))
                            .unwrap(),
                    )
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });
        }
    });

    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let mut local_sock = std::env::temp_dir().join(format!("cu-{short_id}.s"));
    if local_sock.as_os_str().len() >= 100 {
        local_sock = PathBuf::from("/tmp").join(format!("cu-{short_id}.s"));
    }
    let _ = std::fs::remove_file(&local_sock);
    let uds_listener = UnixListener::bind(&local_sock).unwrap();
    let srv_uds_hits = Arc::clone(&uds_hits);
    let uds_task = tokio::spawn(async move {
        while let Ok((stream, _)) = uds_listener.accept().await {
            let hits = Arc::clone(&srv_uds_hits);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("x-codex-via", "uds")
                            .body(Full::new(Bytes::from_static(
                                b"event: response.completed\ndata: {}\n\n",
                            )))
                            .unwrap(),
                    )
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let dialer = Arc::new(ClusterDirectDialer::new());
    dialer.upsert_link(ClusterDirectLinkConfig {
        node_id: CompactString::const_new("node-codex-1"),
        address: gate_addr.ip().to_string(),
        port: gate_addr.port(),
        token: gate_tok,
        cert_sha256: pin,
    });
    dialer.register_vm_node("codex-remote-1", "node-codex-1");

    let client = CodexUdsClient::new(
        std::env::temp_dir(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    )
    .with_direct_dialer(dialer);

    let env = sample_codex_envelope();

    let remote_vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("codex-remote-1"),
        node_key: CompactString::const_new("codex_vm:codex-remote-1"),
        kernel_socket: Some(local_sock.clone()),
        ..Default::default()
    };
    let mut resp_remote = client
        .dispatch_responses(
            &remote_vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(resp_remote.headers.get("x-codex-via").unwrap(), "gate");
    let _ = resp_remote.body.collect_bounded(4096).await.unwrap();
    assert_eq!(gate_hits.load(Ordering::SeqCst), 1);
    assert_eq!(uds_hits.load(Ordering::SeqCst), 0);

    let local_vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("codex-local-1"),
        node_key: CompactString::const_new("codex_vm:codex-local-1"),
        kernel_socket: Some(local_sock.clone()),
        ..Default::default()
    };
    let mut resp_local = client
        .dispatch_responses(
            &local_vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(resp_local.headers.get("x-codex-via").unwrap(), "uds");
    let _ = resp_local.body.collect_bounded(4096).await.unwrap();
    assert_eq!(uds_hits.load(Ordering::SeqCst), 1);

    gate_task.abort();
    uds_task.abort();
    let _ = std::fs::remove_file(&local_sock);
}

#[tokio::test(flavor = "current_thread")]
async fn checkout_or_dial_drops_dashmap_guard_before_awaiting_sender_ready() {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let mut sock_path = std::env::temp_dir().join(format!("cl-{short_id}.s"));
    if sock_path.as_os_str().len() >= 100 {
        sock_path = PathBuf::from("/tmp").join(format!("cl-{short_id}.s"));
    }
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (body_release_tx, body_release_rx) = tokio::sync::oneshot::channel::<()>();
    let srv_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let rx_slot = std::sync::Mutex::new(Some(body_release_rx));
        let svc = service_fn(move |_req: Request<Incoming>| {
            let maybe_rx = rx_slot.lock().unwrap().take();
            async move {
                let stream = futures_util::stream::once(async move {
                    if let Some(rx) = maybe_rx {
                        let _ = rx.await;
                    }
                    Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(
                        b"event: response.completed\ndata: {}\n\n",
                    )))
                });
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(http_body_util::StreamBody::new(stream))
                        .unwrap(),
                )
            }
        });
        let _ = srv_http1::Builder::new()
            .serve_connection(TokioIo::new(stream), svc)
            .await;
    });

    let client = Arc::new(CodexUdsClient::new(
        std::env::temp_dir(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    ));

    let raw_stream = UnixStream::connect(&sock_path).await.unwrap();
    let (mut sender, conn) = http1::Builder::new()
        .handshake(TokioIo::new(raw_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let first_req = Request::builder()
        .method(Method::POST)
        .uri("/internal/v1/codex/responses")
        .header(HOST, "localhost")
        .header(CONTENT_LENGTH, "2")
        .body(Full::new(Bytes::from_static(b"{}")))
        .unwrap();
    let first_resp = sender.send_request(first_req).await.unwrap();
    client.return_sender(&sock_path, sender);

    let client_checkout = Arc::clone(&client);
    let sock_checkout = sock_path.clone();
    let checkout_fut = async move {
        let mut checked_out = client_checkout
            .checkout_or_dial(&sock_checkout)
            .await
            .unwrap();
        assert!(checked_out.ready().await.is_ok());
    };

    let client_contend = Arc::clone(&client);
    let sock_contend = sock_path.clone();
    let contend_fut = async move {
        tokio::task::yield_now().await;
        assert!(client_contend.pool.get_mut(&sock_contend).is_some());
        let _ = body_release_tx.send(());
        let _ = first_resp.into_body().collect().await.unwrap();
    };

    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(checkout_fut, contend_fut);
    })
    .await
    .expect("pool access deadlocked while checkout_or_dial awaited sender.ready()");

    srv_task.abort();
    let _ = std::fs::remove_file(&sock_path);
}

#[tokio::test]
async fn bluegreen_shared_target_ignores_old_color_socket_in_vm_record() {
    let root = PathBuf::from("/tmp").join(format!("bg-{}", uuid::Uuid::new_v4().simple()));
    let dir = root.join("vms/run/bg-8789");
    std::fs::create_dir_all(&dir).unwrap();
    let old = root.join("vms/run/codex-shared-kernel.sock");
    let _listener = UnixListener::bind(&old).unwrap();
    let client = CodexUdsClient::new(
        root.clone(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    )
    .with_shared_run_dir(Some(dir.clone()));
    let vm = VmRuntimeRecord {
        kernel_socket: Some(old),
        ..Default::default()
    };
    let target = client.resolve_codex_target(&vm);
    assert!(target.is_shared);
    assert_eq!(target.socket_path, dir.join("codex-shared-kernel.sock"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn codex_uds_discovers_shared_abi2_daemon_and_injects_account_generation() {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let project_root = PathBuf::from("/tmp").join(format!("cxsh-{short_id}"));
    let run_dir = project_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let shared_sock = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&shared_sock);
    let shared_token = "shared-secret-tok-1234";
    std::fs::write(
        run_dir.join("codex-shared-kernel.json"),
        serde_json::json!({
            "socket_path": shared_sock.to_string_lossy(),
            "internal_token": shared_token,
            "max_accounts": 1024
        })
        .to_string(),
    )
    .unwrap();

    let accounts_hits = Arc::new(AtomicUsize::new(0));
    let post_hits = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&shared_sock).unwrap();
    let srv_accounts_hits = Arc::clone(&accounts_hits);
    let srv_post_hits = Arc::clone(&post_hits);
    let srv_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acc_hits = Arc::clone(&srv_accounts_hits);
            let p_hits = Arc::clone(&srv_post_hits);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let acc_hits = Arc::clone(&acc_hits);
                    let p_hits = Arc::clone(&p_hits);
                    async move {
                        let tok = req
                            .headers()
                            .get("x-kin-internal-token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if tok != shared_token {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .body(Full::new(Bytes::from_static(b"unauthorized")))
                                    .unwrap(),
                            );
                        }
                        if req.method() == Method::GET
                            && req.uri().path() == "/internal/v1/accounts"
                        {
                            acc_hits.fetch_add(1, Ordering::SeqCst);
                            let body = serde_json::json!({
                                "registry_state": "ready",
                                "accounts": [
                                    {"ref": "vm-codex-01", "env_generation": 3, "state": "ready"}
                                ]
                            })
                            .to_string();
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(body)))
                                .unwrap());
                        }
                        p_hits.fetch_add(1, Ordering::SeqCst);
                        let raw = req.into_body().collect().await.unwrap().to_bytes();
                        let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                        let acct_ref = parsed["account"]["ref"].as_str().unwrap_or("");
                        let env_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                        assert_eq!(acct_ref, "vm-codex-01");
                        assert_eq!(env_gen, 3);
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header("x-codex-via", "shared-abi2")
                            .body(Full::new(Bytes::from_static(
                                b"event: response.completed\ndata: {}\n\n",
                            )))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct EmptyTokenFleet;
    impl FleetSnapshotStore for EmptyTokenFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        project_root.clone(),
        Arc::new(EmptyTokenFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-codex-01"),
        node_key: CompactString::const_new("codex_vm:vm-codex-01"),
        kernel_socket: Some(project_root.join("vms/vm-codex-01/run/kernel.sock")),
        ..Default::default()
    };
    let mut env = sample_codex_envelope();
    env.account = None;

    let mut resp1 = client
        .dispatch_responses(
            &vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .expect("first shared dispatch should succeed");
    assert_eq!(resp1.status, StatusCode::OK);
    assert_eq!(resp1.headers.get("x-codex-via").unwrap(), "shared-abi2");
    let _ = resp1.body.collect_bounded(4096).await.unwrap();

    let mut resp2 = client
        .dispatch_responses(
            &vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .expect("second shared dispatch should succeed");
    assert_eq!(resp2.status, StatusCode::OK);
    let _ = resp2.body.collect_bounded(4096).await.unwrap();
    assert_eq!(accounts_hits.load(Ordering::SeqCst), 1);
    assert_eq!(post_hits.load(Ordering::SeqCst), 2);

    srv_task.abort();
    let _ = std::fs::remove_dir_all(&project_root);
}

#[tokio::test]
async fn codex_uds_retries_safe_409_generation_mismatch_only_when_upstream_sent_zero() {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let project_root = PathBuf::from("/tmp").join(format!("cx409-{short_id}"));
    let run_dir = project_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let shared_sock = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&shared_sock);
    std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-409\n").unwrap();
    let profile = project_root.join("data/computers/vm-01");
    std::fs::create_dir_all(&profile).unwrap();
    let profile_path = profile.join("computer-profile.json");
    const RESET_ID: &str = "ba1eb12a-357d-482b-8302-6446e5019d8a";

    let live_gen = Arc::new(AtomicUsize::new(1));
    let post_attempts = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&shared_sock).unwrap();
    let srv_gen = Arc::clone(&live_gen);
    let srv_posts = Arc::clone(&post_attempts);
    let srv_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let lg = Arc::clone(&srv_gen);
            let pa = Arc::clone(&srv_posts);
            let profile_path = profile_path.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let lg = Arc::clone(&lg);
                    let pa = Arc::clone(&pa);
                    let profile_path = profile_path.clone();
                    async move {
                        if req.method() == Method::GET
                            && req.uri().path() == "/internal/v1/accounts"
                        {
                            let g = lg.load(Ordering::SeqCst);
                            let binding = if g >= 8 { 8 } else { 7 };
                            let body = serde_json::json!({
                                "accounts": [{"ref": "vm-01", "env_generation": g, "binding_generation": binding}]
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        let attempt = pa.fetch_add(1, Ordering::SeqCst) + 1;
                        let raw = req.into_body().collect().await.unwrap().to_bytes();
                        let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                        let got_gen = parsed["account"]["env_generation"].as_u64().unwrap_or(0);
                        if attempt == 1 {
                            assert_eq!(got_gen, 1);
                            lg.store(2, Ordering::SeqCst);
                            return Ok(Response::builder()
                                .status(StatusCode::CONFLICT)
                                .header("x-kin-upstream-sent", "0")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                )))
                                .unwrap());
                        }
                        if attempt == 2 {
                            assert_eq!(got_gen, 2);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from_static(b"ok-after-refresh")))
                                .unwrap());
                        }
                        if attempt == 6 || attempt == 8 {
                            assert_eq!(got_gen, if attempt == 6 { 4 } else { 5 });
                            assert_eq!(parsed["options"]["installation_id"], RESET_ID);
                            return Ok(Response::builder()
                                .status(200)
                                .body(Full::new(Bytes::from_static(b"synced")))
                                .unwrap());
                        }
                        if attempt >= 4 {
                            if attempt == 5 {
                                std::fs::write(
                                    &profile_path,
                                    serde_json::json!({"device":{"installation_id":RESET_ID}})
                                        .to_string(),
                                )
                                .unwrap();
                                lg.store(4, Ordering::SeqCst);
                            }
                            return Ok(Response::builder()
                                .status(StatusCode::CONFLICT)
                                .header("x-kin-upstream-sent", "0")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":{"code":"account_generation_mismatch","message":"account vm-01: request installation_id differs from the registered account"}}"#,
                                )))
                                .unwrap());
                        }
                        lg.store(3, Ordering::SeqCst);
                        Ok(Response::builder()
                            .status(StatusCode::CONFLICT)
                            .header("x-kin-upstream-sent", "1")
                            .body(Full::new(Bytes::from_static(
                                br#"{"error":{"code":"account_generation_mismatch"}}"#,
                            )))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct FsFleet;
    impl FleetSnapshotStore for FsFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            Some(Arc::new(VmRuntimeRecord {
                vm_id: "vm-01".into(),
                node_key: "codex_vm:vm-01".into(),
                account_id: Some("demo".into()),
                ..Default::default()
            }))
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        project_root.clone(),
        Arc::new(FsFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-01"),
        node_key: CompactString::const_new("codex_vm:vm-01"),
        ..Default::default()
    };
    let mut env = sample_codex_envelope();
    env.account = None;

    let mut resp = client
        .dispatch_responses(
            &vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(
        resp.body.collect_bounded(1024).await.unwrap(),
        Bytes::from_static(b"ok-after-refresh")
    );
    assert_eq!(post_attempts.load(Ordering::SeqCst), 2);

    let mut resp_unsafe = client
        .dispatch_responses(
            &vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(resp_unsafe.status, StatusCode::CONFLICT);
    assert_eq!(post_attempts.load(Ordering::SeqCst), 3);
    let body_unsafe = resp_unsafe.body.collect_bounded(1024).await.unwrap();
    assert!(
        std::str::from_utf8(&body_unsafe)
            .unwrap()
            .contains("account_generation_mismatch")
    );

    let timeout = Duration::from_secs(3);
    struct Reset(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl CodexIdentitySync for Reset {
        async fn sync_identity(&self, vm_id: &str, generation: u64) -> Option<u64> {
            assert_eq!(vm_id, "vm-01");
            assert_eq!(self.0.load(Ordering::SeqCst) as u64, generation);
            if generation == 6 {
                return None;
            }
            self.0.fetch_add(1, Ordering::SeqCst);
            Some(generation + 1)
        }
    }
    client.set_identity_sync(Arc::new(Reset(live_gen.clone())));
    let owner = CodexResponseOwner {
        node_key: vm.node_key.clone(),
        account_id: Some("demo".into()),
        kernel_account: Some(CodexKernelAccount {
            account_ref: "vm-01".into(),
            env_generation: 3,
            binding_generation: Some(7),
        }),
    };
    let continuation = client
        .dispatch_responses_in_place(
            &vm,
            &mut env.clone(),
            Some(&owner),
            None,
            false,
            timeout,
            timeout,
            None,
            &mut None,
        )
        .await;
    assert_eq!(post_attempts.load(Ordering::SeqCst), 4);
    assert!(
        matches!(continuation, Err(GatewayError::Blocked {http_status:400, ref code, ..}) if code == "previous_response_not_found")
    );
    let recovered = client
        .dispatch_responses(&vm, &env, false, timeout, timeout)
        .await
        .unwrap();
    assert_eq!(recovered.status, StatusCode::OK);
    assert_eq!(post_attempts.load(Ordering::SeqCst), 6);
    let synced = client
        .dispatch_responses(&vm, &env, false, timeout, timeout)
        .await
        .unwrap();
    assert_eq!(synced.status, StatusCode::OK);
    assert_eq!(post_attempts.load(Ordering::SeqCst), 8);
    let mut drift = client
        .dispatch_responses(
            &vm,
            &env,
            false,
            Duration::from_secs(3),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(post_attempts.load(Ordering::SeqCst), 10);
    let body = drift.body.collect_bounded(1024).await.unwrap();
    let class = crate::quota_headers::classify_upstream_http_response(
        drift.status,
        &drift.headers,
        Some(std::str::from_utf8(&body).unwrap()),
        0,
    );
    assert_eq!(class.reason, "principal_identity_drift");
    assert_eq!(class.error_class, scheduler_proto::ErrorClass::AuthError);
    assert!(class.retryable && !class.retry_same_account && !class.auth_dead);

    let unavailable = client
        .dispatch_responses(&vm, &env, false, timeout, timeout)
        .await;
    assert!(matches!(unavailable, Err(GatewayError::Upstream(_))));
    assert_eq!(post_attempts.load(Ordering::SeqCst), 11);

    live_gen.store(7, Ordering::SeqCst);
    env.account = Some(CodexKernelAccount {
        account_ref: "vm-01".into(),
        env_generation: 7,
        binding_generation: Some(7),
    });
    let rebound = client
        .dispatch_responses(&vm, &env, false, timeout, timeout)
        .await;
    assert!(matches!(rebound, Err(GatewayError::Upstream(_))));
    assert_eq!(live_gen.load(Ordering::SeqCst), 8);
    assert_eq!(post_attempts.load(Ordering::SeqCst), 12);

    srv_task.abort();
    let _ = std::fs::remove_dir_all(&project_root);
}

#[tokio::test]
async fn shared_codex_unregistered_account_pre_send_404_recovers_or_triggers_transport_failover() {
    use http::Response;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let project_root =
        std::env::temp_dir().join(format!("kin-codex-unreg-{}", uuid::Uuid::new_v4().simple()));
    let run_dir = project_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let sock_path = run_dir.join("codex-shared-kernel.sock");
    std::fs::write(
        run_dir.join("codex-shared-kernel.json"),
        r#"{"internal_token":"tok-shared-unreg"}"#,
    )
    .unwrap();

    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
    let stage = Arc::new(AtomicUsize::new(0));
    let stage_srv = Arc::clone(&stage);

    let srv_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&stage_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let st = Arc::clone(&st);
                    async move {
                        if req.method() == Method::GET
                            && req.uri().path() == "/internal/v1/accounts"
                        {
                            let cur = st.load(Ordering::SeqCst);
                            let body = if cur >= 1 {
                                r#"{"accounts":[{"ref":"vm-transient","env_generation":3}]}"#
                            } else {
                                r#"{"accounts":[]}"#
                            };
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from_static(body.as_bytes())))
                                    .unwrap(),
                            );
                        }
                        let raw = req.into_body().collect().await.unwrap().to_bytes();
                        let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                        let acct = val["account"]["ref"].as_str().unwrap_or("");
                        let env_gen = val["account"]["env_generation"].as_u64().unwrap_or(0);
                        if acct == "vm-transient" {
                            let cur = st.fetch_add(1, Ordering::SeqCst);
                            if cur == 0 {
                                return Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                    )))
                                    .unwrap());
                            }
                            assert_eq!(env_gen, 3);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from_static(b"ok-after-reconcile")))
                                .unwrap());
                        }
                        if acct == "vm-missing" {
                            return Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .header("x-kin-upstream-sent", "0")
                                .body(Full::new(Bytes::from_static(
                                    br#"{"ok":false,"error":{"type":"not_found_error","code":"account_not_found","message":"account not registered"}}"#,
                                )))
                                .unwrap());
                        }
                        Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .header("x-kin-upstream-sent", "1")
                            .body(Full::new(Bytes::from_static(
                                br#"{"error":{"code":"model_not_found","message":"upstream 404"}}"#,
                            )))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct SimpleFleet;
    impl FleetSnapshotStore for SimpleFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        project_root.clone(),
        Arc::new(SimpleFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let mut env = sample_codex_envelope();
    env.account = None;

    let vm_transient = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-transient"),
        node_key: CompactString::const_new("codex_vm:vm-transient"),
        ..Default::default()
    };
    let mut resp_ok = client
        .dispatch_responses(
            &vm_transient,
            &env,
            false,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("transient unregistered account should recover after reconcile");
    assert_eq!(resp_ok.status, StatusCode::OK);
    assert_eq!(
        resp_ok.body.collect_bounded(1024).await.unwrap(),
        Bytes::from_static(b"ok-after-reconcile")
    );

    let vm_missing = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-missing"),
        node_key: CompactString::const_new("codex_vm:vm-missing"),
        ..Default::default()
    };
    let err = client
        .dispatch_responses(
            &vm_missing,
            &env,
            false,
            Duration::from_millis(200),
            Duration::from_secs(1),
        )
        .await
        .err()
        .expect("unregistered account must surface pre-send transport error for failover");
    assert!(
        matches!(
            err,
            GatewayError::Upstream(ref msg) if msg.contains("not registered yet")
        ),
        "expected GatewayError::Upstream(not registered yet), got: {err:?}"
    );

    let vm_upstream_404 = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-upstream-404"),
        node_key: CompactString::const_new("codex_vm:vm-upstream-404"),
        ..Default::default()
    };
    let mut resp_404 = client
        .dispatch_responses(
            &vm_upstream_404,
            &env,
            false,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("upstream 404 must pass through");
    assert_eq!(resp_404.status, StatusCode::NOT_FOUND);
    let body_404 = resp_404.body.collect_bounded(1024).await.unwrap();
    assert!(
        std::str::from_utf8(&body_404)
            .unwrap()
            .contains("model_not_found")
    );

    srv_task.abort();
    let _ = std::fs::remove_dir_all(&project_root);
}

#[tokio::test]
async fn codex_uds_file_upload_abi1_abi2_capability_gate_and_409_retry() {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let project_root = PathBuf::from("/tmp").join(format!("cxfile-{short_id}"));
    let run_dir = project_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let shared_sock = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&shared_sock);
    std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-files\n").unwrap();

    let advertise_files = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let live_gen = Arc::new(AtomicUsize::new(1));
    let upload_hits = Arc::new(AtomicUsize::new(0));
    let listener = UnixListener::bind(&shared_sock).unwrap();

    let srv_adv = Arc::clone(&advertise_files);
    let srv_gen = Arc::clone(&live_gen);
    let srv_hits = Arc::clone(&upload_hits);
    let srv_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let adv = Arc::clone(&srv_adv);
            let lg = Arc::clone(&srv_gen);
            let uh = Arc::clone(&srv_hits);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let adv = Arc::clone(&adv);
                    let lg = Arc::clone(&lg);
                    let uh = Arc::clone(&uh);
                    async move {
                        let path = req.uri().path().to_owned();
                        if req.method() == Method::GET && path == "/internal/v1/describe" {
                            let caps = if adv.load(Ordering::SeqCst) {
                                serde_json::json!(["responses", "files_upload", "realtime_calls"])
                            } else {
                                serde_json::json!(["responses"])
                            };
                            let body = serde_json::json!({
                                "abi": 2,
                                "kernel": "kin-codex-kernel",
                                "capabilities": caps
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        if req.method() == Method::GET && path == "/internal/v1/accounts" {
                            let g = lg.load(Ordering::SeqCst);
                            let body = serde_json::json!({
                                "accounts": [{"ref": "vm-f1", "env_generation": g, "binding_generation": 42}]
                            })
                            .to_string();
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from(body)))
                                .unwrap());
                        }
                        assert_eq!(path, "/internal/v1/accounts/vm-f1/files");
                        let hit = uh.fetch_add(1, Ordering::SeqCst) + 1;
                        let ct = req
                            .headers()
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        if !ct.starts_with("application/json") {
                            assert_eq!(req.headers().get("x-kin-file-name").unwrap(), "voice.wav");
                            assert_eq!(req.headers().get("x-kin-use-case").unwrap(), "codex");
                            assert_eq!(req.headers().get("x-kin-account-ref").unwrap(), "vm-f1");
                            assert_eq!(
                                req.headers().get("x-kin-binding-generation").unwrap(),
                                "42"
                            );
                            let got_gen: usize = req
                                .headers()
                                .get("x-kin-env-generation")
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .parse()
                                .unwrap();
                            if hit == 1 {
                                assert_eq!(got_gen, 1);
                                lg.store(2, Ordering::SeqCst);
                                return Ok(Response::builder()
                                    .status(StatusCode::CONFLICT)
                                    .header("x-kin-upstream-sent", "0")
                                    .body(Full::new(Bytes::from_static(
                                        br#"{"error":{"code":"account_generation_mismatch"}}"#,
                                    )))
                                    .unwrap());
                            }
                            assert_eq!(got_gen, 2);
                        } else {
                            let raw = req.into_body().collect().await.unwrap().to_bytes();
                            let val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                            assert_eq!(val["account"]["ref"], "vm-f1");
                            assert_eq!(val["account"]["env_generation"], 2);
                            assert_eq!(val["account"]["binding_generation"], 42);
                        }
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .header("x-kin-upstream-sent", "1")
                            .body(Full::new(Bytes::from_static(
                                br#"{"file_id":"file_uds_1","uri":"sediment://file_uds_1","download_url":"https://example.invalid/d","file_name":"voice.wav","file_size_bytes":4}"#,
                            )))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct FsFleet;
    impl FleetSnapshotStore for FsFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        project_root.clone(),
        Arc::new(FsFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-f1"),
        node_key: CompactString::const_new("codex_vm:vm-f1"),
        ..Default::default()
    };

    let err = client
        .dispatch_file_upload(
            &vm,
            CodexFileUploadRequest {
                account_ref: "vm-f1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("req-cap".to_owned()),
                payload: CodexFileUploadPayload::Raw {
                    bytes: Bytes::from_static(b"RIFF"),
                    content_type: Some("audio/wav".to_owned()),
                    file_name: "voice.wav".to_owned(),
                    use_case: Some("codex".to_owned()),
                },
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("must fail when files_upload capability is absent");
    assert!(matches!(
        err,
        CodexKernelFeatureError::UnsupportedCapability {
            capability: "files_upload",
            ..
        }
    ));
    assert_eq!(upload_hits.load(Ordering::SeqCst), 0);

    advertise_files.store(true, Ordering::SeqCst);
    client.invalidate_capability_cache();
    let mut out = client
        .dispatch_file_upload(
            &vm,
            CodexFileUploadRequest {
                account_ref: "vm-f1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("req-raw".to_owned()),
                payload: CodexFileUploadPayload::Raw {
                    bytes: Bytes::from_static(b"RIFF"),
                    content_type: Some("audio/wav".to_owned()),
                    file_name: "voice.wav".to_owned(),
                    use_case: Some("codex".to_owned()),
                },
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("raw upload should succeed after safe 409 retry");
    assert_eq!(out.response.status, StatusCode::OK);
    assert_eq!(out.env_generation, 2);
    assert_eq!(out.binding_generation, Some(42));
    let raw_body = out.response.body.collect_bounded(4096).await.unwrap();
    assert!(String::from_utf8_lossy(&raw_body).contains("file_uds_1"));
    assert_eq!(upload_hits.load(Ordering::SeqCst), 2);

    let out_json = client
        .dispatch_file_upload(
            &vm,
            CodexFileUploadRequest {
                account_ref: "vm-f1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("req-json".to_owned()),
                payload: CodexFileUploadPayload::Json(serde_json::json!({
                    "file_name": "voice.wav",
                    "content_base64": "UklGRg=="
                })),
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("json upload should succeed");
    assert_eq!(out_json.response.status, StatusCode::OK);
    assert_eq!(upload_hits.load(Ordering::SeqCst), 3);

    let abi1_sock = project_root.join("abi1-codex.sock");
    let _ = std::fs::remove_file(&abi1_sock);
    let abi1_listener = UnixListener::bind(&abi1_sock).unwrap();
    let abi1_vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-abi1"),
        node_key: CompactString::const_new("codex_vm:vm-abi1"),
        kernel_socket: Some(abi1_sock),
        ..Default::default()
    };
    let refused = client
        .dispatch_file_upload(
            &abi1_vm,
            CodexFileUploadRequest {
                account_ref: "vm-abi1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("req-abi1".to_owned()),
                payload: CodexFileUploadPayload::Raw {
                    bytes: Bytes::from_static(b"RIFF"),
                    content_type: Some("audio/wav".to_owned()),
                    file_name: "single.wav".to_owned(),
                    use_case: None,
                },
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await;
    assert!(matches!(
        refused,
        Err(CodexKernelFeatureError::UnsupportedCapability {
            capability: "files_upload",
            ..
        })
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), abi1_listener.accept())
            .await
            .is_err(),
        "a dedicated kernel must not even be contacted"
    );

    srv_task.abort();
    let _ = std::fs::remove_dir_all(&project_root);
}

#[tokio::test]
async fn codex_uds_realtime_create_sideband_ws_and_hangup_with_capability_gate() {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let project_root = PathBuf::from("/tmp").join(format!("cxrt-{short_id}"));
    let run_dir = project_root.join("vms").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let shared_sock = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&shared_sock);
    std::fs::write(run_dir.join("codex-shared-kernel.token"), "tok-rt\n").unwrap();

    let advertise_rt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = UnixListener::bind(&shared_sock).unwrap();

    let srv_adv = Arc::clone(&advertise_rt);
    let srv_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let adv = Arc::clone(&srv_adv);
            tokio::spawn(async move {
                let svc = service_fn(move |mut req: Request<Incoming>| {
                    let adv = Arc::clone(&adv);
                    async move {
                        let path = req.uri().path().to_owned();
                        let query = req.uri().query().unwrap_or("").to_owned();
                        if req.method() == Method::GET && path == "/internal/v1/describe" {
                            let caps = if adv.load(Ordering::SeqCst) {
                                serde_json::json!(["responses", "realtime_calls"])
                            } else {
                                serde_json::json!(["responses"])
                            };
                            let body = serde_json::json!({
                                "abi": 2,
                                "kernel": "kin-codex-kernel",
                                "capabilities": caps
                            })
                            .to_string();
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        if req.method() == Method::GET && path == "/internal/v1/accounts" {
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from_static(
                                    br#"{"accounts":[{"ref":"vm-r1","env_generation":5,"binding_generation":9}]}"#,
                                )))
                                .unwrap());
                        }
                        if req.method() == Method::POST
                            && path == "/internal/v1/accounts/vm-r1/realtime/calls"
                        {
                            assert_eq!(query, "intent=quicksilver&architecture=avas");
                            assert_eq!(req.headers().get("x-kin-account-ref").unwrap(), "vm-r1");
                            assert_eq!(req.headers().get("x-kin-env-generation").unwrap(), "5");
                            assert_eq!(req.headers().get("x-kin-binding-generation").unwrap(), "9");
                            return Ok(Response::builder()
                                .status(StatusCode::CREATED)
                                .header("content-type", "application/sdp")
                                .header("location", "/v1/realtime/calls/rtc_uds_42")
                                .header("x-kin-realtime-call-id", "rtc_uds_42")
                                .header("x-kin-upstream-sent", "1")
                                .body(Full::new(Bytes::from_static(b"v=0\r\ns=answer\r\n")))
                                .unwrap());
                        }
                        if req.method() == Method::GET
                            && path == "/internal/v1/codex/realtime/calls/rtc_uds_42/sideband"
                        {
                            assert_eq!(query, "style=realtime_calls");
                            assert_eq!(req.headers().get("x-kin-binding-generation").unwrap(), "9");
                            let on_upg = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                if let Ok(upgraded) = on_upg.await {
                                    let mut io = TokioIo::new(upgraded);
                                    let mut buf = [0u8; 64];
                                    if let Ok(n) = io.read(&mut buf).await {
                                        let _ = io.write_all(&buf[..n]).await;
                                        let _ = io.flush().await;
                                    }
                                }
                            });
                            return Ok(Response::builder()
                                .status(StatusCode::SWITCHING_PROTOCOLS)
                                .header("upgrade", "websocket")
                                .header("connection", "Upgrade")
                                .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                .body(Full::new(Bytes::new()))
                                .unwrap());
                        }
                        if req.method() == Method::POST
                            && path == "/internal/v1/codex/realtime/calls/rtc_uds_42/hangup"
                        {
                            assert_eq!(req.headers().get("x-kin-account-ref").unwrap(), "vm-r1");
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
                                .unwrap());
                        }
                        Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::new()))
                            .unwrap())
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });

    struct FsFleet;
    impl FleetSnapshotStore for FsFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        project_root.clone(),
        Arc::new(FsFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-r1"),
        node_key: CompactString::const_new("codex_vm:vm-r1"),
        ..Default::default()
    };

    let err = client
        .dispatch_realtime_create_call(
            &vm,
            CodexRealtimeCreateRequest {
                account_ref: "vm-r1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("rt-1".to_owned()),
                query: Some("intent=quicksilver&architecture=avas".to_owned()),
                content_type: "application/sdp".to_owned(),
                body: Bytes::from_static(b"v=0\r\n"),
                extra_headers: HeaderMap::new(),
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("must fail when realtime_calls capability is absent");
    assert!(matches!(
        err,
        CodexKernelFeatureError::UnsupportedCapability {
            capability: "realtime_calls",
            ..
        }
    ));

    advertise_rt.store(true, Ordering::SeqCst);
    client.invalidate_capability_cache();
    let mut created = client
        .dispatch_realtime_create_call(
            &vm,
            CodexRealtimeCreateRequest {
                account_ref: "vm-r1".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: Some("rt-2".to_owned()),
                query: Some("intent=quicksilver&architecture=avas".to_owned()),
                content_type: "application/sdp".to_owned(),
                body: Bytes::from_static(b"v=0\r\n"),
                extra_headers: HeaderMap::new(),
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("realtime create should succeed");
    assert_eq!(created.response.status, StatusCode::CREATED);
    assert_eq!(created.call_id.as_deref(), Some("rtc_uds_42"));
    assert_eq!(created.env_generation, 5);
    assert_eq!(created.binding_generation, Some(9));
    let _ = created.response.body.collect_bounded(1024).await.unwrap();

    let sideband = client
        .connect_realtime_sideband(
            &vm,
            CodexRealtimeSidebandRequest {
                call_id: "rtc_uds_42".to_owned(),
                style: CodexSidebandStyle::RealtimeCalls,
                account_ref: Some("vm-r1".to_owned()),
                env_generation: Some(5),
                binding_generation: Some(9),
                request_id: Some("rt-sb".to_owned()),
                sec_websocket_key: "dGhlIHNhbXBsZSBub25jZQ==".to_owned(),
                sec_websocket_protocol: None,
                extra_headers: HeaderMap::new(),
            },
            Duration::from_secs(2),
        )
        .await
        .expect("sideband upgrade should succeed");
    let CodexRealtimeSidebandOutcome::Upgraded {
        headers,
        on_upgrade,
    } = sideband
    else {
        panic!("expected 101 Upgraded");
    };
    assert_eq!(
        headers.get("sec-websocket-accept").unwrap(),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    let upgraded = on_upgrade.await.expect("UDS upgrade should complete");
    let mut io = TokioIo::new(upgraded);
    io.write_all(b"ping-frame").await.unwrap();
    let mut echoed = [0u8; 10];
    io.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"ping-frame");

    let mut hang = client
        .dispatch_realtime_hangup(
            &vm,
            CodexRealtimeHangupRequest {
                call_id: "rtc_uds_42".to_owned(),
                account_ref: Some("vm-r1".to_owned()),
                env_generation: Some(5),
                binding_generation: Some(9),
                request_id: Some("rt-hang".to_owned()),
                content_type: Some("application/json".to_owned()),
                body: Bytes::from_static(b"{}"),
            },
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .await
        .expect("hangup should succeed");
    assert_eq!(hang.status, StatusCode::OK);
    let _ = hang.body.collect_bounded(1024).await.unwrap();

    srv_task.abort();
    let _ = std::fs::remove_dir_all(&project_root);
}

fn shared_file_registry(url: &str, prefix: &str, ttl: Duration) -> CodexFileOwnershipRegistry {
    let cache = GatewayCache::new(gateway_store::GatewayCacheConfig {
        key_prefix: prefix.to_owned(),
        redis_state_url: Some(url.to_owned()),
        ..Default::default()
    });
    CodexFileOwnershipRegistry::new(ttl, 2).with_cache(Arc::new(cache))
}

fn video_ownership() -> CodexFileOwnership {
    CodexFileOwnership {
        api_key_id: "key-a".into(),
        node_key: NodeKey::from("codex_vm:vm-a"),
        node_id: "vm-a".into(),
        account_ref: "vm-a".into(),
        account_id: Some("acct-a".into()),
        env_generation: 2,
        binding_generation: None,
        video: Some(CodexVideoFile {
            kind: CodexMediaKind::Video,
            model: "gpt-5.4".into(),
            download_hash: Some("00ff".into()),
        }),
        sound_task: None,
    }
}

#[test]
fn file_records_without_a_kind_are_videos() {
    let mut old = serde_json::to_value(video_ownership()).unwrap();
    old["video"].as_object_mut().unwrap().remove("kind");
    assert!(old.get("sound_task").is_none());
    let read: CodexFileOwnership = serde_json::from_value(old).unwrap();
    assert_eq!(read, video_ownership());

    let mut sound = video_ownership();
    sound.video.as_mut().unwrap().kind = CodexMediaKind::Sound;
    sound.sound_task = Some(CodexSoundTask { charged: true });
    let raw = serde_json::to_string(&sound).unwrap();
    assert_eq!(
        serde_json::from_str::<CodexFileOwnership>(&raw).unwrap(),
        sound
    );
}

#[tokio::test]
async fn configured_but_unavailable_redis_rejects_file_ownership() {
    let registry = shared_file_registry("redis://127.0.0.1:1", "test:", Duration::from_secs(60));
    assert_eq!(
        registry.record("file_1", video_ownership()).await,
        Err(CodexFileRegistryUnavailable)
    );
    assert_eq!(
        registry.lookup_checked("file_1", "key-a").await,
        Err(CodexFileRegistryUnavailable)
    );
}

#[tokio::test]
#[ignore = "requires isolated loopback VM2API_TEST_REDIS_STATE_URL"]
async fn redis_file_ownership_is_shared_renewed_and_expires() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("test:{}:", uuid::Uuid::new_v4());
    let ttl = Duration::from_millis(900);
    let mut registries = Vec::new();
    for _ in 0..2 {
        let cache = GatewayCache::connect(gateway_store::GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_state_url: Some(url.clone()),
            ..Default::default()
        })
        .await;
        registries.push(CodexFileOwnershipRegistry::new(ttl, 2).with_cache(Arc::new(cache)));
    }
    let (first, second) = (&registries[0], &registries[1]);
    let owned = Ok(CodexFileLookupResult::Owned(video_ownership()));
    first.record("file_1", video_ownership()).await.unwrap();
    for _ in 0..3 {
        tokio::time::sleep(ttl / 2).await;
        assert_eq!(second.lookup_checked("file_1", "key-a").await, owned);
    }
    tokio::time::sleep(ttl / 2).await;
    assert_eq!(
        second.lookup_checked("file_1", "key-b").await,
        Ok(CodexFileLookupResult::ForbiddenOwner)
    );
    tokio::time::sleep(ttl * 2 / 3).await;
    assert_eq!(
        first.lookup_checked("file_1", "key-a").await,
        Ok(CodexFileLookupResult::NotTracked)
    );
}

#[tokio::test]
async fn codex_file_and_realtime_registries_enforce_tenant_isolation_ttl_and_seq_safety() {
    let file_reg = CodexFileOwnershipRegistry::new(Duration::from_secs(60), 2);
    let own_a = CodexFileOwnership {
        api_key_id: CompactString::const_new("key-a"),
        node_key: NodeKey::from("codex_vm:vm-a"),
        node_id: CompactString::const_new("vm-a"),
        account_ref: CompactString::const_new("vm-a"),
        account_id: None,
        env_generation: 2,
        binding_generation: Some(7),
        video: None,
        sound_task: None,
    };
    file_reg
        .record("sediment://file_1", own_a.clone())
        .await
        .unwrap();
    assert_eq!(
        file_reg.lookup_checked("file_1", "key-a").await.unwrap(),
        CodexFileLookupResult::Owned(own_a.clone())
    );
    assert_eq!(
        file_reg
            .lookup_checked("sediment://file_1", "key-b")
            .await
            .unwrap(),
        CodexFileLookupResult::ForbiddenOwner
    );
    assert_eq!(
        file_reg
            .lookup_checked("file_unknown", "key-a")
            .await
            .unwrap(),
        CodexFileLookupResult::NotTracked
    );

    let extracted = extract_referenced_file_ids(&serde_json::json!({
        "input": [
            {"role": "user", "content": [
                {"type": "input_audio", "file_id": "file_a"},
                {"type": "input_image", "image_url": "sediment://file_img"},
                {"type": "input_file", "file_id": "file_pdf"}
            ]},
            {"type": "function_call_output", "output": [
                {"type": "input_audio", "file_id": "file_tool_audio"}
            ]}
        ],
        "messages": [
            {"role": "user", "content": [
                {"type": "file", "file": {"file_id": "file_chat"}}
            ]}
        ]
    }));
    assert_eq!(
        extracted,
        vec![
            "file_a",
            "file_img",
            "file_pdf",
            "file_tool_audio",
            "file_chat"
        ]
    );
    let nested = extract_referenced_file_ids(&serde_json::json!({
        "input": [
            {"role": "user", "content": [
                {"type": "input_image", "image_url": {"file_id": "f1"}},
                {"type": "input_image", "image_url": " SEDIMENT://f2"},
                {"type": "input_text", "text": "sediment://mentioned"}
            ]},
            {"type": "function_call", "arguments": "{\"file_id\":\"mentioned\"}"},
            {"type": "custom_tool_call", "input": "sediment://mentioned"},
            {"type": "file_search_call", "results": [{"file_id": "mentioned", "text": "hit"}]},
            {"type": "shell_call_output", "output": [
                {"stdout": "sediment://mentioned", "stderr": "sediment://mentioned"}]}
        ],
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "file", "file_id": "f3"}},
            {"type": "tool_use", "input": {"file_id": "mentioned"}},
            {"type": "tool_result", "content": [
                {"type": "image", "source": {"type": "file", "file_id": "f4"}}
            ]}
        ]}],
        "prompt": {"id": "p", "variables": {
            "input": {"type": "input_file", "file_id": "f5"},
            "type": "file_search_call",
            "results": {"type": "input_file", "file_id": "f8"}}},
        "tools": [
            {"type": "code_interpreter", "container": {"type": "auto", "file_ids": ["f6", "f1"]}},
            {"type": "function", "description": "sediment://mentioned",
                "parameters": {"properties": {"file_id": {"type": "string"}}}}
        ],
        "mask": {"file_id": "f7"},
        "metadata": {"file_id": "mentioned"}
    }));
    let mut nested = nested;
    nested.sort();
    assert_eq!(nested, ["f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8"]);

    let ids = |list: &[&str]| list.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
    let code = |result: Result<Option<CodexFileOwnership>, GatewayError>| match result {
        Err(GatewayError::Blocked { code, .. }) => code.to_string(),
        other => panic!("expected a refusal, got {other:?}"),
    };
    let known = ids(&["file_1"]);
    let mixed = ids(&["file_1", "file_lost"]);
    assert_eq!(
        file_reg
            .resolve_owner(&known, "key-a", false)
            .await
            .unwrap(),
        Some(own_a.clone())
    );
    assert_eq!(
        file_reg.resolve_owner(&mixed, "key-a", true).await.unwrap(),
        Some(own_a.clone())
    );
    assert_eq!(
        code(file_reg.resolve_owner(&mixed, "key-a", false).await),
        "file_unavailable"
    );
    assert_eq!(
        code(file_reg.resolve_owner(&known, "key-b", true).await),
        "file_access_denied"
    );
    assert_eq!(
        file_reg.resolve_owner(&[], "key-a", false).await.unwrap(),
        None
    );

    let rt_reg = CodexRealtimeCallRegistry::new(Duration::from_secs(60), 4);
    let seq1 = rt_reg
        .register(
            "rtc_same",
            CompactString::const_new("key-a"),
            NodeKey::from("codex_vm:vm-a"),
            CompactString::const_new("vm-a"),
            CompactString::const_new("vm-a"),
            3,
            Some(11),
            Default::default(),
        )
        .unwrap();
    assert_eq!(
        rt_reg.lookup_checked("rtc_same", "key-b"),
        CodexRealtimeLookupResult::ForbiddenOwner
    );
    assert!(matches!(
        rt_reg.lookup_checked("rtc_same", "key-a"),
        CodexRealtimeLookupResult::Owned(ref b) if b.binding_generation == Some(11)
    ));
    let seq2 = rt_reg
        .register(
            "rtc_same",
            CompactString::const_new("key-a"),
            NodeKey::from("codex_vm:vm-b"),
            CompactString::const_new("vm-b"),
            CompactString::const_new("vm-b"),
            4,
            Some(12),
            Default::default(),
        )
        .unwrap();
    assert!(!rt_reg.remove_if_seq("rtc_same", seq1));
    assert!(matches!(
        rt_reg.lookup_checked("rtc_same", "key-a"),
        CodexRealtimeLookupResult::Owned(ref b) if b.node_id == "vm-b"
    ));
    assert!(rt_reg.remove_if_seq("rtc_same", seq2));
    assert_eq!(
        rt_reg.lookup_checked("rtc_same", "key-a"),
        CodexRealtimeLookupResult::NotFound
    );
}

#[tokio::test]
async fn codex_uds_dispatch_responses_injects_client_environment_from_computer_profile() {
    use gateway_platform::codex_oauth::CodexKernelOptions;
    use gateway_store::{RoutingSnapshot, StoreError};
    use http_body_util::BodyExt as _;
    use hyper::server::conn::http1 as server_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::UnixListener;

    let tmp = std::env::temp_dir().join(format!(
        "codex-uds-ce-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let run_dir = tmp.join("vms").join("run");
    let comp_dir = tmp.join("data").join("computers").join("vm-ce-01");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::create_dir_all(&comp_dir).unwrap();

    let install_id = "11111111-2222-4333-8444-555555555555";
    std::fs::write(
        comp_dir.join("computer-profile.json"),
        serde_json::json!({
            "schema_version": 2,
            "provider": "codex",
            "platform": "linux",
            "env_id": "vm-ce-01",
            "device": {
                "installation_id": install_id,
                "os_id": "debian",
                "os_version": "12",
                "os_release": { "id": "debian", "version_id": "12" },
                "machine": "x86_64",
                "term": "xterm-256color"
            }
        })
        .to_string(),
    )
    .unwrap();

    let sock_path = run_dir.join("codex-shared-kernel.sock");
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).unwrap();

    let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let attempt_counter = Arc::new(AtomicUsize::new(0));
    let captured_srv = captured.clone();
    let attempt_srv = attempt_counter.clone();

    let server = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let captured_conn = captured_srv.clone();
            let attempt_conn = attempt_srv.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let captured_req = captured_conn.clone();
                    let attempt_req = attempt_conn.clone();
                    async move {
                        let path = req.uri().path().to_owned();
                        let body_bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        if path == "/internal/v1/accounts" {
                            let gen_num = if attempt_req.load(Ordering::SeqCst) == 0 {
                                1u64
                            } else {
                                2u64
                            };
                            let body = serde_json::json!({
                                "accounts": [
                                    { "ref": "vm-ce-01", "env_generation": gen_num }
                                ]
                            })
                            .to_string();
                            return Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .status(200)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                            captured_req.lock().unwrap().push(v);
                        }
                        let n = attempt_req.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            let err_body = serde_json::json!({
                                "error": { "code": "account_generation_mismatch" }
                            })
                            .to_string();
                            return Ok(hyper::Response::builder()
                                .status(409)
                                .header("x-kin-upstream-sent", "0")
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(err_body)))
                                .unwrap());
                        }
                        Ok(hyper::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                            .unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    struct CeFleet;
    impl FleetSnapshotStore for CeFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![]
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            std::fs::read_to_string(path)
                .map(Arc::from)
                .map_err(|e| StoreError::NotFound(e.to_string()))
        }
    }

    let client = CodexUdsClient::new(
        tmp.clone(),
        Arc::new(CeFleet),
        Arc::new(ApiDirectClient::default()),
    );
    let vm = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-ce-01"),
        node_key: CompactString::const_new("codex_vm:vm-ce-01"),
        ..Default::default()
    };

    let mut envelope = sample_codex_envelope();
    envelope.account = None;
    envelope.options = Some(CodexKernelOptions {
        client_features: Some(true),
        installation_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into()),
        ..Default::default()
    });
    envelope.request_id = Some("request-ce-01".into());

    let resp = client
        .dispatch_responses(
            &vm,
            &envelope,
            false,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await
        .expect("dispatch_responses should succeed after 409 generation retry");
    assert_eq!(resp.status, StatusCode::OK);

    let mut explicit_env = envelope.clone();
    explicit_env.options = Some(CodexKernelOptions {
        installation_id: None,
        client_environment: Some(serde_json::json!({
            "os_release": { "id": "ubuntu", "version_id": "24.04" },
            "machine": "x86_64",
            "term": "screen-256color"
        })),
        telemetry_runtime: None,
        ..Default::default()
    });
    let resp2 = client
        .dispatch_responses(
            &vm,
            &explicit_env,
            false,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await
        .expect("second dispatch should succeed");
    assert_eq!(resp2.status, StatusCode::OK);

    server.abort();
    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "initial + 409 retry + explicit override");

    for req in &reqs[0..2] {
        assert_eq!(req["request_id"], "request-ce-01");
        assert_eq!(
            req["body"]["client_metadata"]["x-codex-installation-id"],
            install_id
        );
        let turn: serde_json::Value =
            serde_json::from_str(req["headers"]["x-codex-turn-metadata"].as_str().unwrap())
                .unwrap();
        assert_eq!(turn["installation_id"], install_id);
        assert_eq!(
            req["options"]["client_environment"],
            serde_json::json!({
                "os_release": { "id": "debian", "version_id": "12" },
                "machine": "x86_64",
                "term": "xterm-256color"
            })
        );
        assert_eq!(
            req["options"]["telemetry_runtime"],
            serde_json::json!({
                "runtime_os": "linux",
                "runtime_os_version": "12",
                "runtime_arch": "x86_64"
            })
        );
        assert_eq!(req["options"]["installation_id"], install_id);
    }
    assert_eq!(reqs[0]["account"]["env_generation"], 1);
    assert_eq!(reqs[1]["account"]["env_generation"], 2);

    assert_eq!(
        reqs[2]["options"]["client_environment"]["os_release"]["id"],
        "ubuntu"
    );
    assert_eq!(
        reqs[2]["options"]["client_environment"]["term"],
        "screen-256color"
    );
    assert_eq!(reqs[2]["options"]["installation_id"], install_id);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn shared_account_generations_singleflight_coalesces_concurrent_gets() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let tmp = std::env::temp_dir().join(format!(
        "codex_sf_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let sock_path = tmp.join("codex-shared.sock");
    let tok_path = tmp.join("codex-shared.token");
    std::fs::write(&tok_path, "sf-secret-token").unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    let hit_count = Arc::new(AtomicU64::new(0));
    let hit_count_srv = Arc::clone(&hit_count);

    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hit_count_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                let body = r#"{"accounts":[{"ref":"acct-a","env_generation":7}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let client = Arc::new(CodexUdsClient::new(
        tmp.clone(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    ));
    let mut futs = Vec::new();
    for _ in 0..20 {
        let c = Arc::clone(&client);
        let sp = sock_path.clone();
        futs.push(tokio::spawn(async move {
            c.resolve_shared_account_generations(&sp, Some("sf-secret-token"), "acct-a", false)
                .await
        }));
    }
    for f in futs {
        let gens = f.await.unwrap().expect("generation tuple");
        assert_eq!(gens, (7, None));
    }
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        1,
        "20 concurrent cold callers must coalesce into exactly 1 UDS GET /v1/accounts"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn codex_uds_json_request_rejects_invalid_json_on_200_and_marks_not_listening() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let tmp = std::env::temp_dir().join(format!(
        "cu-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let sock = tmp.join("k.sock");

    let missing = codex_uds_json_request(
        &sock,
        Method::GET,
        "/internal/health",
        None,
        None,
        Duration::from_millis(500),
    )
    .await;
    assert!(!missing.ok);
    assert_eq!(missing.status, 0);
    assert!(missing.is_not_listening());

    std::fs::write(&sock, b"").unwrap();
    let stale = codex_uds_json_request(
        &sock,
        Method::GET,
        "/internal/health",
        None,
        None,
        Duration::from_millis(500),
    )
    .await;
    assert!(!stale.ok);
    assert_eq!(stale.status, 0);
    assert!(stale.is_not_listening());
    std::fs::remove_file(&sock).unwrap();

    let listener = UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = vec![0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = "<html>bad-json</html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let invalid = codex_uds_json_request(
        &sock,
        Method::GET,
        "/internal/health",
        None,
        None,
        Duration::from_millis(500),
    )
    .await;
    assert_eq!(invalid.status, 200);
    assert!(!invalid.ok);
    assert!(invalid.json.is_none());
    assert_eq!(invalid.error.as_deref(), Some("invalid_json"));
    assert!(!invalid.is_not_listening());

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn codex_uds_files_never_reach_kernels_without_login_bindings() {
    let root = PathBuf::from("/tmp").join(format!(
        "cxfb-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    let slot = root.join("vms/vm-a");
    std::fs::create_dir_all(&slot).unwrap();
    std::fs::write(
        slot.join("codex-credentials.json"),
        serde_json::json!({"accounts":[{"access_token":"test","chatgpt_account_id":"W1"}]})
            .to_string(),
    )
    .unwrap();
    let sock = root.join("dedicated.sock");
    let kernel = UnixListener::bind(&sock).unwrap();
    let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();

    struct OneSlot(Arc<VmRuntimeRecord>);
    impl FleetSnapshotStore for OneSlot {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            Some(Arc::clone(&self.0))
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![Arc::clone(&self.0)]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(path.display().to_string()))
        }
    }
    let vm = Arc::new(VmRuntimeRecord {
        vm_id: "vm-a".into(),
        node_key: "codex_vm:vm-a".into(),
        account_id: Some("W1".into()),
        kernel_socket: Some(sock),
        ..Default::default()
    });
    let (_, _, pin) = make_mock_gate_tls_identity(8001);
    let dialer = Arc::new(ClusterDirectDialer::new());
    dialer.upsert_link(ClusterDirectLinkConfig {
        node_id: "node-1".into(),
        address: "127.0.0.1".into(),
        port: gate.local_addr().unwrap().port(),
        token: "c".repeat(64),
        cert_sha256: pin,
    });
    dialer.register_vm_node("vm-a", "node-1");
    let timeout = Duration::from_secs(2);
    for remote in [false, true] {
        let mut client = CodexUdsClient::new(
            root.clone(),
            Arc::new(OneSlot(Arc::clone(&vm))),
            Arc::new(ApiDirectClient::default()),
        );
        if remote {
            client = client.with_direct_dialer(Arc::clone(&dialer));
        }
        for binding_generation in [None, Some(7)] {
            let file = CodexFileOwnership {
                account_id: Some("W1".into()),
                binding_generation,
                video: None,
                sound_task: None,
                ..video_ownership()
            };
            let mut envelope = sample_codex_envelope();
            envelope.account = binding_generation.map(|binding| CodexKernelAccount {
                account_ref: "vm-a".to_owned(),
                env_generation: 1,
                binding_generation: Some(binding),
            });
            let turn = client
                .dispatch_responses_in_place(
                    &vm,
                    &mut envelope,
                    None,
                    Some(&file),
                    false,
                    timeout,
                    timeout,
                    None,
                    &mut None,
                )
                .await;
            let edit = client
                .dispatch_account_op(
                    &vm,
                    "vm-a",
                    "images_edit",
                    1,
                    None,
                    Some(&serde_json::json!({"images": [{"file_id": "file_1"}]})),
                    Some(&file),
                    &BTreeMap::new(),
                    timeout,
                    timeout,
                )
                .await;
            for result in [turn, edit] {
                assert!(
                    matches!(&result, Err(GatewayError::Blocked { http_status: 404, code, .. }) if code == "file_unavailable"),
                    "remote={remote} binding={binding_generation:?}"
                );
            }
        }
    }
    let quiet = Duration::from_millis(50);
    assert!(tokio::time::timeout(quiet, kernel.accept()).await.is_err());
    assert!(tokio::time::timeout(quiet, gate.accept()).await.is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn codex_uds_files_stay_local_when_the_slot_moves_to_another_node_mid_request() {
    let root = PathBuf::from("/tmp").join(format!(
        "cxmv-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    let run_dir = root.join("vms/run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let listener = UnixListener::bind(run_dir.join("codex-shared-kernel.sock")).unwrap();
    let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_, _, pin) = make_mock_gate_tls_identity(8001);
    let dialer = Arc::new(ClusterDirectDialer::new());
    dialer.upsert_link(ClusterDirectLinkConfig {
        node_id: "node-1".into(),
        address: "127.0.0.1".into(),
        port: gate.local_addr().unwrap().port(),
        token: "c".repeat(64),
        cert_sha256: pin,
    });

    let lookups = Arc::new(AtomicUsize::new(0));
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let (srv_dialer, srv_lookups, srv_sent) =
        (Arc::clone(&dialer), Arc::clone(&lookups), Arc::clone(&sent));
    let kernel = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (dialer, lookups, sent) = (
                Arc::clone(&srv_dialer),
                Arc::clone(&srv_lookups),
                Arc::clone(&srv_sent),
            );
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let body = match req.uri().path() {
                        "/internal/v1/describe" => serde_json::json!({
                            "capabilities": [CODEX_CAP_FILES_UPLOAD, "video_files_v1"]}),
                        "/internal/v1/accounts" => {
                            lookups.fetch_add(1, Ordering::SeqCst);
                            dialer.register_vm_node("vm-a", "node-1");
                            serde_json::json!({"accounts": [
                                {"ref": "vm-a", "env_generation": 1, "binding_generation": 7}]})
                        }
                        path => {
                            sent.lock().unwrap().push(path.to_owned());
                            serde_json::json!({})
                        }
                    };
                    async move {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body.to_string()))))
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct OneSlot(Arc<VmRuntimeRecord>);
    impl FleetSnapshotStore for OneSlot {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _: &str) -> Option<Arc<VmRuntimeRecord>> {
            Some(Arc::clone(&self.0))
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            vec![Arc::clone(&self.0)]
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound(path.display().to_string()))
        }
    }
    let vm = Arc::new(VmRuntimeRecord {
        vm_id: "vm-a".into(),
        node_key: "codex_vm:vm-a".into(),
        account_id: Some("W1".into()),
        ..Default::default()
    });
    let file = CodexFileOwnership {
        account_id: Some("W1".into()),
        binding_generation: Some(7),
        video: None,
        sound_task: None,
        ..video_ownership()
    };
    let timeout = Duration::from_secs(2);
    let fresh = || {
        dialer.unregister_vm_node("vm-a");
        let client = CodexUdsClient::new(
            root.clone(),
            Arc::new(OneSlot(Arc::clone(&vm))),
            Arc::new(ApiDirectClient::default()),
        )
        .with_direct_dialer(Arc::clone(&dialer));
        assert!(client.is_shared_target(&vm));
        client
    };

    let mut envelope = sample_codex_envelope();
    envelope.account = None;
    let turn = fresh()
        .dispatch_responses_in_place(
            &vm,
            &mut envelope,
            None,
            Some(&file),
            false,
            timeout,
            timeout,
            None,
            &mut None,
        )
        .await;
    let edit = fresh()
        .dispatch_account_op(
            &vm,
            "vm-a",
            "images_edit",
            0,
            None,
            Some(&serde_json::json!({"images": [{"file_id": "file_1"}]})),
            Some(&file),
            &BTreeMap::new(),
            timeout,
            timeout,
        )
        .await;
    for (name, result) in [("turn", turn), ("edit", edit)] {
        assert!(
            matches!(&result, Err(GatewayError::Blocked { http_status: 404, code, .. }) if code == "file_unavailable"),
            "{name}"
        );
    }
    let upload = fresh()
        .dispatch_file_upload(
            &vm,
            CodexFileUploadRequest {
                account_ref: "vm-a".to_owned(),
                env_generation: None,
                binding_generation: None,
                request_id: None,
                payload: CodexFileUploadPayload::Raw {
                    bytes: Bytes::from_static(b"data"),
                    content_type: None,
                    file_name: "a.wav".to_owned(),
                    use_case: None,
                },
            },
            timeout,
            timeout,
        )
        .await
        .map(|_| ());
    let video = fresh()
        .dispatch_video_op(
            &vm,
            "vm-a",
            "video_create",
            "video_files_v1",
            1,
            None,
            "req-1",
            &serde_json::json!({}),
            timeout,
            timeout,
        )
        .await
        .map(|_| ());
    for (name, result) in [("upload", upload), ("video", video)] {
        assert!(
            matches!(
                result,
                Err(CodexKernelFeatureError::UnsupportedCapability { .. })
            ),
            "{name}: {result:?}"
        );
    }

    assert_eq!(lookups.load(Ordering::SeqCst), 4, "each request must wait");
    assert_eq!(*sent.lock().unwrap(), Vec::<String>::new());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), gate.accept())
            .await
            .is_err()
    );
    kernel.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shared_takeover_reconnects_before_sending_and_respects_the_dial_budget() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
    let run = root.join("vms/run");
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join("codex-shared-kernel.sock");
    let pending = Arc::new(AtomicBool::new(false));
    let flag = pending.clone();
    let client = CodexUdsClient::new(
        root.clone(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    )
    .with_shared_takeover_check(move || flag.load(Ordering::Relaxed));

    drop(UnixListener::bind(&sock).unwrap());
    assert_eq!(
        client.connect_local(&sock).await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    pending.store(true, Ordering::Relaxed);
    assert_eq!(
        client
            .connect_local(&run.join("dedicated.sock"))
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );

    let connect = client.checkout_or_dial(&sock);
    tokio::pin!(connect);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut connect)
            .await
            .is_err()
    );
    std::fs::remove_file(&sock).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let sender = tokio::time::timeout(Duration::from_secs(2), &mut connect)
        .await
        .unwrap()
        .unwrap();
    let (accepted, _) = listener.accept().await.unwrap();
    drop((sender, accepted, listener));

    std::fs::remove_file(&sock).unwrap();
    let mut timed = CodexUdsClient::new(
        root.clone(),
        Arc::new(DummyFleet),
        Arc::new(ApiDirectClient::default()),
    )
    .with_shared_takeover_check(|| true);
    timed.connect_timeout = Duration::from_millis(30);
    let err = timed.checkout_or_dial(&sock).await.err().unwrap();
    assert!(err.to_string().contains("timed out"), "{err}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn responses_negotiate_error_trailers_and_every_code_is_a_failure() {
    let headers = responses_headers();
    assert_eq!(headers[TE], "trailers");
    assert_eq!(headers["x-kin-stream-error"], "v1");
    assert_eq!(headers[CONTENT_TYPE], "application/json");

    let kind = |code: &'static str| {
        let mut trailers = HeaderMap::new();
        trailers.insert("x-tap-turn-timing", HeaderValue::from_static("{}"));
        trailers.insert("x-kin-stream-error", HeaderValue::from_static(code));
        kernel_stream_error(&trailers).map(|err| err.kind)
    };
    for code in ["ws_read_idle_timeout", "http_read_idle_timeout"] {
        assert_eq!(kind(code), Some(UpstreamTransportKind::IdleTimeout));
    }
    for code in ["ws_close", "ws_reset", "http_body_error", "added_later"] {
        assert_eq!(kind(code), Some(UpstreamTransportKind::StreamReset));
    }
    assert_eq!(kind(""), None);
    assert!(kernel_stream_error(&HeaderMap::new()).is_none());
}
