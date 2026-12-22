use super::tests::{DISPATCH_TOKEN, dispatch_store, test_pg_url};
use super::*;
use vm2_panel::services::{NoSlots, PanelData};
use vm2_panel::state::PanelStateBuilder;
use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers};

fn runtime(store: Vm2Store, panel: Router) -> IntegrationRuntime {
    let mode = Arc::new(AfoBackendModeStore::new(
        None,
        Arc::new(|_| None),
        Arc::new(now_ms),
    ));
    IntegrationRuntime::new(store, mode, panel, None)
}

async fn send(
    rt: &IntegrationRuntime,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("{INTEGRATION_PREFIX}/{path}"))
        .header("x-integration-token", DISPATCH_TOKEN)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = rt.dispatch(request).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn api_key_create_forwards_pool_binding_fields_and_rejects_plaintext() {
    let input = json!({"pool_binding_mode":"strict_pool","default_pool_id":"p1","allowed_pool_ids":["p1"],
        "vm_pool_id":"old","access_mode":"scoped","platforms":["google"],"note":"ok","group_id":"g",
        "default_concurrency":4,"device_id_trust":"trusted","key_mode":"standard"});
    assert_eq!(
        sanitize_api_key_write_body(&input, true, false, None).unwrap(),
        input
    );
    for field in ["key", "custom_key"] {
        for create in [true, false] {
            assert_eq!(
                sanitize_api_key_write_body(&json!({field:"plaintext"}), create, true, None)
                    .unwrap_err()
                    .code,
                "custom_key_forbidden"
            );
        }
    }
    for create in [true, false] {
        let safe = sanitize_api_key_write_body(
            &json!({"extension_only":"x","unknown":1}),
            create,
            true,
            None,
        )
        .unwrap();
        assert_eq!(safe, json!({}));
    }
}

#[test]
fn api_key_create_pool_only_platform_key_passes_scoped_assert() {
    for body in [
        json!({"default_pool_id":"pool-a"}),
        json!({"vm_pool_id":"pool-a"}),
        json!({"group_type":"openai","allowed_pool_ids":["pool-a"]}),
        json!({"access_mode":"scoped","platforms":["openai"]}),
        json!({"access_mode":"scoped","allowed_pool_ids":["pool-a"]}),
    ] {
        assert_eq!(
            sanitize_api_key_write_body(&body, true, false, None).unwrap(),
            body
        );
    }
}

#[test]
fn api_key_patch_clearing_pool_cannot_widen_scope() {
    let key = json!({"group_type":"openai","permission_tier":"platform","vm_pool_id":"p1","default_pool_id":"p1","allowed_pool_ids":["p1"]});
    for patch in [
        json!({"vm_pool_id":null}),
        json!({"default_pool_id":null,"allowed_pool_ids":[]}),
        json!({"access_mode":"all"}),
    ] {
        assert!(
            sanitize_api_key_write_body(&patch, false, false, Some(&key)).is_err(),
            "{patch}"
        );
    }
    let scoped = json!({"access_mode":"scoped","group_type":"all","allowed_pool_ids":["p1"]});
    assert!(
        sanitize_api_key_write_body(&json!({"name":"ok"}), false, false, Some(&scoped)).is_ok()
    );
    assert!(
        sanitize_api_key_write_body(&json!({"allowed_pool_ids":[]}), false, false, Some(&scoped))
            .is_err()
    );
    assert!(
        sanitize_api_key_write_body(
            &json!({"pool_binding_mode":"strict_pool"}),
            true,
            false,
            None
        )
        .is_err()
    );
}

#[test]
fn api_key_image_only_via_integration_requires_keys_write() {
    let input = json!({"key_mode":"image_only","pool_binding_mode":"strict_pool","allowed_pool_ids":["p1"],"default_pool_id":"p1","image_billing":{"models":[]}});
    assert_eq!(
        sanitize_api_key_write_body(&input, true, false, None).unwrap(),
        input
    );
    for (method, suffix) in [
        (HttpMethod::POST, ""),
        (HttpMethod::PATCH, "/id"),
        (HttpMethod::DELETE, "/id"),
    ] {
        let Some(MatchedRoute::Delegate { scopes, .. }) =
            match_integration_route(&method, &format!("{INTEGRATION_PREFIX}/api-keys{suffix}"))
        else {
            panic!("missing key route")
        };
        assert!(scopes.contains(&"keys:write"));
    }
}

