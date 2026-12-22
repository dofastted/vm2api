use super::*;
use scheduler_proto::{
    ReleaseOutcome, ReleaseRequest, SessionOverflowPolicy, StickyQuery, StickyScopeKind,
};
use serde_json::{Value, json};

const POOL: &str = "__virtual_gemini__";
const HOME: &str = "gemini_env:home";
const PEER: &str = "gemini_env:peer";
const SESSION: &str = "gemini-sticky-session";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Repin,
    StandIn,
    ReturnHome,
    OtherAccount,
    OtherSession,
    Duplicate,
    LongId,
    Reset,
}

#[tokio::test]
async fn gemini_sticky_repin() {
    exercise(Case::Repin).await;
}
#[tokio::test]
async fn gemini_sticky_stand_in() {
    exercise(Case::StandIn).await;
}
#[tokio::test]
async fn gemini_sticky_return_home() {
    exercise(Case::ReturnHome).await;
}
#[tokio::test]
async fn gemini_sticky_other_account() {
    exercise(Case::OtherAccount).await;
}
#[tokio::test]
async fn gemini_sticky_other_session() {
    exercise(Case::OtherSession).await;
}
#[tokio::test]
async fn gemini_sticky_duplicate() {
    exercise(Case::Duplicate).await;
}
#[tokio::test]
async fn gemini_sticky_long_id() {
    exercise(Case::LongId).await;
}
#[tokio::test]
async fn gemini_sticky_reset() {
    exercise(Case::Reset).await;
}

struct Sent {
    conversation: String,
    reset: bool,
    body: Value,
}

