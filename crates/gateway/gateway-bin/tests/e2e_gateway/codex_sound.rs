use super::fixtures::TempDir;
use super::fixtures::http::resp_json_and_status;
use super::fixtures::pg::{TestPg, seed_e2e_pg};
use axum::body::Body;
use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use compact_str::CompactString;
use gateway_bin::{
    DATAPLANE_NODE_TYPES, GatewayConfig, GatewayHttpState, GatewayRole, HandoverCoordinator,
    WiredGatewayRuntime, build_gateway_router,
};
use gateway_store::{CacheInvalidator, DbBackend};
use scheduler_core::{EngineOptions, SchedulerEngine};
use scheduler_proto::{
    BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, NodeType,
    PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
};
use serde_json::{Value, json};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tower::ServiceExt;

const SOUND: &str = "sound_mcp";
const ACCOUNTS: [(&str, Option<&str>); 4] = [
    ("paid-a", Some("plus")),
    ("paid-b", Some("pro")),
    ("free", Some("free")),
    ("unknown", None),
];

fn node(id: &str, plan: Option<&str>) -> BackendNodeConfig {
    BackendNodeConfig {
        node_key: format!("codex_vm:{id}").into(),
        node_type: NodeType::CodexVm,
        node_id: id.into(),
        provider: Provider::Openai,
        protocol: None,
        owner_id: None,
        plan_tier: plan.map(CompactString::from),
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 10,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![],
        capacity: NodeCapacityConfig {
            max_concurrency: 20,
            ..Default::default()
        },
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: vec![],
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
        codex_trust_theta: None,
        codex_plan_kappa: None,
    }
}