#[test]
fn route_table_matches_contracts() {
    let manifest = crate::route_manifest::RouteManifest::embedded();
    let mut seen = BTreeSet::new();
    for route in manifest
        .entries()
        .iter()
        .filter(|r| r.path.starts_with("/api/integration/v1/"))
    {
        assert_eq!(route.group, "integration");
        assert!(seen.insert((&route.method, &route.path)));
        let path = route
            .path
            .replace(":id", "resource-1")
            .replace(":keyId", "key-1")
            .replace(":runId", "run-1");
        let method = HttpMethod::from_bytes(route.method.as_bytes()).unwrap();
        let matched = match_integration_route(&method, &path)
            .unwrap_or_else(|| panic!("missing {method} {path}"));
        if path.contains("/pools") || path.ends_with("/cluster/nodes") {
            let MatchedRoute::Delegate {
                panel_path, scopes, ..
            } = matched
            else {
                panic!("expected delegated route")
            };
            assert_eq!(panel_path, path.replace(INTEGRATION_PREFIX, "/api/panel"));
            assert!(scopes.contains(&if method == HttpMethod::GET {
                "vms:read"
            } else {
                "vms:write"
            }));
            assert!(
                manifest
                    .entries()
                    .iter()
                    .any(|entry| entry.method == route.method
                        && entry.path == route.path.replace(INTEGRATION_PREFIX, "/api/panel"))
            );
        }
    }
    assert_eq!(seen.len(), 81);
    for (method, tail) in [
        (HttpMethod::POST, "cluster/nodes"),
        (HttpMethod::GET, "cluster/nodes/id"),
        (HttpMethod::DELETE, "pools/id/members"),
        (HttpMethod::POST, "api-keys/id/reveal"),
    ] {
        assert!(
            match_integration_route(&method, &format!("{INTEGRATION_PREFIX}/{tail}")).is_none()
        );
    }
}

#[tokio::test]
async fn vm_create_zone_vm_patch_user_id_gemini_supplier_and_unknown_field_contracts() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "forward").await;
    let panel = Router::new().fallback(|axum::Json(body): axum::Json<Value>| async move {
        axum::Json(json!({"ok":true,"data":body}))
    });
    let rt = runtime(store, panel);
    for (method, path, expected) in [
        (
            "POST",
            "vms",
            json!({"computer_os":"linux","computer_source":"user_db","computer_db_id":"c","computer_spec_id":"s","node_id":"n","machine_profile_mode":"auto","enable_3os":true,"machine_profile_opt_in":true,"proxy_cli_enabled":true,"desktop":true,"activate":false,"geo":{},"zone":"eu"}),
        ),
        ("POST", "vms", json!({"zone":"eu","region":"us"})),
        (
            "PATCH",
            "vms/slot",
            json!({"user_id":"u","owner_user_id":"older","session_slots":2,"max_primary_sessions":1,"max_subagents_per_session":3,"quota_override":{},"auth_scheme":"oauth","inference_engine":"a","persona_preset":"p","prompt_mask_override":false,"dataplane":"rust","crag_kernel_version":"1","active_hours":{},"timezone":"UTC","timezone_follow_proxy":true,"subscription_expires_at":null,"memory":2,"machine":{"memory":2}}),
        ),
        ("PATCH", "vms/slot/supplier", json!({"supplier_id":"s"})),
        (
            "PATCH",
            "gemini/environments/g",
            json!({"weight":2,"computer_profile":{},"subscription_expires_at":null,"supplier":"s","supplier_id":"i","supplier_name":"a","supplier_email":"e","supplier_tier":"b","external_source":"manual"}),
        ),
        (
            "PATCH",
            "api-endpoints/e",
            json!({"name":"endpoint","supplier_id":"s"}),
        ),
    ] {
        let mut input = expected.clone();
        input["unknown"] = json!(1);
        let (status, resp) = send(&rt, method, path, input).await;
        assert_eq!(status, StatusCode::OK, "{path}: {resp}");
        assert_eq!(resp["data"], expected, "{path}");
    }
    cleanup.await;
}