async fn exercise(case: Case) {
    let stand_in = matches!(case, Case::StandIn | Case::ReturnHome);
    let raw_id = if case == Case::LongId {
        "call_1092aadf21cd4e9491fb8cbc421d553b"
    } else {
        "call_one"
    };
    let sent = Arc::new(Mutex::new(Vec::<Sent>::new()));
    let capture = sent.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let eof = release.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let capture = capture.clone();
            let eof = eof.clone();
            let svc = service_fn(move |req: Request<Incoming>| {
                let capture = capture.clone();
                let eof = eof.clone();
                async move {
                    let reset = req.headers().contains_key("x-craggemini-session-reset");
                    let body: Value = serde_json::from_slice(
                        &req.into_body().collect().await.unwrap().to_bytes(),
                    )
                    .unwrap();
                    let n = {
                        let mut seen = capture.lock().unwrap();
                        seen.push(Sent {
                            conversation: body["conversation_id"].as_str().unwrap().into(),
                            reset,
                            body,
                        });
                        seen.len()
                    };
                    let fail = !stand_in && n == 2;
                    let hold = case == Case::Duplicate && n == 4;
                    let tool = n == if stand_in { 2 } else { 3 } || hold;
                    let (status, content_type, payload) = if fail {
                        (504, "application/json", json!({"code":"first_byte_timeout","error":"native first byte timed out","status":504}).to_string())
                    } else {
                        let part = if tool {
                            json!({"functionCall":{"id":raw_id,"name":"read","args":{}}})
                        } else {
                            json!({"text":"ok"})
                        };
                        let event = json!({"candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP"}]});
                        let meta = json!({"awaiting_tool_results":tool});
                        (
                            200,
                            "text/event-stream",
                            format!(
                                "data: {event}\n\nevent: kin_provider_result\ndata: {meta}\n\ndata: [DONE]\n\n"
                            ),
                        )
                    };
                    let frames = futures_util::stream::unfold(Some(payload), move |data| {
                        let eof = eof.clone();
                        async move {
                            if let Some(data) = data {
                                return Some((
                                    Ok::<_, Infallible>(Frame::data(Bytes::from(data))),
                                    None,
                                ));
                            }
                            if hold {
                                eof.notified().await;
                            }
                            None
                        }
                    });
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .header("content-type", content_type)
                            .body(StreamBody::new(frames))
                            .unwrap(),
                    )
                }
            });
            tokio::spawn(hyper_http1::Builder::new().serve_connection(TokioIo::new(stream), svc));
        }
    });

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    let mut pool = PoolConfig {
        id: POOL.into(),
        session_overflow_policy: SessionOverflowPolicy::SpillImmediately,
        ..Default::default()
    };
    let mut fleet = MockFleetStore::default();
    let mut nodes = Vec::new();
    for (id, key, weight, capacity) in [("home", HOME, 10, 1), ("peer", PEER, 5, 4)] {
        let node = json!({"node_key":key,"node_type":"gemini_env","node_id":id,"provider":"google","weight_tier":weight,"capacity":{"max_concurrency":capacity}});
        pool.members
            .push(serde_json::from_value(node.clone()).unwrap());
        nodes.push(serde_json::from_value(node).unwrap());
        fleet.vms.insert(
            id.to_owned(),
            Arc::new(VmRuntimeRecord {
                vm_id: id.into(),
                node_key: key.into(),
                dataplane: "http_mock".into(),
                account_id: Some(id.into()),
                proxy_url: Some(format!("http://{addr}")),
                schedulable: true,
                ..Default::default()
            }),
        );
    }
    engine.bootstrap(BootstrapRequest {
        controller_epoch: "ep-sticky".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes,
            pools: vec![pool],
            ..Default::default()
        },
        ..Default::default()
    });
    let fleet: Arc<dyn FleetSnapshotStore> = Arc::new(fleet);
    let logs = Arc::new(MockLogSink::default());
    let runner = FailoverRunner::with_config(
        engine.clone(),
        Arc::new(MockAuthStore::default()),
        fleet.clone(),
        logs.clone(),
        Arc::new(NoopPreDispatchGate),
        Arc::new(CragUdsClient::new(
            PathBuf::from("/virtual"),
            fleet,
            Arc::new(StaticLicenseVerifier(CragLicenseVerdict::Allowed)),
        )),
        Arc::new(ApiDirectClient::default()),
        FailoverConfig {
            delivery_mode: SseMode::Realtime,
            max_accounts_per_request: 2,
            max_same_account_retries: 0,
            ..Default::default()
        },
    );
    let run = |id: &str, session: &'static str, result: Option<&str>| {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static(session));
        let path = "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse";
        let mut contents =
            vec![json!({"role":"user","parts":[{"text":if result.is_some(){"tool"}else{id}}]})];
        if let Some(call) = result {
            contents.push(json!({"role":"model","parts":[{"functionCall":{"name":"read","id":call,"args":{}}}]}));
            contents.push(json!({"role":"user","parts":[{"functionResponse":{"name":"read","id":call,"response":{"result":"ok"}}}]}));
        }
        let request=UnifiedRequestContext {
            request_id:id.into(), endpoint_kind:InboundEndpointKind::Gemini{path_and_query:path.into()},method:"POST".into(),path:path.into(),headers,
            raw_body:Bytes::from(json!({"contents":contents,"tools":[{"functionDeclarations":[{"name":"read","parameters":{"type":"object"}}]}]}).to_string()),
            api_key:ApiKeyAuthRecord {id:"key".into(),owner_id:Some("user".into()),role:"user".into(),status:"active".into(),allowed_pool_ids:vec![POOL.into()],rate_multiplier:1.0,..Default::default()},
            client_ip:None,device_id:None,enabled_platforms:EnabledTargetPlatforms::all(),
        };
        let future = runner.execute_unified(request);
        async move {
            match future.await.unwrap() {
                UnifiedExecutionOutcome::Stream(s) => s,
                UnifiedExecutionOutcome::Immediate(r) => panic!("unexpected status {}", r.status),
                _ => panic!("unexpected fallback"),
            }
        }
    };
    let first = run("warm", SESSION, None).await;
    assert_eq!(first.selected_node.as_deref(), Some(HOME));
    collect_rx_bytes(first.body_rx).await;
    let holder = if stand_in {
        Some(
            engine
                .acquire(AcquireRequest {
                    request_id: "holder".into(),
                    attempt_no: 1,
                    origin_pool_id: POOL.into(),
                    model_family: ModelFamily::Gemini,
                    model: "gemini-3-pro".into(),
                    session_id: "busy".into(),
                    api_key_scope: ApiKeyScope {
                        api_key_id: "key".into(),
                        allowed_pool_ids: vec![POOL.into()],
                        allowed_node_keys: vec![HOME.into()],
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let tool = run("tool", SESSION, None).await;
    assert_eq!(tool.selected_node.as_deref(), Some(PEER));
    let bytes = collect_rx_bytes(tool.body_rx).await;
    let call_id = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
        .find_map(|value| {
            value
                .pointer("/candidates/0/content/parts/0/functionCall/id")?
                .as_str()
                .map(str::to_owned)
        })
        .expect("client tool id");
    let query = StickyQuery {
        scope_kind: Some(StickyScopeKind::Session),
        ..Default::default()
    };
    let bindings = engine.query_sticky(&query).bindings;
    assert_eq!(bindings.len(), 1);
    let pin = &bindings[0];
    assert_eq!(pin.node_key, if stand_in { HOME } else { PEER });
    assert_eq!(pin.stood_in, !stand_in);
    if !stand_in {
        let rows = logs.attempts.lock().unwrap();
        assert_eq!(rows[1].upstream_status, Some(504));
        assert_eq!(rows[2].selection_reason.as_deref(), Some("tier_ranked"));
        assert!(
            rows[2]
                .selection_notes_json
                .as_deref()
                .unwrap()
                .contains("explicit_exclude")
        );
    }
    if case == Case::ReturnHome {
        engine.release(ReleaseRequest {
            lease_id: holder.as_ref().unwrap().lease_id.clone(),
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    if case == Case::OtherAccount || case == Case::Reset {
        let key = if case == Case::Reset { HOME } else { PEER };
        engine.update_telemetry(TelemetryBatchRequest {
            nodes: vec![NodeTelemetryUpdate {
                node_key: key.into(),
                schedulable: Some(false),
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    if case == Case::Reset {
        assert_eq!(
            engine
                .delete_sticky(&StickyQuery {
                    record_reset: Some(true),
                    ..query
                })
                .deleted,
            1
        );
    }
    let mut pending = None;
    if case == Case::Duplicate {
        let mut other = run("other", "other-session", None).await;
        while let Some(bytes) = other.body_rx.recv().await {
            if String::from_utf8_lossy(&bytes).contains("functionCall") {
                break;
            }
        }
        pending = Some(other.body_rx);
    }
    let session = if matches!(case, Case::OtherSession | Case::Duplicate) {
        "other-session"
    } else {
        SESSION
    };
    let next = run("next", session, Some(&call_id)).await;
    let node = next.selected_node.unwrap();
    collect_rx_bytes(next.body_rx).await;
    if let Some(rx) = pending {
        release.notify_one();
        collect_rx_bytes(rx).await;
    }
    if case == Case::StandIn {
        engine.release(ReleaseRequest {
            lease_id: holder.unwrap().lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
    }
    server.abort();
    let seen = sent.lock().unwrap();
    let prior = &seen[if stand_in { 1 } else { 2 }];
    let last = seen.last().unwrap();
    let reason = logs
        .attempts
        .lock()
        .unwrap()
        .iter()
        .find(|a| a.request_id == "next")
        .and_then(|a| a.selection_reason.clone());
    let outbound = &last.body["body"]["contents"];
    let call = &outbound[1]["parts"][0]["functionCall"]["id"];
    let result = &outbound[2]["parts"][0]["functionResponse"]["id"];
    eprintln!(
        "CASE {case:?} peer={} reason={reason:?} reset={} same={} client_raw={} sent_raw={} sent_client={} paired={} present={}",
        node == PEER,
        last.reset,
        last.conversation == prior.conversation,
        call_id == raw_id,
        result == raw_id,
        result == call_id,
        call == result,
        result.is_string()
    );
    assert!(prior.reset);
    if matches!(case, Case::Repin | Case::StandIn | Case::LongId) {
        assert_eq!(node, PEER);
        assert_eq!(
            reason.as_deref(),
            Some(if stand_in {
                "session_stand_in_hit"
            } else {
                "session_hit"
            })
        );
        assert_eq!(last.conversation, prior.conversation);
        assert!(!last.reset);
    }
}
