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

async fn set_scopes(store: &Vm2Store, scopes: &[&str]) {
    let mut tokens = store
        .settings()
        .get(INTEGRATION_TOKENS_KEY)
        .await
        .unwrap()
        .unwrap();
    tokens[0]["scopes"] = json!(scopes);
    store
        .settings()
        .set(INTEGRATION_TOKENS_KEY, &tokens)
        .await
        .unwrap();
}

fn key_panel(store: &Vm2Store) -> Router {
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .data(PanelData::new(store.clone(), Arc::new(NoSlots)))
    .build();
    vm2_panel::app::panel_app(state)
}

async fn send(
    rt: &IntegrationRuntime,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    send_with_version(rt, method, path, body, None).await
}

async fn send_with_version(
    rt: &IntegrationRuntime,
    method: &str,
    path: &str,
    body: Value,
    version: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{INTEGRATION_PREFIX}/{path}"))
        .header("x-integration-token", DISPATCH_TOKEN)
        .header("content-type", "application/json");
    if let Some(v) = version {
        request = request.header(header::IF_MATCH, v);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = rt.dispatch(request).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn api_key_create_forwards_pool_binding_fields_and_rejects_plaintext() {
    let input = json!({"pool_binding_mode":"strict_pool","default_pool_id":"p1","allowed_pool_ids":["p1"],
        "vm_pool_id":"old","access_mode":"scoped","platforms":["google"],"group_id":"g",
        "max_concurrency":4,"device_id_trust":"trusted","key_mode":"standard"});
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
        assert_eq!(
            sanitize_api_key_write_body(&json!({"note":"unsupported"}), create, true, None)
                .unwrap_err()
                .code,
            "unsupported_field"
        );
        assert_eq!(
            sanitize_api_key_write_body(
                &json!({"max_concurrency":3,"default_concurrency":7}),
                create,
                true,
                None
            )
            .unwrap(),
            json!({"max_concurrency":3})
        );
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
fn reserved_owners_are_never_tenant_scope() {
    for reserved in [
        gateway_store::PLATFORM_OWNER_SENTINEL,
        gateway_store::UNOWNED_DENY_SENTINEL,
        gateway_store::NO_ELIGIBLE_NODE_SENTINEL,
    ] {
        for owner in [
            format!(" {reserved} "),
            format!("\u{0085}{reserved}"),
            format!("\u{feff}\u{0085}\u{feff}{reserved}\u{85}\u{feff}"),
        ] {
            let body = json!({"owner_id":owner,"access_mode":"all"});
            let array_body = json!({"owner_id":[owner],"access_mode":"all"});
            for global in [true, false] {
                assert_eq!(
                    sanitize_api_key_write_body(&array_body, true, global, None)
                        .unwrap_err()
                        .status,
                    StatusCode::FORBIDDEN
                );
                assert_eq!(
                    sanitize_api_key_write_body(&body, true, global, None)
                        .unwrap_err()
                        .status,
                    StatusCode::FORBIDDEN
                );
            }
            assert!(
                sanitize_api_key_write_body(&json!({"name":"rename"}), false, false, Some(&body))
                    .is_err()
            );
        }
    }
    assert_eq!(
        sanitize_api_key_write_body(
            &json!({"owner_id":"\u{85}tenant\u{feff}","access_mode":"all"}),
            true,
            false,
            None
        )
        .unwrap()["owner_id"],
        "tenant"
    );
    assert!(
        sanitize_api_key_write_body(
            &json!({"owner_id":"\u{85}","access_mode":"all"}),
            true,
            false,
            None
        )
        .is_err()
    );
    assert!(
        sanitize_api_key_write_body(
            &json!({"owner_id":"tenant","access_mode":"all"}),
            true,
            false,
            None
        )
        .is_ok()
    );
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

/// The AFO plugin as `extensions::install` registers it. Its pool connects on first use and route
/// matching reads no data, so no database is needed.
fn afo_extension() -> Arc<vm2_afo::Plugin> {
    let pool = gateway_store::build_pg_pool("postgresql://unused@127.0.0.1:1/unused", 2)
        .expect("lazy pool");
    let store = Vm2Store::new(
        vm2_store::pool::Db::from_pool(pool),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    vm2_afo::Plugin::new(
        store,
        Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|_| None),
            Arc::new(now_ms),
        )),
        Arc::new(vm2_hostports::stores::SupplierTagStore::new(
            None,
            None,
            Arc::new(now_ms),
        )),
        std::sync::Weak::new(),
        Arc::new(vm2_afo::state::Context::new(
            Arc::new(MemorySettings::default()),
            None,
        )),
        |_, _| {},
    )
}

#[tokio::test]
async fn route_table_matches_contracts() {
    let extension = afo_extension();
    let manifest = crate::route_manifest::RouteManifest::embedded();
    let mut seen = BTreeSet::new();
    let mut from_extension = Vec::new();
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
        let matched = match_route(&method, &path, Some(extension.as_ref()))
            .unwrap_or_else(|| panic!("missing {method} {path}"));
        if match_integration_route(&method, &path).is_none() {
            from_extension.push(format!("{method} {path}"));
        }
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
    assert_eq!(from_extension, ["GET /api/integration/v1/afo/usage"]);
    assert_eq!(seen.len(), 81 + from_extension.len());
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
    let panel = Router::new().fallback(
        |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| async move {
            if uri.path().ends_with("/gemini/environments/g") {
                assert_eq!(body["supplier_email"], "e");
            }
            axum::Json(json!({"ok":true,"data":body}))
        },
    );
    let rt = runtime(store, panel);
    for (method, path, expected) in [
        (
            "POST",
            "vms",
            json!({"computer_os":"linux","computer_source":"user_db","computer_db_id":"c","computer_spec_id":"s","node_id":"n","machine_profile_opt_in":true,"proxy_cli_enabled":true,"desktop":true,"activate":false,"geo":{},"zone":"eu"}),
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
            json!({"weight":2,"subscription_expires_at":null,"supplier":"s","supplier_id":"i","supplier_name":"a","supplier_tier":"b","external_source":"manual"}),
        ),
        (
            "PATCH",
            "api-endpoints/e",
            json!({"name":"endpoint","supplier_id":"s"}),
        ),
    ] {
        let mut input = expected.clone();
        if path == "gemini/environments/g" {
            input["supplier_email"] = json!("e");
        }
        input["unknown"] = json!(1);
        let (status, resp) = send(&rt, method, path, input).await;
        assert_eq!(status, StatusCode::OK, "{path}: {resp}");
        assert_eq!(resp["data"], expected, "{path}");
    }
    let (status, body) = send(
        &rt,
        "PATCH",
        "gemini/environments/g",
        json!({"computer_profile":{}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "unsupported_field");
    cleanup.await;
}

#[tokio::test]
async fn array_owner_round_trips_through_key_filters_and_pg_auth() {
    use gateway_store::{
        AuthStore, AuthStoreConfig, GatewayAuthStore, GatewayCache, StoreDatabase,
    };
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "array_owner").await;
    let rt = runtime(store.clone(), key_panel(&store));
    let (status, created) = send(
        &rt,
        "POST",
        "api-keys",
        json!({"name":"owner","owner_id":["\u{0085}tenant"],"access_mode":"all"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{}", created["error"]);
    let id = created["data"]["id"].as_str().unwrap();
    let token = created["data"]["key"].as_str().unwrap();
    let saved = store.api_keys().get_by_id(id).await.unwrap().unwrap();
    assert_eq!(saved.owner_id.as_deref(), Some("tenant"));
    for historical in [
        None,
        Some("\u{85}tenant"),
        Some("\u{feff}\u{85}tenant\u{feff}"),
    ] {
        if let Some(owner) = historical {
            pool.get()
                .await
                .unwrap()
                .execute(
                    "UPDATE api_keys SET owner_id=$1 WHERE id=$2",
                    &[&owner, &id],
                )
                .await
                .unwrap();
        }
        for filter in ["tenant", "%C2%85tenant", "other"] {
            let (status, list) = send(
                &rt,
                "GET",
                &format!("api-keys?owner_id={filter}&refresh=1"),
                Value::Null,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let items = list["data"]["items"].as_array().unwrap();
            if filter == "other" {
                assert!(items.is_empty());
                continue;
            }
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["id"], id);
            assert_eq!(items[0]["owner_id"], "tenant");
        }
        let auth = GatewayAuthStore::new(
            StoreDatabase::Postgres(pool.clone()),
            Arc::new(GatewayCache::connect(Default::default()).await),
            AuthStoreConfig {
                hash_secret: Some(vm2_panel::handlers::keys::hash_secret(
                    &PanelEnv::from_process(),
                )),
                ..Default::default()
            },
        );
        let loaded = auth.authenticate_api_key(token).await.unwrap().unwrap();
        assert_eq!(loaded.policy_str("owner_id"), Some("tenant"));
        assert_eq!(
            loaded.resolve_scheduler_owner_scope(false).0.as_deref(),
            Some("tenant")
        );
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
    let rt = runtime(store.clone(), key_panel(&store));
    let (status,body)=send(&rt,"POST","api-keys",json!({"name":"precedence","pool_binding_mode":"strict_pool","default_pool_id":"pool-strict-1","vm_pool_id":"ignored","quota_requests":12,"quota":20,"rpm":23,"rate_limit_rpm":40,"default_concurrency":4})).await;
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
    assert_eq!(before["max_concurrency"], 4);
    let (_, list) = send(&rt, "GET", "api-keys", Value::Null).await;
    let item = list["data"]["items"][0].clone();
    assert_eq!(item["id"], id);
    let (status, patched) = send(&rt, "PATCH", &format!("api-keys/{id}"), item).await;
    assert_eq!(status, StatusCode::OK, "{}", patched["error"]);
    let after: Value = row().await.unwrap().get(0);
    assert!(before == after, "GET -> PATCH changed the persisted row");
    let (status, response) = send(
        &rt,
        "PATCH",
        &format!("api-keys/{id}"),
        json!({"default_concurrency":5}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", response["error"]);
    assert_eq!(
        row().await.unwrap().get::<_, Value>(0)["max_concurrency"],
        5
    );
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
            "/api/panel/vms"=>json!({"vms":[{"id":"a","machine":{"memory":2048},"owner_user_id":"u","status":"running","proxy":{"username":"secret","password":"secret"},"supplier":{"email":"secret"}}]}),
            "/api/panel/gemini"=>json!({"environments":[{"id":"a","weight":10,"computer_profile":{},"supplier_id":"s","supplier_email":"secret"}]}),
            "/api/panel/api-endpoints"=>json!({"items":[{"id":"a","models":["m"],"HeAdErs":{"X-Private":"secret"},"Supplier":{"SuPPlier_Email":"secret","Email":"secret"},"PROXY":{"User":"secret","PASSWORD":"secret"},"api_key_entries":[{"id":"k","Api_Key":"secret","KEY_SUFFIX":"abcd","ProxyURL":"socks5://secret:secret@host"}]}]}),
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
        assert!(!list.to_string().contains("secret"), "{path}");
        assert!(!list.to_string().contains("abcd"));
        let item = list["data"][field][0].clone();
        assert_eq!(item["id"], "a");
        let (status, reply) = send(&rt, "PATCH", &format!("{path}/a"), item.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"], item);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
        let (missing, _) = send(
            &rt,
            "PATCH",
            &format!("{path}/missing"),
            json!({"id":"missing","name":"rename"}),
        )
        .await;
        assert_eq!(missing, StatusCode::NOT_FOUND);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
    }
    send(&rt, "PATCH", "vms/a", json!({"id":"a","name":"changed"})).await;
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    cleanup.await;
}

#[tokio::test]
async fn endpoint_rename_preserves_omitted_email_and_masks_errors() {
    use crate::cp_routes::api_endpoints::{endpoint_supplier, save_endpoint_supplier};
    use vm2_hostports::stores::SupplierTagStore;
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "endpoint_rename").await;
    let tags = Arc::new(SupplierTagStore::new(None, None, Arc::new(now_ms)));
    tags.set(
        "endpoint",
        "e",
        &json!({"supplier_id":"same","supplier_email":"hidden@test"}),
    )
    .unwrap();
    let saved = tags.clone();
    let panel = Router::new().fallback(move |req: Request<Body>| {
        let tags = saved.clone();
        async move {
            if req.method() == HttpMethod::GET {
                let item = json!({"id":"e","name":"old","supplier":tags.get("endpoint","e"),"supplier_id":"same"});
                return (StatusCode::OK, axum::Json(json!({"ok":true,"items":[item]})));
            }
            let bytes = axum::body::to_bytes(req.into_body(),MAX_JSON_BODY).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if body["name"] == "error" {
                let error = json!({"message":"socks5://secret:secret@host X-Private: secret",
                    "details":"secret","code":"proxy_unavailable"});
                return (StatusCode::BAD_REQUEST, axum::Json(json!({"ok":false,"error":error})));
            }
            let change = endpoint_supplier(&body,None).unwrap();
            let tag = save_endpoint_supplier(&tags,"e",change,&body);
            let item = json!({"name":body["name"],"supplier":tag});
            (StatusCode::OK, axum::Json(json!({"ok":true,"item":item})))
        }
    });
    let rt = runtime(store, panel);
    let (_, mut list) = send(&rt, "GET", "api-endpoints", Value::Null).await;
    let row = &mut list["data"]["items"][0];
    assert!(row["supplier"].get("supplier_email").is_none());
    row["name"] = json!("rename");
    let (status, result) = send(&rt, "PATCH", "api-endpoints/e", row.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["data"]["name"], "rename");
    assert_eq!(
        tags.get("endpoint", "e").unwrap()["supplier_email"],
        "hidden@test"
    );
    assert!(!result.to_string().contains("hidden@test"));
    let (_, error) = send(&rt, "PATCH", "api-endpoints/e", json!({"name":"error"})).await;
    assert_eq!(error["error"]["code"], "proxy_unavailable");
    assert!(!error.to_string().contains("secret"));
    row["supplier"]["supplier_email"] = Value::Null;
    assert_eq!(
        send(&rt, "PATCH", "api-endpoints/e", row.clone()).await.0,
        StatusCode::OK
    );
    assert!(tags.get("endpoint", "e").unwrap()["supplier_email"].is_null());
    cleanup.await;
}

#[tokio::test]
async fn inventory_lists_serve_panel_swr_during_integration_rebuild() {
    use std::sync::atomic::{AtomicBool, AtomicI64};
    use vm2_gemini_admin::gemini_host::maintenance::MaintenanceClient;
    use vm2_gemini_admin::{GeminiPanel, GeminiPanelDeps, HostApi, PanelError};
    use vm2_panel::handlers::slots::{ListInputs, SlotDataSource, SlotsService};

    struct Inventory(AtomicBool);
    #[async_trait::async_trait]
    impl HostApi for Inventory {
        async fn call(&self, op: &str, _: Value) -> Result<Value, PanelError> {
            assert_eq!(op, "list");
            if self.0.load(Ordering::Relaxed) {
                return Err(PanelError::host("gemini_host_timeout", 504));
            }
            Ok(json!({"environments":[{"id":"g","proxy_id":"px","auth_state":"authorized"}]}))
        }
    }
    #[async_trait::async_trait]
    impl SlotDataSource for Inventory {
        async fn records(&self) -> Vec<Value> {
            vec![json!({"id":"a"})]
        }
        async fn inputs(&self, _: &[Value], _: bool) -> ListInputs {
            ListInputs {
                runtime_unavailable: self.0.load(Ordering::Relaxed),
                ..Default::default()
            }
        }
    }

    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "inventory_swr").await;
    let now = Arc::new(AtomicI64::new(now_ms()));
    let clock = now.clone();
    let source = Arc::new(Inventory(AtomicBool::new(false)));
    let mut deps = GeminiPanelDeps::new(source.clone(), Arc::new(MaintenanceClient::new("")));
    deps.clock = Arc::new(move || clock.load(Ordering::Relaxed));
    let slots = SlotsService::new(source.clone(), deps.clock.clone());
    let gemini = Arc::new(GeminiPanel::new(deps));
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .slots(Arc::new(slots))
    .build();
    let panel =
        vm2_panel::app::panel_app_with(state, vm2_gemini_admin::axum_routes::handlers(), |r| {
            r.layer(axum::Extension(gemini))
        });
    let rt = runtime(store, panel.clone());
    for path in ["gemini/environments", "vms"] {
        let (status, body) = send(&rt, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    // A cold integration reader shares the panel's still-usable 6-second-old snapshots.
    rt.invalidate_read_cache();
    now.fetch_add(6_000, Ordering::Relaxed);
    let (gemini_status, envs) = send(&rt, "GET", "gemini/environments", Value::Null).await;
    let (vm_status, vms) = send(&rt, "GET", "vms", Value::Null).await;
    assert_eq!(
        (gemini_status, vm_status),
        (StatusCode::OK, StatusCode::OK),
        "{envs} {vms}"
    );
    assert_eq!(envs["data"]["environments"][0]["id"], "g");
    assert_eq!(vms["data"]["items"][0]["id"], "a");
    assert!(rt.read_cache.lock().entries.is_empty());

    // Detached panel builds retain their permits until completion. Fail the next refresh
    // and check both the still-in-window read and the hard-expired read.
    let permits = rt.read_cache.lock().permits.clone();
    let drain = || async {
        let pending: Vec<_> = rt
            .read_cache
            .lock()
            .inflight
            .values()
            .map(|b| b.fut.clone())
            .collect();
        for build in pending {
            build.await;
        }
        drop(
            permits
                .acquire_many(READ_CACHE_MAX_INFLIGHT as u32)
                .await
                .unwrap(),
        );
    };
    drain().await;
    // Rebuild over existing integration entries this time. The next reader must see
    // the outcome of the panel refresh even though the original copies are retained.
    for path in ["gemini/environments", "vms"] {
        assert_eq!(send(&rt, "GET", path, Value::Null).await.0, StatusCode::OK);
    }
    for entry in rt.read_cache.lock().entries.values_mut() {
        entry.at_ms -= READ_CACHE_FRESH_MS;
    }
    source.0.store(true, Ordering::Relaxed);
    now.fetch_add(6_000, Ordering::Relaxed);
    for path in ["gemini/environments", "vms"] {
        assert_eq!(send(&rt, "GET", path, Value::Null).await.0, StatusCode::OK);
    }
    drain().await;
    assert_eq!(rt.read_cache.lock().entries.len(), 2);
    for advance in [0, 16_000] {
        now.fetch_add(advance, Ordering::Relaxed);
        for path in ["gemini/environments", "vms"] {
            let (status, body) = send(&rt, "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
            assert_eq!(body["error"]["code"], "snapshot_unavailable");
        }
        drain().await;
    }
    // At hard expiry both panels return HTTP 200 with explicit degradation metadata.
    for key in ["/api/panel/gemini", "/api/panel/vms"] {
        let request = Request::builder()
            .uri(key)
            .extension(IntegrationDelegated)
            .body(Body::empty())
            .unwrap();
        let response = panel.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["stale"], true);
        if key == "/api/panel/gemini" {
            assert_eq!(body["data"]["host_error"], "gemini_host_timeout");
        }
    }
    cleanup.await;
}

#[tokio::test]
async fn panel_swr_preserves_retained_lists_but_cannot_validate_writes() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "swr_replay").await;
    let panel = Router::new().fallback(|req: Request<Body>| async move {
        assert_eq!(
            req.method(),
            HttpMethod::GET,
            "failed comparison must not write"
        );
        let row = json!({"id":"g","weight":2});
        let data = match req.uri().path() {
            "/api/panel/gemini" => json!({"environments":[row]}),
            "/api/panel/vms" => json!({"items":[row]}),
            _ => unreachable!(),
        };
        (
            [("x-snapshot-cache", "stale")],
            axum::Json(json!({"ok":true,"data":data})),
        )
    });
    let rt = runtime(store, panel);
    for (path, key) in [
        ("vms", "/api/panel/vms"),
        ("gemini/environments", "/api/panel/gemini"),
    ] {
        rebuild_list(&rt.read_cache, key, false, || {
            Box::pin(async { (StatusCode::OK, json!({"ok":true,"data":{"items":[]}})) })
        })
        .unwrap()
        .await;
        let original = now_ms() - READ_CACHE_FRESH_MS;
        rt.read_cache.lock().entries.get_mut(key).unwrap().at_ms = original;
        assert_eq!(send(&rt, "GET", path, Value::Null).await.0, StatusCode::OK);
        let pending = rt
            .read_cache
            .lock()
            .inflight
            .get(key)
            .map(|b| b.fut.clone());
        if let Some(build) = pending {
            assert_eq!(build.await.0, StatusCode::OK);
        }
        assert_eq!(rt.read_cache.lock().entries[key].at_ms, original);
        assert_eq!(
            send(&rt, "GET", &format!("{path}?owner_user_id=o"), Value::Null)
                .await
                .0,
            StatusCode::OK
        );
        for (method, target) in [
            ("GET", path.to_owned()),
            ("GET", format!("{path}?refresh=1")),
            ("PATCH", format!("{path}/g")),
        ] {
            let version = (target == path).then_some("\"v1\"");
            let (status, body) =
                send_with_version(&rt, method, &target, json!({"id":"g","weight":2}), version)
                    .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{target}: {body}");
            assert_eq!(body["error"]["code"], "snapshot_unavailable");
        }
    }
    cleanup.await;
}

#[tokio::test]
async fn inventory_http_errors_keep_the_last_copy_only_for_list_reads() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "inventory_http").await;
    let reply = Arc::new(Mutex::new((StatusCode::OK, "miss", Value::Null)));
    let response = reply.clone();
    let panel = Router::new().fallback(move |req: Request<Body>| {
        let (status, cache, body) = response.lock().clone();
        async move {
            assert_eq!(
                req.method(),
                HttpMethod::GET,
                "failed comparison must not write"
            );
            (status, [("x-snapshot-cache", cache)], axum::Json(body))
        }
    });
    let rt = runtime(store, panel);
    for (path, key, rows) in [
        ("vms", "/api/panel/vms", "items"),
        ("gemini/environments", "/api/panel/gemini", "environments"),
    ] {
        let healthy = json!({"ok":true,"data":{rows:[{"id":"g","weight":2}]}});
        *reply.lock() = (StatusCode::OK, "miss", healthy.clone());
        let (status, original) = send(&rt, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let at = now_ms() - 60_000;
        rt.read_cache.lock().entries.get_mut(key).unwrap().at_ms = at;
        for query in ["?refresh=1", ""] {
            if query.is_empty() {
                *reply.lock() = (StatusCode::OK, "stale", healthy.clone());
                assert_eq!(send(&rt, "GET", path, Value::Null).await.0, StatusCode::OK);
                let pending = rt
                    .read_cache
                    .lock()
                    .inflight
                    .get(key)
                    .map(|b| b.fut.clone());
                if let Some(build) = pending {
                    build.await;
                }
                assert!(rt.read_cache.lock().entries[key].revalidate);
            }
            *reply.lock() = (
                StatusCode::BAD_GATEWAY,
                "miss",
                json!({"ok":false,"error":{"code":"host_unavailable"}}),
            );
            let request = Request::builder()
                .uri(format!("{INTEGRATION_PREFIX}/{path}{query}"))
                .header("x-integration-token", DISPATCH_TOKEN)
                .body(Body::empty())
                .unwrap();
            let response = rt.dispatch(request).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-integration-cache"], "stale-error");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), original);
            assert_eq!(rt.read_cache.lock().entries[key].at_ms, at);
        }
        for (method, target) in [("GET", path.to_owned()), ("PATCH", format!("{path}/g"))] {
            let (status, body) = send_with_version(
                &rt,
                method,
                &target,
                json!({"id":"g","weight":2}),
                Some("\"v1\""),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(body["error"]["code"], "host_unavailable");
        }
        rt.read_cache.lock().entries.get_mut(key).unwrap().at_ms = now_ms() - READ_CACHE_STALE_MS;
        let (status, body) = send(&rt, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], "host_unavailable");
        assert!(!rt.read_cache.lock().entries.contains_key(key));
        for (label, flags) in [
            ("stale-error", json!({})),
            ("stale", json!({"stale":true})),
            ("stale", json!({"available":false})),
            ("stale", json!({"host_error":"timeout"})),
        ] {
            let mut data = flags;
            data[rows] = json!([]);
            *reply.lock() = (StatusCode::OK, label, json!({"ok":true,"data":data}));
            let (status, body) = send(&rt, "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"]["code"], "snapshot_unavailable");
        }
    }
    cleanup.await;
}

#[tokio::test]
async fn incomplete_vm_file_scan_is_never_cached_or_replayed() {
    use crate::cp_wire::panel::FileSlotData;
    use vm2_panel::handlers::slots::SlotsService;
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "vm_scan").await;
    let root = std::env::temp_dir().join(format!(
        "integration-scan-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let dir = root.join("vms");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.json"), r#"{"id":"a","name":"ok"}"#).unwrap();
    std::fs::write(dir.join("b.json"), "{").unwrap();
    let data = FileSlotData {
        vm_store: Arc::new(vm2_slot::vm_file::VmStore::new(
            root.to_string_lossy().to_string(),
            Arc::new(vm2_slot::util::SystemClock),
        )),
        project_root: root.clone(),
        routing: Arc::new(|| json!({})),
        store: None,
        live: Some(Arc::new(crate::cp_wire::p10live::LiveListInputs {
            accounts: Arc::new(vm2_panel::p10::NoAccountQuota),
            engine: Arc::new(scheduler_core::SchedulerEngine::new(
                scheduler_core::EngineOptions::default(),
            )),
            store: store.clone(),
            facts: Default::default(),
            host: None,
            project_root: root.clone(),
            slots: None,
        })),
        billing: None,
        tags: None,
        detail: None,
    };
    let slots = Arc::new(SlotsService::new(Arc::new(data), Arc::new(now_ms)));
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .slots(slots)
    .build();
    let rt = runtime(store, vm2_panel::app::panel_app(state));
    for (method, path) in [("GET", "vms"), ("PATCH", "vms/b"), ("PATCH", "vms/a")] {
        let (status, body) = send(
            &rt,
            method,
            path,
            json!({"id":path.rsplit('/').next().unwrap(),"name":"ok"}),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert_eq!(body["error"]["code"], "snapshot_unavailable");
        assert!(rt.read_cache.lock().entries.is_empty());
    }
    std::fs::remove_file(dir.join("b.json")).unwrap();
    let (status, body) = send(&rt, "GET", "vms", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"][0]["id"], "a");
    assert_eq!(
        send(&rt, "GET", "vms?fields=id", Value::Null).await.0,
        StatusCode::OK
    );
    assert_eq!(
        send(&rt, "GET", "vms?group=mine", Value::Null).await.0,
        StatusCode::OK
    );
    assert_eq!(rt.read_cache.lock().entries.len(), 2);
    std::fs::write(dir.join("b.json"), "{").unwrap();
    let (status, err) = send(&rt, "PATCH", "vms/a", body["data"]["items"][0].clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err["error"]["code"], "snapshot_unavailable");
    assert!(rt.read_cache.lock().entries.is_empty());
    assert_eq!(
        send(&rt, "GET", "vms", Value::Null).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::remove_file(dir.join("b.json")).unwrap();
    assert_eq!(send(&rt, "GET", "vms", Value::Null).await.0, StatusCode::OK);
    std::fs::write(dir.join("b.json"), "{").unwrap();
    assert_eq!(
        send(&rt, "GET", "vms?refresh=1", Value::Null).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(&rt, "GET", "vms", Value::Null).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::remove_file(dir.join("b.json")).unwrap();
    assert_eq!(
        send(&rt, "PATCH", "vms/b", json!({"id":"b"})).await.0,
        StatusCode::NOT_FOUND
    );
    // Simulate a failed runtime read in the isolated test schema, with healthy VM files.
    let conn = pool.get().await.unwrap();
    conn.batch_execute("ALTER TABLE account_runtime RENAME TO unavailable_runtime")
        .await
        .unwrap();
    for (method, path) in [("GET", "vms?refresh=1"), ("GET", "vms"), ("PATCH", "vms/a")] {
        let (status, err) = send(&rt, method, path, json!({"id":"a","name":"ok"})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {err}");
        assert_eq!(err["error"]["code"], "snapshot_unavailable");
        assert!(rt.read_cache.lock().entries.is_empty());
    }
    conn.batch_execute("ALTER TABLE unavailable_runtime RENAME TO account_runtime")
        .await
        .unwrap();
    assert_eq!(send(&rt, "GET", "vms", Value::Null).await.0, StatusCode::OK);
    drop(conn);
    std::fs::remove_dir_all(root).unwrap();
    cleanup.await;
}

/// The slot list and drawer over a live database: a tenant's figures start at the change of tenant.
#[tokio::test]
async fn tenant_is_shown_only_their_own_usage_of_a_reassigned_slot() {
    use crate::cp_wire::panel::FileSlotData;
    use axum::{Extension, extract::State};
    use vm2_panel::auth::{AuthContext, AuthKind};
    use vm2_panel::handlers::{RequestMeta, slots};
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "slot_tenant").await;
    let root =
        std::env::temp_dir().join(format!("slot-tenant-{}-{}", std::process::id(), now_ms()));
    let dir = root.join("vms");
    std::fs::create_dir_all(&dir).unwrap();
    for id in ["kept", "sold", "taken"] {
        let vm = json!({"id": id, "owner_user_id": "b",
            "claude": {"has_access": true, "account_uuid": format!("acct-{id}")}});
        std::fs::write(dir.join(format!("{id}.json")), vm.to_string()).unwrap();
    }
    let at = |hours: i64| vm2_oauth::js::iso_from_ms(now_ms() - hours * 3_600_000);
    // "sold" changed hands three hours ago; "taken" did too, but that is not recorded yet.
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "INSERT INTO usage_logs (id, request_id, created_at, duration_ms, status, vm_id, via, account_id,
                 final_account_id, model, pricing_model, input_tokens, total_cost, actual_cost)
             SELECT vm||id, vm||id, at, ms, 200, vm, 'claude', 'acct-'||vm, 'acct-'||vm, 'claude-sonnet-5-5',
                 'claude-sonnet-5-5', 1, cost, cost
             FROM (VALUES ('kept'), ('sold'), ('taken')) v(vm),
                 (VALUES ('1', '{}', 1000, 1), ('2', '{}', 7200000, 2), ('3', '{}', 1000, 4)) l(id, at, ms, cost);
             INSERT INTO credential_lifecycle_events (event_id, provider, slot_id, event_type, created_at)
             VALUES ('e', 'anthropic', 'sold', 'owner_changed', '{}');
             INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, slot_id, owner_user_id,
                 loaded_at, created_at, updated_at)
             VALUES ('l', 'acct-taken', 'anthropic', 'taken', 'a', '{day}', '{day}', '{day}');",
            at(4),
            at(2),
            at(1),
            at(3),
            day = at(24),
        ))
        .await
        .unwrap();
    let usage = Arc::new(vm2_panel::usage::UsageDeps::new(store.clone()));
    let data = FileSlotData {
        vm_store: Arc::new(vm2_slot::vm_file::VmStore::new(
            root.to_string_lossy().to_string(),
            Arc::new(vm2_slot::util::SystemClock),
        )),
        project_root: root.clone(),
        routing: Arc::new(|| json!({})),
        store: Some(store),
        live: None,
        billing: Some(vm2_panel::billing_stats::BillingStats::new(usage)),
        tags: None,
        detail: None,
    };
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .slots(Arc::new(slots::SlotsService::new(
        Arc::new(data),
        Arc::new(now_ms),
    )))
    .build();
    let get = |role: &str, id: Option<&str>| {
        let path = format!(
            "/api/panel/vms{}",
            id.map_or(String::new(), |id| format!("/{id}"))
        );
        let meta = Extension(RequestMeta {
            method: "GET".into(),
            raw_url: path.clone(),
            path,
            search: "?refresh=1".into(),
            headers: Default::default(),
            remote_addr: None,
            encrypted: true,
        });
        let auth = Extension(AuthContext {
            kind: AuthKind::Session,
            role: Some(role.into()),
            user_id: Some("b".into()),
            ..AuthContext::master()
        });
        let (state, one) = (State(state.clone()), id.is_some());
        async move {
            let response = if one {
                slots::list::get_vm(state, meta, auth).await
            } else {
                slots::list::list_vms(state, meta, auth).await
            };
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&body).unwrap()["data"].take()
        }
    };
    for (role, costs) in [
        ("admin", [7.0, 7.0, 7.0]),
        ("super", [7.0, 7.0, 7.0]),
        // Of the three requests, "sold" ran the second for the previous tenant.
        ("user", [7.0, 4.0, 0.0]),
    ] {
        let list = get(role, None).await;
        for (id, cost) in ["kept", "sold", "taken"].into_iter().zip(costs) {
            let items = list["items"].as_array().unwrap();
            let item = items.iter().find(|v| v["id"] == id).unwrap();
            let detail = get(role, Some(id)).await;
            let sum = |rows: &Value| -> f64 {
                rows.as_array().map_or(0.0, |rows| {
                    rows.iter().map(|r| r["total_cost"].as_f64().unwrap()).sum()
                })
            };
            let billing = &detail["billing"];
            for (what, shown) in [
                ("list", item["total_cost"].as_f64().unwrap()),
                ("drawer", detail["vm"]["total_cost"].as_f64().unwrap()),
                ("7d", item["window_7d_cost"].as_f64().unwrap()),
                ("billing", billing["total_cost"].as_f64().unwrap_or(0.0)),
                ("models", sum(&billing["by_model"])),
                ("history", sum(&billing["usage_stats"]["history"])),
            ] {
                assert_eq!(shown, cost, "{role} {id} {what}: {billing}");
            }
        }
    }
    std::fs::remove_dir_all(root).unwrap();
    cleanup.await;
}

#[tokio::test]
async fn delegated_sources_pool_bindings_and_node_details_are_scoped() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "permissions").await;
    let panel = Router::new().fallback(|req: Request<Body>| async move {
        let permissions = req.extensions().get::<IntegrationPermissions>().unwrap();
        let data = match req.uri().path() {
            "/api/panel/suppliers" => json!({"endpoint_count":usize::from(permissions.read_endpoints)}),
            "/api/panel/cluster/nodes" => json!({"items":[{"id":"n1","name":"n","created_by":"private","ssh_host":"private","direct_link":{"key":"private"}}]}),
            "/api/panel/dashboard" => json!({"vms":[{"id":"a","supplier":{"supplier_email":"private","email":"private"},"credential_lifecycle":{"status":"active","loaded_at":"now","last_reason":"login","email":"private"}}]}),
            _ => json!({"item":{"bound_keys":["private"]},"items":[{"bound_keys":["private"]}]}),
        };
        axum::Json(json!({"ok":true,"data":data}))
    });
    let rt = runtime(store.clone(), panel);
    assert_eq!(
        send(&rt, "GET", "suppliers", Value::Null).await.1["data"]["endpoint_count"],
        1
    );
    assert!(
        send(&rt, "GET", "pools", Value::Null).await.1["data"]["items"][0]["bound_keys"].is_array()
    );
    set_scopes(&store, &["vms:read", "vms:write", "overview:read"]).await;
    let hash = hmac_hex(&hash_secret(&PanelEnv::from_process()), DISPATCH_TOKEN);
    store
        .settings()
        .touch_integration_token(INTEGRATION_TOKENS_KEY, 0, &hash, "2026-12-22T00:00:00.000Z")
        .await
        .unwrap();
    let tokens = store
        .settings()
        .get(INTEGRATION_TOKENS_KEY)
        .await
        .unwrap()
        .unwrap();
    assert!(tokens[0]["last_used_at"].is_string());
    assert_eq!(
        send(&rt, "GET", "suppliers", Value::Null).await.1["data"]["endpoint_count"],
        0
    );
    for (method, path) in [
        ("GET", "pools"),
        ("GET", "pools/p"),
        ("POST", "pools"),
        ("PATCH", "pools/p"),
        ("PUT", "pools/p/members"),
        ("GET", "cluster/nodes?include_created_by=1"),
        ("GET", "overview"),
    ] {
        let (status, body) = send(&rt, method, path, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert!(
            !body.to_string().contains("private"),
            "{method} {path}: {body}"
        );
        if path == "overview" {
            assert_eq!(
                body["data"]["vms"][0]["lifecycle"],
                json!({"state":"active","since":"now","reason":"login"})
            );
        }
        if path.starts_with("cluster/") {
            assert_eq!(body["data"]["items"][0], json!({"id":"n1","name":"n"}));
        }
    }
    for extra in ["keys:read", "keys:write", "keys:global"] {
        set_scopes(&store, &["vms:write", extra]).await;
        for (path, body) in [
            ("pools/p?force=1", json!({})),
            ("pools/p?migrate_to_pool_id=q", json!({})),
            ("pools/p", json!({"force":true})),
            ("pools/p", json!({"migrate_to_pool_id":"q"})),
        ] {
            assert_eq!(
                send(&rt, "DELETE", path, body).await.0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            send(&rt, "DELETE", "pools/p", json!({})).await.0,
            StatusCode::OK
        );
    }
    set_scopes(&store, &["vms:write", "keys:write", "keys:global"]).await;
    assert_eq!(
        send(&rt, "DELETE", "pools/p?force=1", json!({})).await.0,
        StatusCode::OK
    );
    cleanup.await;
}

#[tokio::test]
async fn source_bytes_are_charged_evicted_and_released_with_variants() {
    let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
    let total = cache.lock().retained_bytes.clone();
    for n in 0..6 {
        let key = format!("/api/panel/vms?arbitrary={n}");
        let length = if n == 5 {
            READ_CACHE_MAX_ENTRY_BYTES
        } else {
            READ_CACHE_MAX_ENTRY_BYTES - 1024
        };
        let load = rebuild_list(&cache, &key, false, || {
            Box::pin(async move { (StatusCode::OK, Value::String("x".repeat(length))) })
        })
        .unwrap();
        assert_eq!(load.await.0, StatusCode::OK);
        assert!(total.load(Ordering::Relaxed) <= READ_CACHE_MAX_TOTAL_BYTES);
        assert_eq!(cache.lock().entries.contains_key(&key), n != 5);
    }
    assert_eq!(cache.lock().entries.len(), 4);
    let held = cache.lock().entries.values().next().unwrap().clone();
    cache.lock().clear();
    assert!(total.load(Ordering::Relaxed) > 0);
    drop(held);
    assert_eq!(total.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn mixed_wire_budget_counts_raw_and_each_actual_encoding_once() {
    let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
    let total = cache.lock().retained_bytes.clone();
    let key = "/api/panel/vms";
    rebuild_list(&cache, key, false, || {
        Box::pin(async {
            (
                StatusCode::OK,
                json!({"data":{"items":[{"id":"a","name":"x".repeat(8192)}]}}),
            )
        })
    })
    .unwrap()
    .await;
    let entry = cache.lock().lookup(key, now_ms()).unwrap();
    let source = total.load(Ordering::Relaxed);
    let budget = ListBudget::new(&WIRE_POOL);
    let variant = entry.variant(&[], budget).await.unwrap();
    let overhead = size_of::<ListVariant>()
        + size_of::<VariantRec>()
        + size_of::<String>()
        + variant.etag.capacity();
    let mut bytes = source + variant.raw.len() + overhead;
    assert_eq!(total.load(Ordering::Relaxed), bytes);
    for enc in ["gzip", "br"] {
        let encoded = variant.encoded(enc, budget).await.unwrap().unwrap();
        bytes += encoded.len();
        variant.encoded(enc, budget).await.unwrap();
        assert_eq!(entry.variants.set.lock().bytes, bytes);
        assert_eq!(total.load(Ordering::Relaxed), bytes);
    }
    cache.lock().clear();
    drop(entry);
    assert_eq!(total.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn timed_out_force_refresh_keeps_permit_until_real_vm_loader_exits() {
    use vm2_panel::handlers::slots::cache::ListCache;
    let cache = Arc::new(Mutex::new(IntegrationReadCache::new(true)));
    let permits = cache.lock().permits.clone();
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let inner = Arc::new(ListCache::new(Arc::new(now_ms)));
    let waiter = inner.clone();
    let load = rebuild_list(&cache, "vm", true, move || {
        Box::pin(async move {
            let _ = inner
                .get_or_load("vm", true, move || {
                    Box::pin(async move {
                        gate.notified().await;
                        Ok(json!({"data":{"items":[]}}))
                    })
                })
                .await;
            (StatusCode::OK, Value::Null)
        })
    })
    .unwrap();
    assert_eq!(load.await.0, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(permits.available_permits(), READ_CACHE_MAX_INFLIGHT - 1);
    release.notify_one();
    waiter
        .get_or_load("vm", false, || panic!("must join existing VM load"))
        .await
        .unwrap();
    assert_eq!(permits.available_permits(), READ_CACHE_MAX_INFLIGHT);
}

#[tokio::test]
async fn cancelled_owner_request_keeps_admission_until_force_refresh_finishes() {
    use vm2_panel::handlers::slots::cache::ListCache;
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "cancelled_loader").await;
    let cache = Arc::new(ListCache::new(Arc::new(now_ms)));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (inner, begin, end) = (cache.clone(), started.clone(), release.clone());
    let panel = Router::new().fallback(move || {
        let (inner, begin, end) = (inner.clone(), begin.clone(), end.clone());
        async move {
            let _ = inner
                .get_or_load("vm", true, move || {
                    Box::pin(async move {
                        begin.notify_one();
                        end.notified().await;
                        Ok(json!({"data":{"items":[]}}))
                    })
                })
                .await;
            axum::Json(json!({"ok":true}))
        }
    });
    let rt = runtime(store, panel);
    let permits = rt.read_cache.lock().permits.clone();
    let request = tokio::spawn(async move {
        send(&rt, "GET", "vms?owner_user_id=o&refresh=1", Value::Null).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(permits.available_permits(), READ_CACHE_MAX_INFLIGHT - 1);
    release.notify_one();
    cache
        .get_or_load("vm", false, || panic!("expected the outstanding refresh"))
        .await
        .unwrap();
    assert_eq!(permits.available_permits(), READ_CACHE_MAX_INFLIGHT);
    cleanup.await;
}

#[tokio::test]
async fn owner_bypass_and_replay_share_build_permits_and_reject_stale_inventory() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "stale").await;
    let panel=Router::new().fallback(|req:Request<Body>| async move {
        assert_eq!(req.method(),HttpMethod::GET,"failed comparison must not write");
        assert_eq!(req.uri().query(),Some("refresh=1"));
        axum::Json(json!({"ok":true,"data":{"stale":true,"host_error":"timeout","environments":[{"id":"g","weight":2}]}}))
    });
    let rt = runtime(store, panel);
    let permits = rt
        .read_cache
        .lock()
        .permits
        .clone()
        .try_acquire_many_owned(READ_CACHE_MAX_INFLIGHT as u32)
        .unwrap();
    for (method, path) in [
        ("GET", "vms?owner_user_id=o"),
        ("PATCH", "gemini/environments/g"),
    ] {
        let (status, body) = send(&rt, method, path, json!({"id":"g","weight":2})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "list_busy");
    }
    drop(permits);
    for (method, path) in [
        ("GET", "gemini/environments?refresh=1"),
        ("PATCH", "gemini/environments/g"),
    ] {
        let (status, body) = send(&rt, method, path, json!({"id":"g","weight":2})).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "snapshot_unavailable");
        assert!(rt.read_cache.lock().entries.is_empty());
    }
    cleanup.await;
}

#[tokio::test]
async fn locked_key_and_binding_must_still_match_integration_approval() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "scope_race").await;
    let conn = pool.get().await.unwrap();
    conn.batch_execute(r#"
        INSERT INTO scheduler_pools(id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p1','p1','p1','',1,'mixed','now','now');
        INSERT INTO api_keys (id,name,key,permission_tier,category,group_type,allowed_vms,vm_pool_id,default_pool_id) VALUES ('k','before','fixture','platform','oauth','all','[]','p1','p1');
    "#).await.unwrap();
    let result = store
        .scheduler_pools()
        .remove_with_key_permission("p1", false, None, false)
        .await;
    assert_eq!(result.err().unwrap().code(), Some("scope_denied"));
    let real = key_panel(&store);
    let panel = Router::new().fallback(move |req: Request<Body>| {
        let pool = pool.clone();
        let real = real.clone();
        async move {
            let conn = pool.get().await.unwrap();
            conn.batch_execute(
                r#"UPDATE api_keys SET vm_pool_id=NULL,default_pool_id=NULL,
                group_type='openai',allowed_vms='["vm-b"]' WHERE id='k'"#,
            )
            .await
            .unwrap();
            drop(conn);
            real.oneshot(req).await.unwrap()
        }
    });
    let rt = runtime(store.clone(), panel);
    let (status, response) = send(&rt, "PATCH", "api-keys/k", json!({"group_type":"all"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(response["error"]["code"], "key_config_conflict");
    let key = store.api_keys().get_by_id("k").await.unwrap().unwrap();
    assert_eq!(key.allowed_vms_list(), ["vm-b"]);
    let guard = scope_guard(Some(key_scope_record(&key, &["p1".into()])));
    assert!(!guard(KeyScopePhase::Locked, &key, &[]));
    let mut unscoped = key.clone();
    unscoped.allowed_vms = None;
    unscoped.group_type = Some("all".into());
    assert!(!guard(KeyScopePhase::Final, &unscoped, &[]));
    drop(conn);
    cleanup.await;
}

#[tokio::test]
async fn settlement_between_snapshot_and_edit_preserves_usage_without_conflict() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "usage_edit").await;
    pool.get().await.unwrap().batch_execute("INSERT INTO api_keys(id,name,key,key_hash,status,updated_at) VALUES ('k','before','hmac:fixture','fixture','active','2020-01-01T00:00:00.000Z')").await.unwrap();
    let original = store.api_keys().get_by_id("k").await.unwrap().unwrap();
    let edit = store.with_key_edit_snapshot(original.clone(), vec![]);
    // A settlement between the snapshot and the edit: usage counters and `updated_at` move.
    pool.get()
        .await
        .unwrap()
        .batch_execute("UPDATE api_keys SET requests = COALESCE(requests, 0) + 1, quota_requests_used = COALESCE(quota_requests_used, 0) + 1, updated_at = '2020-01-02T00:00:00.000Z' WHERE id = 'k'")
        .await
        .unwrap();
    let settled = store.api_keys().get_by_id("k").await.unwrap().unwrap();
    assert_ne!(settled.updated_at, original.updated_at);
    let mut renamed = original.clone();
    renamed.name = Some("after".into());
    let saved = edit
        .api_keys()
        .update_with_bindings(&renamed, false, None, Some(&original))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.name, renamed.name);
    assert_eq!(saved.updated_at, settled.updated_at);
    assert_eq!(saved.requests, settled.requests);
    assert_eq!(saved.quota_requests_used, settled.quota_requests_used);
    cleanup.await;
}

#[tokio::test]
async fn rename_cannot_undo_disable_or_model_restriction() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "key_metadata").await;
    let conn = pool.get().await.unwrap();
    conn.batch_execute(r#"INSERT INTO api_keys (id,name,key,key_hash,status,permission_tier,category,group_type,access_mode,platforms,allowed_models,allowed_vms,allowed_endpoints,allowed_gemini_envs)
        VALUES ('k','original','hmac:fixture','fixture','active','platform','oauth','all','scoped','["openai"]','[]','[]','[]','[]')"#).await.unwrap();
    for sql in [
        "UPDATE api_keys SET status='disabled' WHERE id='k'",
        r#"UPDATE api_keys SET allowed_models='["one"]' WHERE id='k'"#,
    ] {
        let real = key_panel(&store);
        let pool = pool.clone();
        let panel = Router::new().fallback(move |req: Request<Body>| {
            let pool = pool.clone();
            let real = real.clone();
            async move {
                pool.get().await.unwrap().batch_execute(sql).await.unwrap();
                real.oneshot(req).await.unwrap()
            }
        });
        let rt = runtime(store.clone(), panel);
        let (status, reply) = send(&rt, "PATCH", "api-keys/k", json!({"name":"rename"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], "key_config_conflict");
    }
    let key = store.api_keys().get_by_id("k").await.unwrap().unwrap();
    assert_eq!(key.name.as_deref(), Some("original"));
    assert_eq!(key.status.as_deref(), Some("disabled"));
    assert_eq!(key.allowed_models_list(), ["one"]);
    drop(conn);
    cleanup.await;
}

#[tokio::test]
async fn priority_edit_cannot_restore_a_revoked_intermediate_binding() {
    // A at approval, A+B while normalizing panel inputs, A again when the write locks the row.
    struct Revoke(Vm2Store);
    #[async_trait::async_trait]
    impl vm2_panel::services::SlotDirectory for Revoke {
        async fn list_views(&self) -> Vec<Value> {
            let conn = self.0.db().write().await.unwrap();
            assert_eq!(
                conn.execute(
                    "DELETE FROM api_key_pool_bindings WHERE api_key_id='k' AND pool_id='b'",
                    &[]
                )
                .await
                .unwrap(),
                1
            );
            Vec::new()
        }
        async fn reclaim_assigned(&self, _: &str) -> Result<Vec<String>, String> {
            unreachable!()
        }
    }
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "binding_aba").await;
    let conn = pool.get().await.unwrap();
    conn.batch_execute(r#"
        INSERT INTO scheduler_pools(id,slug,name,description,enabled,provider_scope,created_at,updated_at)
        VALUES ('a','a','a','',1,'mixed','now','now'),('b','b','b','',1,'mixed','now','now');
        INSERT INTO api_keys (id,name,key,key_hash,status,permission_tier,category,group_type,access_mode,platforms,default_pool_id,allowed_vms,allowed_endpoints,allowed_gemini_envs)
        VALUES ('k','original','hmac:fixture','fixture','active','platform','oauth','all','scoped','[]','a','[]','[]','[]');
        INSERT INTO api_key_pool_bindings(api_key_id,pool_id,is_default,created_at) VALUES ('k','a',1,'now');
    "#).await.unwrap();
    let state = PanelStateBuilder::new(
        vm2_panel::config::PanelConfig::from_env(PanelEnv::from_process()),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .data(PanelData::new(
        store.clone(),
        Arc::new(Revoke(store.clone())),
    ))
    .build();
    let real = vm2_panel::app::panel_app(state);
    let panel=Router::new().fallback(move |req:Request<Body>| {
        let pool=pool.clone();
        let real=real.clone();
        async move {
            pool.get().await.unwrap().execute("INSERT INTO api_key_pool_bindings(api_key_id,pool_id,is_default,created_at) VALUES ('k','b',0,'now')",&[]).await.unwrap();
            real.oneshot(req).await.unwrap()
        }
    });
    let rt = runtime(store.clone(), panel);
    let (status, reply) = send(&rt, "PATCH", "api-keys/k", json!({"default_pool_id":"a"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "key_config_conflict");
    let bindings = store
        .scheduler_pools()
        .list_bindings_by_key("k")
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].pool_id, "a");
    drop(conn);
    cleanup.await;
}

#[tokio::test]
async fn delegated_image_quota_disable_and_replay_require_version_and_editor() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "image_gate").await;
    let conn = pool.get().await.unwrap();
    conn.batch_execute(r#"
        INSERT INTO scheduler_pools(id,slug,name,description,enabled,provider_scope,created_at,updated_at) VALUES ('p1','p1','p1','',1,'mixed','now','now');
        INSERT INTO api_keys (id,name,key,key_mode,permission_tier,category,group_type,allowed_vms,allowed_endpoints,allowed_gemini_envs,allowed_models,pool_binding_mode,default_pool_id,image_billing,status,quota)
        VALUES ('image','fixture','fixture','image_only','platform','oauth','all','[]','[]','[]','["gpt-image-2"]','strict_pool','p1','{"mode":"actual"}','active',10);
    "#).await.unwrap();
    let rt = runtime(store.clone(), key_panel(&store));
    let (_, list) = send(&rt, "GET", "api-keys", Value::Null).await;
    let row = &list["data"]["items"][0];
    let version = row["image_config_version"].as_str().unwrap();
    for (method, patch) in [
        ("PATCH", json!({"status":"disabled"})),
        ("PATCH", json!({"quota":3})),
        ("PATCH", row.clone()),
        ("DELETE", json!({})),
    ] {
        for (header, expected) in [
            (None, StatusCode::CONFLICT),
            (Some("stale"), StatusCode::CONFLICT),
            (Some(version), StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let (status, body) =
                send_with_version(&rt, method, "api-keys/image", patch.clone(), header).await;
            assert_eq!(status, expected, "{}", body["error"]);
            assert_eq!(
                body["error"]["code"],
                if expected == StatusCode::CONFLICT {
                    "image_config_conflict"
                } else {
                    "image_registry_unavailable"
                }
            );
        }
    }
    let stored = store.api_keys().get_by_id("image").await.unwrap().unwrap();
    assert_eq!(stored.status.as_deref(), Some("active"));
    assert_eq!(stored.quota, Some(10.));
    drop(conn);
    cleanup.await;
}

#[tokio::test]
async fn api_key_extension_fields_and_routes_only_when_installed() {
    struct Probe;
    impl IntegrationExt for Probe {
        fn extra_allowed(&self, kind: &BodySanitizer) -> &'static [&'static str] {
            match kind {
                BodySanitizer::ApiKeyCreate | BodySanitizer::ApiKeyPatch(_) => &["sample_role"],
                _ => &[],
            }
        }
        fn sanitize_key_write(
            &self,
            _: &Value,
            out: &mut Map<String, Value>,
            _: bool,
        ) -> Result<(), SanitizeError> {
            if out.contains_key("sample_role") {
                return Err(key_write_error(
                    StatusCode::FORBIDDEN,
                    "sample_mode_required",
                    "extension disabled",
                ));
            }
            Ok(())
        }
        fn match_route(
            &self,
            method: &HttpMethod,
            segs: &[&str],
        ) -> Option<vm2_panel::ext::IntegrationRoute> {
            (*method == HttpMethod::GET && segs == ["sample"]).then(|| {
                vm2_panel::ext::IntegrationRoute {
                    scopes: &["overview:read"],
                    panel_path: "/api/panel/sample".into(),
                    sanitizer: None,
                }
            })
        }
    }
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "ext").await;
    let panel = Router::new().fallback(|req: Request<Body>| async move {
        let path = req.uri().path().to_owned();
        let bytes = req.into_body().collect().await.unwrap().to_bytes();
        let item: Value = serde_json::from_slice(&bytes).unwrap_or(json!(path));
        axum::Json(json!({"ok":true,"data":item}))
    });
    let mut rt = runtime(store, panel);
    crate::extensions::ExtBuilder::default().attach_integration(&mut rt);
    let input = json!({"owner_id":"o","sample_role":"probe"});
    let (status, out) = send(&rt, "POST", "api-keys", input.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out["data"].get("sample_role").is_none());
    assert_eq!(
        send(&rt, "GET", "sample", Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    let mut builder = crate::extensions::ExtBuilder {
        integration: Some(Arc::new(Probe)),
        ..Default::default()
    };
    builder.attach_integration(&mut rt);
    let (status, out) = send(&rt, "POST", "api-keys", input).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(out["error"]["code"], "sample_mode_required");
    assert_eq!(
        send(&rt, "GET", "sample", Value::Null).await.1["data"],
        "/api/panel/sample"
    );
    cleanup.await;
}

#[test]
fn pool_mortality_route_matches_any_readonly_scope_and_rejects_post() {
    let matched = match_integration_route(
        &HttpMethod::GET,
        &format!("{INTEGRATION_PREFIX}/analytics/pool-mortality"),
    )
    .expect("GET analytics/pool-mortality must match");
    match matched {
        MatchedRoute::DelegateAnyScope {
            any_of_scopes,
            panel_path,
        } => {
            assert_eq!(any_of_scopes, &["overview:read", "analytics:read"]);
            assert_eq!(panel_path, "/api/panel/analytics/pool-mortality");
        }
        _ => panic!("expected DelegateAnyScope"),
    }
    assert!(
        match_integration_route(
            &HttpMethod::POST,
            &format!("{INTEGRATION_PREFIX}/analytics/pool-mortality"),
        )
        .is_none()
    );
}

#[tokio::test]
async fn pool_mortality_accepts_overview_or_analytics_read_and_denies_other_scopes() {
    let Some(url) = test_pg_url() else { return };
    let (store, _pool, cleanup) = dispatch_store(&url, "pmscope").await;
    let panel = Router::new().fallback(|req: Request<Body>| async move {
        let uri = req.uri().to_string();
        axum::Json(json!({
            "ok": true,
            "data": { "forwarded": uri }
        }))
    });
    let rt = runtime(store.clone(), panel);

    set_scopes(&store, &["vms:read"]).await;
    let (status, out) = send(
        &rt,
        "GET",
        "analytics/pool-mortality?window=24h",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(out["error"]["code"], "scope_denied");

    set_scopes(&store, &["overview:read"]).await;
    let (status, out) = send(
        &rt,
        "GET",
        "analytics/pool-mortality?window=6h",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        out["data"]["forwarded"],
        "/api/panel/analytics/pool-mortality?window=6h"
    );

    set_scopes(&store, &["analytics:read"]).await;
    let (status, out) = send(
        &rt,
        "GET",
        "analytics/pool-mortality?window=7d&pool_ids=p1",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        out["data"]["forwarded"],
        "/api/panel/analytics/pool-mortality?window=7d&pool_ids=p1"
    );

    cleanup.await;
}