#[tokio::test]
async fn api_key_default_pool_access_mode_quota_requests_rpm_precedence_and_get_patch_noop() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "priority").await;
    let conn = pool.get().await.unwrap();
    let now = vm2_panel::jscompat_local::iso_from_ms(store.now_ms());
    conn.execute("INSERT INTO scheduler_pools(id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('pool-strict-1','pool-strict-1','Pool','',1,'mixed',$1,$1)",&[&now]).await.unwrap();
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .data(PanelData::new(store.clone(), Arc::new(NoSlots)))
    .build();
    let rt = runtime(store, vm2_panel::app::panel_app(state));
    let (status,body)=send(&rt,"POST","api-keys",json!({"name":"precedence","pool_binding_mode":"strict_pool","default_pool_id":"pool-strict-1","vm_pool_id":"ignored","quota_requests":12,"quota":20,"rpm":23,"rate_limit_rpm":40})).await;
    assert_eq!(status, StatusCode::CREATED, "{}", body["error"]);
    let id = body["data"]["id"].as_str().unwrap();
    let row = || {
        conn.query_one(
            "SELECT to_jsonb(k) FROM api_keys k WHERE name='precedence'",
            &[],
        )
    };
    let before: Value = row().await.unwrap().get(0);
    assert_eq!(before["default_pool_id"], "pool-strict-1");
    assert_eq!(before["quota_requests"], 12);
    assert_eq!(before["rpm"], 23);
    let (_, list) = send(&rt, "GET", "api-keys", Value::Null).await;
    let item = list["data"]["items"][0].clone();
    assert_eq!(item["id"], id);
    let (status, patched) = send(&rt, "PATCH", &format!("api-keys/{id}"), item).await;
    assert_eq!(status, StatusCode::OK, "{}", patched["error"]);
    let after: Value = row().await.unwrap().get(0);
    assert!(before == after, "GET -> PATCH changed the persisted row");
    let (status,body)=send(&rt,"POST","api-keys",json!({"name":"scoped","access_mode":"scoped","platforms":["openai"],"pool_binding_mode":"legacy_scope","vm_pool_id":"ignored"})).await;
    assert_eq!(status, StatusCode::CREATED, "{}", body["error"]);
    assert_eq!(body["data"]["access_mode"], "scoped");
    assert!(body["data"]["vm_pool_id"].is_null());
    drop(conn);
    cleanup.await;
}

#[tokio::test]
async fn vm_gemini_and_endpoint_get_then_patch_roundtrip_is_noop() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "roundtrip").await;
    let writes = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let panel=Router::new().fallback(move |req:Request<Body>| {
        if req.method()!=HttpMethod::GET {count.fetch_add(1,Ordering::Relaxed);}
        let data=match req.uri().path() {
            "/api/panel/vms"=>json!({"vms":[{"id":"a","machine":{"memory":2048},"owner_user_id":"u","status":"running"}]}),
            "/api/panel/gemini"=>json!({"environments":[{"id":"a","weight":10,"computer_profile":{},"supplier_id":"s"}]}),
            "/api/panel/api-endpoints"=>json!({"items":[{"id":"a","models":["m"],"api_key_entries":[{"id":"k","api_key":"secret"}]}]}),
            _=>Value::Null,
        };
        async move {axum::Json(json!({"ok":true,"data":data}))}
    });
    let rt = runtime(store, panel);
    for (path, field) in [
        ("vms", "vms"),
        ("gemini/environments", "environments"),
        ("api-endpoints", "items"),
    ] {
        let (_, list) = send(&rt, "GET", path, Value::Null).await;
        let item = list["data"][field][0].clone();
        assert_eq!(item["id"], "a");
        let (status, reply) = send(&rt, "PATCH", &format!("{path}/a"), item.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"], item);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
    }
    send(&rt, "PATCH", "vms/a", json!({"id":"a","name":"changed"})).await;
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    cleanup.await;
}