/// Bootstraps all four accounts, with only `members` in the pool every key uses.
fn topology(engine: &SchedulerEngine, version: u64, members: &[&str]) {
    let members = members.iter().enumerate().map(|(i, id)| PoolMemberConfig {
        node_key: format!("codex_vm:{id}").into(),
        node_type: NodeType::CodexVm,
        node_id: (*id).into(),
        enabled: true,
        member_role: MemberRole::Active,
        weight_tier_override: None,
        sub_weight_override: None,
        prompt_mask_override: None,
        member_order: i as i32 + 1,
    });
    engine.bootstrap(BootstrapRequest {
        controller_epoch: format!("ep-sound-{version}").into(),
        role: Role::Leader,
        config_version: Some(version),
        config_snapshot: ConfigSnapshot {
            config_version: version,
            nodes: ACCOUNTS.iter().map(|(id, plan)| node(id, *plan)).collect(),
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                members: members.collect(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
}

/// Upstream task `n`.
fn task(n: u32) -> String {
    format!("ag_{n:032x}")
}

/// Sound runs on paid accounts only, is never sent twice, stays with the key and login that
/// started it, and charges a task once.
pub(crate) async fn codex_sound_isolation_single_dispatch_and_charges_e2e() {
    let Some(pg) = TestPg::open("codex_sound").await else {
        return;
    };
    let tmp = TempDir::new("codex-sound");
    let run_dir = tmp.path.join("vms/run");
    let routing_file = tmp.path.join("routing.json");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(tmp.path.join("data")).unwrap();
    fs::write(run_dir.join("codex-shared-kernel.token"), "tok\n").unwrap();
    // 0.02 USD to generate, extending is unpriced.
    let write_routing = |media: Value| {
        let doc = json!({"claude_code_only": false,
            "failover": {"first_byte_timeout_ms": 1500, "max_account_switches": 3},
            "codex": {"media": media, "media_prices": {"sound_generate": 0.02}}});
        fs::write(&routing_file, doc.to_string()).unwrap();
    };
    write_routing(json!({}));
    for (id, plan) in ACCOUNTS {
        // The plan of a login whose usage was never refreshed.
        let vm = json!({"id": id, "account_type": "codex",
            "codex": {"chatgpt_account_id": format!("acct-{id}"), "chatgpt_plan_type": plan}});
        fs::write(tmp.path.join(format!("vms/{id}.json")), vm.to_string()).unwrap();
    }

    // Kernel: the JSON-RPC id picks the reply. (op, account, id) of everything it received.
    type Hits = Arc<Mutex<Vec<(String, String, String)>>>;
    let hits: Hits = Arc::default();
    let has_sound = Arc::new(AtomicBool::new(false));
    // Every account's login; a changed value is another one.
    let binding = Arc::new(AtomicU64::new(7));
    let resume = Arc::new(Notify::new());
    let ops = {
        let (hits, binding, resume) = (hits.clone(), binding.clone(), resume.clone());
        move |Path((account, op)): Path<(String, String)>, Json(envelope): Json<Value>| async move {
            if envelope["binding_generation"] != binding.load(Ordering::SeqCst) {
                let body = json!({"error": {"code": "account_binding_changed"}});
                return (
                    StatusCode::CONFLICT,
                    [("x-kin-upstream-sent", "0")],
                    Json(body),
                );
            }
            let body = &envelope["body"];
            let id = body["id"].as_str().unwrap_or_default().to_owned();
            hits.lock().unwrap().push((op.clone(), account, id.clone()));
            let args = &body["params"]["arguments"];
            let mut status = StatusCode::OK;
            let result = match id.split_once('-').unwrap_or((&id, "")) {
                ("status", code) => {
                    status = StatusCode::from_bytes(code.as_bytes()).unwrap();
                    Value::Null
                }
                ("hang", _) => std::future::pending().await,
                ("drop", _) => panic!("the kernel dies with the request on the wire"),
                ("list", _) => {
                    let name = if op == SOUND {
                        "sound.a"
                    } else {
                        "video_understanding.a"
                    };
                    json!({"tools": [{"name": name}]})
                }
                ("task", n) => json!({"structuredContent": {"task_id": task(n.parse().unwrap())}}),
                ("slow", n) => {
                    resume.notified().await;
                    json!({"structuredContent": {"task_id": task(n.parse().unwrap())}})
                }
                ("same", _) => json!({"content": [
                    {"type": "resource_link", "uri": "sediment://file_wav",
                     "_meta": {"openai/downloadUrl": "https://blob.invalid/wav?sig=s"}},
                    {"type": "text", "text": format!("Task ID: {}", args["retry_task_id"].as_str().unwrap())}]}),
                ("refused", n) => json!({"isError": true,
                    "structuredContent": {"task_id": task(n.parse().unwrap())}}),
                _ => json!({"content": []}),
            };
            let file = if op == "sound_create" {
                "file_dat"
            } else {
                "file_mp4"
            };
            let reply = match op.as_str() {
                "video_create" | "sound_create" => {
                    json!({"file_id": file, "upload_url": "https://blob.invalid/put?sig=s"})
                }
                "video_confirm" => json!({"status": "success", "download_url":
                    format!("https://blob.invalid/{}?sig=s", body["file_id"].as_str().unwrap())}),
                _ => json!({"jsonrpc": "2.0", "id": body["id"], "result": result}),
            };
            (status, [("x-kin-upstream-sent", "1")], Json(reply))
        }
    };
    let describe = {
        let has_sound = has_sound.clone();
        move || async move {
            let mut caps = vec!["responses", "video_files_v1", "video_mcp_v1"];
            if has_sound.load(Ordering::SeqCst) {
                caps.push("sound_mcp_v1");
            }
            Json(json!({"abi": 2, "kernel": "kin-codex-kernel", "capabilities": caps}))
        }
    };
    let accounts = {
        let binding = binding.clone();
        move || async move {
            let binding = binding.load(Ordering::SeqCst);
            let rows = ACCOUNTS.map(
                |(id, _)| json!({"ref": id, "env_generation": 1, "binding_generation": binding}),
            );
            Json(json!({ "accounts": rows }))
        }
    };
    let kernel = Router::new()
        .route("/internal/v1/describe", get(describe))
        .route("/internal/v1/accounts", get(accounts))
        .route("/internal/v1/accounts/{acct}/ops/{op}", post(ops));
    let listener =
        tokio::net::UnixListener::bind(run_dir.join("codex-shared-kernel.sock")).unwrap();
    let kernel = tokio::spawn(async move { axum::serve(listener, kernel).await });

    let (key, other) = ("sk-sound", "sk-sound-other");
    seed_e2e_pg(&pg.pool, key, "http://127.0.0.1:1").await;
    let db = pg.pool.get().await.unwrap();
    db.batch_execute(
        "DELETE FROM api_key_pool_bindings;
         UPDATE groups SET rate_multiplier=1.5;
         UPDATE api_keys SET quota=10, quota_requests=50, group_type='openai';",
    )
    .await
    .unwrap();
    let secret = gateway_store::resolve_api_key_hash_secret(None);
    db.execute(
        "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id, group_type)
         VALUES ('ak_other', 'other', 'sk-other-redacted', $1, 'active', 4, 1, 'openai')",
        &[&gateway_store::hmac_sha256_hex(
            secret.as_bytes(),
            other.as_bytes(),
        )],
    )
    .await
    .unwrap();

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.set_dataplane_owned_node_types(&DATAPLANE_NODE_TYPES);
    let cfg = GatewayConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.join("data"),
        routing_file: routing_file.clone(),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        external_topology: true,
        ..Default::default()
    };
    let mut wired = WiredGatewayRuntime::open(&cfg, Arc::clone(&engine))
        .await
        .unwrap();
    wired.stop_background_jobs();
    wired.store.runtime_view.refresh_files_now();
    topology(&engine, 1, &["free", "unknown", "paid-a", "paid-b"]);
    let app = build_gateway_router(GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(wired.dataplane.clone()),
    ));

    let send = |key: &'static str, path: &str, body: Value| {
        let request = Request::post(format!("/v1/openai/backend-api/{path}"))
            .header("x-api-key", key)
            .header("x-kin-log", "debug")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move {
            let (status, _, body) = resp_json_and_status(app.oneshot(request).await.unwrap()).await;
            (status.as_u16(), body)
        }
    };
    let mcp = |key: &'static str, body: Value| send(key, "ps/mcp", body);
    let method = |id: &str, method: &str| json!({"jsonrpc": "2.0", "id": id, "method": method});
    let tool = |id: &str, name: &str, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}})
    };
    let generate = |id: &str| {
        let args = json!({"caption": {"description": "rain"}, "seconds": 1});
        tool(id, "sound.generate_audio", args)
    };
    let retry = |id: &str, n: u32| {
        let args = json!({"caption": {"description": "rain"}, "seconds": 1,
            "retry_task_id": task(n)});
        tool(id, "sound.generate_audio", args)
    };
    let extend = |id: &str, source: Value| tool(id, "sound.extend_audio", source);
    let voice = || json!({"voice_id": "voice_public"});
    let url = |file: &str| format!("https://blob.invalid/{file}?sig=s");
    let source = |file: &str| json!({"source_state": {"file_id": file, "download_url": url(file)}});
    let result = |id: &str, n: u32| tool(id, "sound.get_audio_result", json!({"task_id": task(n)}));
    let voices = |id: &str| tool(id, "sound.list_voices", json!({"source": "voicecaster"}));
    let upload_dat = || {
        json!({"file_name": "a.dat", "file_size": 9, "use_case": "codex",
            "codex_connector_id": "connector_openai_audiogen", "codex_action_name": "extend_audio"})
    };
    let sent = || hits.lock().unwrap().len();
    let since = |from: usize| hits.lock().unwrap()[from..].to_vec();
    let code = |reply: &(u16, Value)| {
        let code = reply.1["error"]["code"].as_str().unwrap_or_default();
        (reply.0, code.to_owned())
    };
    let refused = |status: u16, code: &str| (status, code.to_owned());
    let set_media = |media: Value| {
        write_routing(media);
        wired.store.runtime_view.refresh_files_now();
    };
    let usage = || async {
        wired.flush_scheduler_and_observability().await;
        let row = db
            .query_one(
                "SELECT quota_requests_used, quota_used,
                        (SELECT count(*) FROM request_quota_holds WHERE terminal_delta IS NULL)
                 FROM api_keys WHERE id='ak_e2e_1'",
                &[],
            )
            .await
            .unwrap();
        (
            row.get::<_, i64>(0),
            (row.get::<_, f64>(1) * 1e6).round() / 1e6,
            row.get::<_, i64>(2),
        )
    };
    // Charges and refunds settle in the background.
    let settles_at = |requests: i64, usd: f64| async move {
        let want = (requests, usd, 0);
        let mut seen = usage().await;
        for _ in 0..100 {
            if seen == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            seen = usage().await;
        }
        assert_eq!(seen, want, "(requests, usd, held)");
    };

    // 1. Off by default: not listed, and nothing Sound reaches the kernel.
    let (status, list) = mcp(key, method("list-1", "tools/list")).await;
    assert_eq!((status, list["id"].as_str()), (200, Some("list-1")));
    assert_eq!(
        list["result"]["tools"],
        json!([{"name": "video_understanding.a"}])
    );
    let before = sent();
    for (path, body) in [
        ("ps/mcp", generate("off")),
        ("ps/mcp", voices("off")),
        ("ps/mcp", result("off", 1)),
        ("files", upload_dat()),
    ] {
        assert_eq!(
            code(&send(key, path, body).await),
            refused(403, "codex_sound_disabled")
        );
    }
    assert_eq!(sent(), before);

    // 2. A kernel without Sound: 501 for Sound alone, video goes on.
    set_media(json!({"sound": true}));
    for (path, body) in [("ps/mcp", generate("old")), ("files", upload_dat())] {
        assert_eq!(
            code(&send(key, path, body).await),
            refused(501, "codex_kernel_capability_unsupported")
        );
    }
    let (status, list) = mcp(key, method("list-2", "tools/list")).await;
    assert_eq!(
        (status, &list["result"]["tools"]),
        (200, &json!([{"name": "video_understanding.a"}]))
    );
    has_sound.store(true, Ordering::SeqCst);
    let client = wired.dataplane.failover.codex_client();
    client.invalidate_capability_cache();

    // Both on: one list. Either alone: that kind.
    let (_, list) = mcp(key, method("list-3", "tools/list")).await;
    assert_eq!(
        list["result"]["tools"],
        json!([{"name": "video_understanding.a"}, {"name": "sound.a"}])
    );
    set_media(json!({"sound": true, "video": false}));
    let (_, list) = mcp(key, method("list-4", "tools/list")).await;
    assert_eq!(list["result"]["tools"], json!([{"name": "sound.a"}]));
    assert_eq!(mcp(key, method("start", "initialize")).await.0, 200);
    let view = |file: &str| {
        let args = json!({"source_ref": format!("sediment://{file}")});
        tool("view", "video_understanding.video_view", args)
    };
    assert_eq!(
        code(&mcp(key, view("file_mp4")).await),
        refused(403, "codex_video_disabled")
    );
    set_media(json!({"sound": true}));
    settles_at(0, 0.0).await;

    // 4. Making audio is sent once, whatever happens; nothing is charged for a failure.
    let extend_voice = |id: &str| extend(id, voice());
    for body in [&generate as &dyn Fn(&str) -> Value, &extend_voice] {
        for (id, want) in [
            ("status-429", refused(429, "sound_request_failed")),
            ("status-500", refused(500, "sound_request_failed")),
            ("status-503", refused(503, "sound_request_failed")),
            ("hang", refused(504, "worker_timeout")),
            ("drop", refused(502, "upstream_transport")),
        ] {
            let before = sent();
            assert_eq!(code(&mcp(key, body(id)).await), want, "{id}");
            assert_eq!(since(before).len(), 1, "{id} was sent again");
        }
    }
    // The other tools may move on, but never to an account that is not known to be paid.
    let before = sent();
    assert_eq!(mcp(key, voices("status-500")).await.0, 500);
    let mut tried: Vec<_> = since(before).into_iter().map(|hit| hit.1).collect();
    tried.sort();
    assert_eq!(tried, ["paid-a", "paid-b"]);
    settles_at(0, 0.0).await;

    // A tool that refuses starts no task, even if it names one.
    let (status, reply) = mcp(key, generate("refused-9")).await;
    assert_eq!((status, &reply["result"]["isError"]), (200, &json!(true)));
    assert_eq!(
        code(&mcp(key, result("poll", 9)).await),
        refused(404, "sound_task_unavailable")
    );
    settles_at(0, 0.0).await;

    // 8. 0.02 USD at 1.5 once per task: polling and a retry that returns it are free.
    assert_eq!(mcp(key, generate("task-1")).await.0, 200);
    settles_at(1, 0.03).await;
    let owner = hits.lock().unwrap().last().unwrap().1.clone();
    let before = sent();
    for body in [result("poll", 1), retry("task-1", 1), retry("same", 1)] {
        assert_eq!(mcp(key, body).await.0, 200);
    }
    assert!(since(before).iter().all(|hit| hit.1 == owner));
    settles_at(1, 0.03).await;
    // A retry that starts another task is a new one.
    assert_eq!(mcp(key, retry("task-2", 1)).await.0, 200);
    settles_at(2, 0.06).await;
    // Unpriced, extending still uses a request.
    assert_eq!(mcp(key, extend("task-3", voice())).await.0, 200);
    settles_at(3, 0.06).await;

    // The client leaves before the reply: no charge, so a retry of that task pays for it.
    let leave = |body: Value| {
        let id = body["id"].as_str().unwrap().to_owned();
        let leaving = tokio::spawn(mcp(key, body));
        let (hits, resume) = (&hits, &resume);
        async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !hits.lock().unwrap().iter().any(|hit| hit.2 == id) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the call reaches the kernel");
            leaving.abort();
            let _ = leaving.await;
            resume.notify_one();
        }
    };
    leave(retry("slow-4", 1)).await;
    settles_at(3, 0.06).await;
    let mut polled = 0;
    for _ in 0..100 {
        polled = mcp(key, result("poll", 4)).await.0;
        if polled == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(polled, 200, "the task is kept");
    assert_eq!(mcp(key, retry("same", 4)).await.0, 200);
    settles_at(4, 0.09).await;
    assert_eq!(mcp(key, retry("same", 4)).await.0, 200);
    settles_at(4, 0.09).await;

    // Only the task named in `retry_task_id` is free. A paid one that turns up in the reply to a
    // new call, or to the retry of another task, is charged.
    assert_eq!(mcp(key, generate("task-1")).await.0, 200);
    settles_at(5, 0.12).await;
    assert_eq!(mcp(key, retry("task-1", 2)).await.0, 200);
    settles_at(6, 0.15).await;
    // Leaving such a call takes nothing back from what was paid before.
    leave(generate("slow-1")).await;
    settles_at(6, 0.15).await;
    let left = "SELECT count(*) FROM usage_logs WHERE status=499";
    for _ in 0..100 {
        let _ = wired.store.logs.flush_one_batch().await;
        if db.query_one(left, &[]).await.unwrap().get::<_, i64>(0) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(mcp(key, retry("same", 1)).await.0, 200);
    settles_at(6, 0.15).await;

    // 5, 7. Files: each kind with its own tools, once confirmed, by its key.
    assert_eq!(send(key, "files", upload_dat()).await.0, 200);
    let mp4 = json!({"file_name": "a.mp4", "file_size": 9, "use_case": "codex"});
    assert_eq!(send(key, "files", mp4).await.0, 200);
    let before = sent();
    assert_eq!(
        code(&mcp(key, extend("early", source("file_dat"))).await),
        refused(404, "sound_file_unavailable")
    );
    for file in ["file_dat", "file_mp4"] {
        let path = format!("files/{file}/uploaded");
        assert_eq!(send(other, &path, json!({})).await.0, 404);
        assert_eq!(send(key, &path, json!({})).await.0, 200);
    }
    assert_eq!(sent(), before + 2);
    let wrong_url = json!({"source_state": {"file_id": "file_dat", "download_url": "https://x"}});
    for (key, body, want) in [
        (
            key,
            extend("mix", source("file_mp4")),
            "sound_file_unavailable",
        ),
        (key, view("file_dat"), "video_file_unavailable"),
        (key, extend("url", wrong_url), "sound_file_unavailable"),
        (
            other,
            extend("steal", source("file_dat")),
            "sound_file_unavailable",
        ),
        (
            other,
            extend("steal", source("file_none")),
            "sound_file_unavailable",
        ),
    ] {
        assert_eq!(
            code(&mcp(key, body.clone()).await),
            refused(404, want),
            "{body}"
        );
    }
    // Another key's task and one that never was look the same.
    let mut foreign = mcp(other, result("poll", 1)).await;
    let mut missing = mcp(other, result("poll", 999)).await;
    assert_eq!(code(&foreign), refused(404, "sound_task_unavailable"));
    for reply in [&mut foreign, &mut missing] {
        reply.1["error"]["request_id"].take();
    }
    assert_eq!(foreign, missing);
    assert_eq!(
        code(&mcp(other, retry("same", 1)).await),
        refused(404, "sound_task_unavailable")
    );
    assert_eq!(sent(), before + 2);
    assert_eq!(mcp(key, view("file_mp4")).await.0, 200);
    assert_eq!(mcp(key, extend("task-5", source("file_dat"))).await.0, 200);
    settles_at(8, 0.15).await;

    // A key that used up its quota still collects what it paid for, and nothing else.
    let set_key = |columns: &'static str| {
        let (db, cache) = (&db, &wired.store.cache);
        async move {
            let sql = format!("UPDATE api_keys SET {columns} WHERE id='ak_e2e_1'");
            db.batch_execute(&sql).await.unwrap();
            cache.invalidate_prefixes(&["apikey:".into()], Some("sound"));
        }
    };
    assert_eq!(mcp(other, generate("task-20")).await.0, 200);
    let unavailable = || refused(404, "sound_task_unavailable");
    for (used_up, want) in [
        ("quota=quota_used", "quota_exhausted"),
        (
            "quota=10, quota_requests=quota_requests_used",
            "api_key_quota_exhausted",
        ),
    ] {
        set_key(used_up).await;
        assert_eq!(code(&mcp(key, generate("broke")).await), refused(429, want));
        assert_eq!(mcp(key, result("poll", 1)).await.0, 200);
        // Another key's task, and one nobody has.
        let before = sent();
        for n in [20, 999] {
            assert_eq!(code(&mcp(key, result("poll", n)).await), unavailable());
        }
        assert_eq!(sent(), before, "{used_up}");
    }
    let before = sent();
    for body in [
        generate("broke"),
        voices("broke"),
        method("ping", "ping"),
        method("list-5", "tools/list"),
    ] {
        assert_eq!(
            code(&mcp(key, body).await),
            refused(429, "api_key_quota_exhausted")
        );
    }
    assert_eq!(
        code(&mcp(other, result("poll", 1)).await),
        refused(404, "sound_task_unavailable")
    );
    // Marked as used up, a key is reported so before its expiry is looked at.
    set_key("status='quota_exhausted'").await;
    assert_eq!(mcp(key, result("poll", 1)).await.0, 200);
    let before = before + 1;
    set_key("expires_at='2020-01-01T00:00:00.000Z'").await;
    for status in ["status='quota_exhausted'", "status='active'"] {
        set_key(status).await;
        assert_eq!(
            code(&mcp(key, result("poll", 1)).await),
            refused(403, "api_key_expired")
        );
    }
    set_key("expires_at=NULL, status='disabled'").await;
    assert_eq!(
        code(&mcp(key, result("poll", 1)).await),
        refused(403, "api_key_disabled")
    );
    // One request a minute. The minute may turn once in between.
    set_key("status='active', rpm=1").await;
    let mut limited = Vec::new();
    for _ in 0..3 {
        limited.push(code(&mcp(key, result("poll", 999)).await));
    }
    assert_eq!(limited[0], unavailable());
    assert!(
        limited.contains(&refused(429, "api_key_rate_limit")),
        "{limited:?}"
    );
    assert_eq!(sent(), before);
    set_key("rpm=0, quota_requests=50").await;

    // 6. The slots switch logins: what the old one made is gone.
    binding.fetch_add(1, Ordering::SeqCst);
    let before = sent();
    for (body, want) in [
        (result("poll", 1), "sound_task_unavailable"),
        (retry("same", 1), "sound_task_unavailable"),
        (extend("old", source("file_dat")), "sound_file_unavailable"),
    ] {
        assert_eq!(code(&mcp(key, body).await), refused(404, want));
    }
    assert_eq!(sent(), before);
    assert_eq!(mcp(key, generate("task-6")).await.0, 200);
    settles_at(9, 0.18).await;

    // A rejected login cools the account, and still sends nothing twice.
    let before = sent();
    assert_eq!(
        code(&mcp(key, generate("status-401")).await),
        refused(502, "sound_request_failed")
    );
    assert_eq!(sent(), before + 1);

    // 3. Free and unknown accounts were in the pool all along.
    let sound = |hit: &(String, String, String)| hit.0.starts_with("sound");
    let used = since(0);
    let used: Vec<_> = used.iter().filter(|hit| sound(hit)).collect();
    assert!(used.len() > 20);
    assert!(used.iter().all(|hit| hit.1.starts_with("paid")), "{used:?}");
    // With only those left, Sound says so and video still works.
    topology(&engine, 2, &["free", "unknown"]);
    let before = sent();
    for (path, body) in [
        ("ps/mcp", generate("poor")),
        ("ps/mcp", voices("poor")),
        ("files", upload_dat()),
    ] {
        assert_eq!(
            code(&send(key, path, body).await),
            refused(503, "sound_account_unavailable")
        );
    }
    assert_eq!(sent(), before);
    let (_, list) = mcp(key, method("list-6", "tools/list")).await;
    assert_eq!(
        list["result"]["tools"],
        json!([{"name": "video_understanding.a"}])
    );

    // Rows: one channel, the tool as model, no signed URL anywhere.
    let mut rows = Vec::new();
    for _ in 0..100 {
        let _ = wired.store.logs.flush_one_batch().await;
        rows = db
            .query(
                "SELECT model, status, error_code, sum(total_cost), sum(actual_cost), count(*)
                 FROM usage_logs
                 WHERE via='codex-sound' AND protocol='openai.sound'
                   AND price_source='media_per_call' AND (status<300 OR status=499)
                 GROUP BY 1, 2, 3 ORDER BY 1, 2",
                &[],
            )
            .await
            .unwrap();
        if rows.len() == 8 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let round = |usd: f64| (usd * 1e6).round() / 1e6;
    let seen: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                row.get::<_, i32>(1),
                row.get::<_, Option<String>>(2),
                round(row.get(3)),
                round(row.get(4)),
                row.get::<_, i64>(5),
            )
        })
        .collect();
    let want: Vec<_> = [
        ("files.confirm", 200, None, 0.0, 0.0, 1),
        ("files.create", 200, None, 0.0, 0.0, 1),
        ("sound.extend_audio", 200, None, 0.0, 0.0, 2),
        // Seven charged calls, four free retries.
        ("sound.generate_audio", 200, None, 0.14, 0.21, 11),
        (
            "sound.generate_audio",
            499,
            Some("client_cancelled"),
            0.0,
            0.0,
            2,
        ),
        ("sound.get_audio_result", 200, None, 0.0, 0.0, 5),
        ("sound.initialize", 200, None, 0.0, 0.0, 1),
        ("sound.tools_list", 200, None, 0.0, 0.0, 1),
    ]
    .into_iter()
    .map(|(model, status, code, total, actual, n)| {
        let code: Option<&str> = code;
        (
            model.to_owned(),
            status,
            code.map(str::to_owned),
            total,
            actual,
            n,
        )
    })
    .collect();
    assert_eq!(seen, want);
    for record in db
        .query(
            "SELECT to_jsonb(u)::text FROM usage_logs u
             UNION ALL SELECT record_json FROM request_log_debug",
            &[],
        )
        .await
        .unwrap()
    {
        let record: &str = record.get(0);
        assert!(!record.contains("blob.invalid"), "{record}");
    }

    kernel.abort();
    drop(db);
    pg.cleanup().await;
}
