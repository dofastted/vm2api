use super::*;

fn mk_draft(id: &str, owner: Option<&str>, role: &str, platform: &str, exp: i64) -> AuthDraft {
    AuthDraft {
        draft_id: id.into(),
        platform: platform.into(),
        credential_kind: "oauth".into(),
        owner_user_id: owner.map(str::to_owned),
        caller_role: role.into(),
        proxy_id: Some("px-1".into()),
        target: Value::Null,
        proxy_url: "socks5://127.0.0.1:1080".into(),
        profile: json!({ "email": "alice@example.com" }),
        secret: DraftSecret::Claude {
            grant: Grant {
                oauth: json!({
                    "access_token": "secret-access-token-xyz",
                    "refresh_token": "secret-refresh-token-xyz",
                    "email": "alice@example.com"
                }),
                on_controller: true,
                attempt: None,
            },
            source: "oauth-auth-url".into(),
        },
        created_at_ms: exp - DRAFT_TTL_MS,
        expires_at_ms: exp,
    }
}

#[test]
fn draft_store_enforces_caller_isolation_platform_match_ttl_and_single_use() {
    let store = AuthDraftStore::default();
    let now = 1_700_000_000_000i64;
    store.insert(
        mk_draft("d-1", Some("u-1"), "admin", "anthropic", now + 60_000),
        now,
    );

    let wrong_user = store.peek_verified("d-1", Some("u-2"), "admin", Some("anthropic"), now);
    assert_eq!(wrong_user.unwrap_err().1, "draft_owner_mismatch");

    let wrong_plat = store.peek_verified("d-1", Some("u-1"), "admin", Some("openai"), now);
    assert_eq!(wrong_plat.unwrap_err().1, "draft_platform_mismatch");

    let taken = store
        .take_verified("d-1", Some("u-1"), "admin", Some("anthropic"), now)
        .expect("owner can take draft");
    assert_eq!(taken.draft_id, "d-1");
    let second = store.take_verified("d-1", Some("u-1"), "admin", Some("anthropic"), now);
    assert_eq!(second.unwrap_err().1, "draft_expired");

    store.insert(
        mk_draft("d-exp", Some("u-1"), "admin", "anthropic", now + 1000),
        now,
    );
    let expired = store.peek_verified("d-exp", Some("u-1"), "admin", None, now + 2000);
    assert_eq!(expired.unwrap_err().1, "draft_expired");
}

#[test]
fn non_secret_profile_extractors_never_leak_tokens_or_keys() {
    let claude_oauth = json!({
        "access_token": "sk-ant-oat01-SUPER-SECRET-TOKEN",
        "refresh_token": "sk-ant-ort01-SUPER-SECRET-REFRESH",
        "api_key": "sk-ant-api03-SECRET",
        "email": "edwardlewis@piplm.cloud",
        "account_uuid": "acct-uuid-1",
        "org_uuid": "org-uuid-1",
        "subscription_type": "pro",
        "expires_at": 1_800_000_000_000i64,
        "scope": "user:profile user:inference"
    });
    let profile = extract_claude_non_secret_profile(
        &claude_oauth,
        Some("px-134"),
        Some("#134 · 77.242.1.1:1080"),
        "oauth",
        "oauth-auth-url",
    );
    let serialized = serde_json::to_string(&profile).unwrap();
    assert!(!serialized.contains("SUPER-SECRET"));
    assert!(!serialized.contains("sk-ant-"));
    assert!(!serialized.contains("access_token"));
    assert!(!serialized.contains("refresh_token"));
    assert_eq!(profile["email"], json!("edwardlewis@piplm.cloud"));
    assert_eq!(profile["suggested_name"], json!("edwardlewis"));
    assert_eq!(profile["tier"], json!("pro"));
    assert_eq!(profile["has_refresh"], json!(true));

    let codex_raw = json!({
        "access_token": "eyJ-SECRET-ACCESS",
        "refresh_token": "rt_SECRET_REFRESH",
        "id_token": "eyJ-SECRET-ID",
        "email": "gpt@example.com",
        "chatgpt_account_id": "org-gpt-9",
        "chatgpt_plan_type": "team",
        "chatgpt_subscription_active_until": "2027-01-30T00:00:00Z",
        "has_refresh": true
    });
    let codex_profile = sanitize_codex_non_secret_profile(&codex_raw, Some("px-2"), Some("US-1"));
    let codex_str = serde_json::to_string(&codex_profile).unwrap();
    assert!(!codex_str.contains("SECRET"));
    assert!(!codex_str.contains("access_token"));
    assert!(!codex_str.contains("refresh_token"));
    assert!(!codex_str.contains("id_token"));
    assert_eq!(codex_profile["email"], json!("gpt@example.com"));
    assert_eq!(codex_profile["plan_type"], json!("team"));
}

#[test]
fn validate_account_config_rejects_invalid_fields_before_slot_creation() {
    let ok_claude = serde_json::from_value::<Map<String, Value>>(json!({
            "name": "prod-max-01",
            "subscription_expires_at": "2027-02-01",
            "active_hours": { "start": "08:00", "end": "23:00", "timezone": "Asia/Shanghai", "days": [1,2,3,4,5] },
            "max_concurrency": 4,
            "max_rpm": 12,
            "session_slots": 3,
            "quota_override": { "limit_5h": 0.9, "limit_7d": 0.85, "daily_session_limit": 42 },
            "schedule_level": 5,
            "auth_scheme": "authorization_bearer"
        }))
        .unwrap();
    assert!(validate_account_config(&ok_claude, false).is_ok());

    let bad_hours = serde_json::from_value::<Map<String, Value>>(json!({
        "active_hours": { "start": "10:00", "end": "10:00" }
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&bad_hours, false).unwrap_err().1,
        "invalid_active_hours"
    );

    let codex_with_level = serde_json::from_value::<Map<String, Value>>(json!({
        "schedule_level": 10
    }))
    .unwrap();
    assert!(validate_account_config(&codex_with_level, true).is_ok());
    assert_eq!(
        extract_patch_body(&codex_with_level, true).get("schedule_level"),
        Some(&json!(10))
    );
    for bad_level in [json!(0), json!(11), json!(3.5)] {
        let cfg = serde_json::from_value::<Map<String, Value>>(json!({
            "schedule_level": bad_level
        }))
        .unwrap();
        assert_eq!(
            validate_account_config(&cfg, true).unwrap_err().1,
            "invalid_schedule_level"
        );
    }

    let claude_with_image_limit = serde_json::from_value::<Map<String, Value>>(json!({
        "quota_override": { "daily_image_limit": 10 }
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&claude_with_image_limit, false)
            .unwrap_err()
            .1,
        "claude_image_limit_forbidden"
    );

    let claude_with_gemini_scheme = serde_json::from_value::<Map<String, Value>>(json!({
        "auth_scheme": "x_goog_api_key"
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&claude_with_gemini_scheme, false)
            .unwrap_err()
            .1,
        "invalid_auth_scheme"
    );

    let bad_schedulable = serde_json::from_value::<Map<String, Value>>(json!({
        "schedulable": "yes"
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&bad_schedulable, false)
            .unwrap_err()
            .1,
        "invalid_request"
    );

    let bad_note = serde_json::from_value::<Map<String, Value>>(json!({
        "note": 123
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&bad_note, false).unwrap_err().1,
        "invalid_note"
    );

    let low_quota = serde_json::from_value::<Map<String, Value>>(json!({
        "quota_override": { "limit_5h": 0.2 }
    }))
    .unwrap();
    assert_eq!(
        validate_account_config(&low_quota, false).unwrap_err().1,
        "invalid_quota_override"
    );
}

#[test]
fn draft_store_take_verified_is_atomic_under_concurrent_double_submit() {
    use std::sync::{Arc, Barrier};

    let store = Arc::new(AuthDraftStore::default());
    let now = 1_700_000_000_000i64;
    store.insert(
        mk_draft("d-race", Some("u-1"), "admin", "anthropic", now + 60_000),
        now,
    );

    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let s = Arc::clone(&store);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            s.take_verified("d-race", Some("u-1"), "admin", Some("anthropic"), now)
        }));
    }
    let mut successes = 0usize;
    let mut expired = 0usize;
    for h in handles {
        match h.join().unwrap() {
            Ok(_) => successes += 1,
            Err((404, "draft_expired", _)) => expired += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(
        successes, 1,
        "exactly one concurrent commit may consume a single-use draft"
    );
    assert_eq!(expired, threads - 1);
}

mod routes {
    use super::*;

    #[tokio::test]
    async fn account_import_http_e2e_oauth_draft_commit_patch_replay_and_rollback() {
        use crate::IntegrationDelegated;
        use crate::app::panel_app;
        use crate::config::{Env, PanelConfig};
        use crate::handlers::slots::create::SlotCreateRuntime;
        use crate::handlers::slots::credw::port::{
            CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ResolvedImportProxy,
            SlotCredRuntime,
        };
        use crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle;
        use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use async_trait::async_trait;
        use http::{Request, StatusCode};
        use http_body_util::BodyExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tower::ServiceExt as _;
        use vm2_oauth::refresh::RefreshCoordinator;
        use vm2_oauth::worker::{EgressView, WorkerExecutor};
        use vm2_slot::lifecycle::create::{BuiltRecord, Caller, RecordFactory};

        struct StubFactory {
            platform: String,
            proxy_id: Option<String>,
        }
        impl RecordFactory for StubFactory {
            fn build<'a>(
                &'a self,
                id: &'a str,
                _index: u64,
                _live: &'a [JsObject],
            ) -> vm2_slot::lifecycle::BoxFut<'a, Result<BuiltRecord, vm2_slot::lifecycle::StepError>>
            {
                let mut record = JsObject::new();
                record.set("id", id);
                record.set("platform", self.platform.as_str());
                record.set("schedulable", true);
                if let Some(ref pid) = self.proxy_id {
                    let mut p = JsObject::new();
                    p.set("id", pid.as_str());
                    p.set("url", "socks5h://127.0.0.1:1080");
                    record.set("proxy", JsValue::Object(p));
                }
                Box::pin(async move {
                    Ok(BuiltRecord {
                        record,
                        ..BuiltRecord::default()
                    })
                })
            }
        }

        struct StubCreateRt {
            supplier_checked: Arc<AtomicBool>,
        }
        #[async_trait]
        impl SlotCreateRuntime for StubCreateRt {
            async fn factory(
                &self,
                body: &JsObject,
                _caller: Caller,
            ) -> Box<dyn RecordFactory + '_> {
                let platform = body
                    .get("platform")
                    .and_then(JsValue::as_str)
                    .unwrap_or("anthropic")
                    .to_owned();
                let proxy_id = body
                    .get("proxy_id")
                    .and_then(JsValue::as_str)
                    .map(str::to_owned);
                Box::new(StubFactory { platform, proxy_id })
            }
            async fn historic_ids(&self) -> Vec<String> {
                vec![]
            }
            async fn codex_id_in_use(&self, _id: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn user_vm_create_quota(&self, _id: &str) -> Option<f64> {
                None
            }
            fn afo_enabled(&self) -> bool {
                false
            }
            fn check_supplier(
                &self,
                body: &Value,
                _owner: Option<&str>,
            ) -> Result<(), (u16, String, String)> {
                if body.get("supplier_name").is_some() {
                    self.supplier_checked.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
            fn apply_supplier(
                &self,
                _vm_id: &str,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn exit_row(&self, _vm_id: &str, _proxy_id: &str) -> Option<Value> {
                None
            }
        }

        struct StubImportCredRt {
            refuse_slot_proxy: AtomicBool,
        }
        #[async_trait]
        impl SlotCredRuntime for StubImportCredRt {
            fn routing(&self) -> Value {
                json!({})
            }
            fn require_slot_proxy(
                &self,
                _vm: &Value,
                _body: &Value,
            ) -> Result<String, ProxyRefusal> {
                if self.refuse_slot_proxy.load(Ordering::SeqCst) {
                    return Err(ProxyRefusal {
                        status: 409,
                        message: "slot proxy blocked".into(),
                        reason: Some("proxy_required".into()),
                    });
                }
                Ok("socks5h://127.0.0.1:1080".into())
            }
            fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
                Some("px-jp-01".into())
            }
            fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
                None
            }
            fn egress_view(&self, _vm: &Value) -> EgressView {
                EgressView::Explicit("socks5h://127.0.0.1:1080".into())
            }
            fn invalidate_live_credentials(&self) {}
            async fn generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _flavor: &Value,
            ) -> Result<Value, HelperError> {
                Ok(json!({
                    "auth_url": "https://claude.ai/oauth/authorize?state=test-state",
                    "session_id": "sess-claude-1"
                }))
            }
            async fn exchange_auth_code(
                &self,
                _vm: &Value,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn complete_setup_token(
                &self,
                _vm_id: &str,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn session_key_to_oauth(
                &self,
                _vm: &Value,
                _session_key: &str,
                _inference: bool,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn enrich_identity(&self, oauth: Value, _proxy_url: &str) -> Value {
                oauth
            }
            async fn finish_oauth_import(&self, _attempt: &str, _ok: bool) -> Option<Value> {
                None
            }
            fn ensure_machine_profile(
                &self,
                _vm: &mut Value,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
                _org_uuid: Option<&str>,
                _timezone_hint: Option<&str>,
                _force_reseed: bool,
            ) -> ProfileEnsured {
                ProfileEnsured::default()
            }
            fn sync_claude_profile_json(&self, _vm: &Value, _wipe_account_state: bool) {}
            fn kernel_supports_machine_profile(
                &self,
                _vm: &Value,
                _health: Option<&Value>,
            ) -> bool {
                false
            }
            fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}
            fn apply_official_fingerprint(&self, _vm_id: &str) {}
            async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}
            fn host_native(&self, _vm: &Value) -> bool {
                false
            }
            fn host_supports_official_cc(&self, _vm: &Value) -> bool {
                false
            }
            async fn host_wipe_credentials(&self, _vm: &Value) {}
            async fn host_sync_credentials(&self, _vm: &Value) -> Result<(), String> {
                Ok(())
            }
            async fn host_sync_claude_profile(&self, _vm: &Value) {}
            fn custom_kvm_slot(&self, _vm: &Value) -> bool {
                false
            }
            async fn sync_custom_kvm(&self, _vm: &Value, _targets: &[&str]) {}
            fn proxy_desynced(&self, _vm: &Value) -> bool {
                false
            }
            fn adopt_pool_proxy(&self, _vm_id: &str, _existing: &mut Value) {}
            async fn kernel_health(&self, _vm: &Value, _timeout_ms: Option<u64>) -> Option<Value> {
                None
            }
            fn kernel_reachable(&self, _health: Option<&Value>) -> bool {
                false
            }
            fn kernel_busy(&self, _health: Option<&Value>) -> bool {
                false
            }
            async fn prepare_slot(&self, _vm: &Value, _reload: bool) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn write_kernel_config(&self, _vm: &Value, _publish: bool, _caps: Option<&Value>) {}
            async fn kernel_slot_reset(&self, _vm: &Value, _health: Option<&Value>) {}
            fn trigger_kernel_slot_reset(&self, _vm: &Value) {}
            async fn restart_kernel(&self, _vm: &Value) -> Value {
                json!({ "ok": true })
            }
            fn wrap_hop_inflight(&self, _vm: &Value) -> f64 {
                0.0
            }
            fn reload_kernel_when_idle(&self, _vm: &Value) {}
            async fn client_credentials_sync(&self, _vm: &Value) -> Value {
                json!({ "ok": true })
            }
            fn write_seed_files(
                &self,
                _vm: &Value,
                _existing: Option<&Value>,
                _replace: Option<bool>,
            ) -> Value {
                json!({ "wrote": true })
            }
            fn host_kind(&self, _vm: &Value) -> String {
                "docker".into()
            }
            async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({ "published": true }))
            }
            async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
                None
            }
            async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
                json!({})
            }
            async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> Value {
                json!({})
            }
            fn clear_auth_cooldowns(&self, _vm_id: &str, _account_id: &str) {}
            fn rebind_account(&self, _account_uuid: &str, _vm_id: &str, _email: Option<&str>) {}
            fn set_max_rpm(&self, _account_uuid: &str, _rpm: f64) {}
            fn ensure_slot(
                &self,
                _vm_id: &str,
                _email: Option<&str>,
                _display_name: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn sync_slot_metadata(&self, _vm_id: &str, _email: Option<&str>, _clear_email: bool) {}
            fn lifecycle(&self, _call: vm2_oauth::lifecycle::TrackerCall) {}
            async fn delete_sticky(&self, _vm_id: &str) {}
            fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}
            async fn sync_config_now(&self, _reason: &str) {}
            async fn unrest_node(&self, _vm_id: &str) {}
            fn account_repo_clear_email(&self, _vm_id: &str) {}
            fn schedule_official_cc(
                &self,
                _vm_id: &str,
                _mode: &str,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
            ) -> Value {
                json!({})
            }
            fn probe_usage(&self, _vm_id: &str) {}
            async fn codex_generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _body: &Value,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({
                    "auth_url": "https://auth.openai.com/oauth/authorize?state=cx-state",
                    "session_id": "sess-codex-1"
                }))
            }
            async fn codex_import_credential(
                &self,
                _vm: &Value,
                _body: &Value,
                _proxy_url: &str,
                _actor: &str,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({ "ok": true }))
            }
            fn resolve_import_proxy_by_id(
                &self,
                _proxy_id: Option<&str>,
            ) -> Result<ResolvedImportProxy, ProxyRefusal> {
                Ok(ResolvedImportProxy {
                    proxy_id: Some("px-jp-01".into()),
                    proxy_url: "socks5h://127.0.0.1:1080".into(),
                    proxy_hint: Some("JP-1 · 127.0.0.1:1080".into()),
                })
            }
            async fn draft_exchange_claude(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
                _flavor: &str,
            ) -> Result<Grant, HelperError> {
                Ok(Grant {
                    oauth: json!({
                        "access_token": "sk-ant-oat01-SECRET-NEVER-LEAK-THIS",
                        "refresh_token": "sk-ant-ort01-SECRET-REFRESH-NEVER-LEAK",
                        "expires_at": 1_800_000_000_000i64,
                        "email": "e2e-claude@example.com",
                        "account_uuid": "acct-e2e-1",
                        "org_uuid": "org-e2e-1",
                        "subscription_type": "max",
                        "subscription_expires_at": "2027-03-01",
                        "source": "oauth-auth-url"
                    }),
                    on_controller: true,
                    attempt: None,
                })
            }
            async fn draft_exchange_codex(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
            ) -> Result<Value, CodexCredError> {
                Ok(json!({
                    "tokens_json": {
                        "tokens": {
                            "access_token": "eyJ-CODEX-SECRET-ACCESS",
                            "refresh_token": "rt_CODEX_SECRET_REFRESH",
                            "id_token": "eyJ-CODEX-SECRET-ID"
                        }
                    },
                    "profile": {
                        "email": "e2e-codex@example.com",
                        "chatgpt_account_id": "acct-cx-e2e",
                        "chatgpt_plan_type": "pro",
                        "has_refresh": true
                    }
                }))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-account-import-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();

        struct StoreSlotData(Arc<vm2_slot::vm_file::VmStore>);
        #[async_trait]
        impl SlotDataSource for StoreSlotData {
            async fn records(&self) -> Vec<Value> {
                vm2_slot::vm_file::scan_vm_records(&self.0.vms_dir())
                    .0
                    .into_iter()
                    .map(|(_, o)| to_serde(&JsValue::Object(o)))
                    .collect()
            }
            async fn inputs(&self, _recs: &[Value], _detail: bool) -> ListInputs {
                ListInputs::default()
            }
        }

        let lc = test_lifecycle(&dir);
        let cred_rt = Arc::new(StubImportCredRt {
            refuse_slot_proxy: AtomicBool::new(false),
        });
        let supplier_checked = Arc::new(AtomicBool::new(false));
        let oauth = Arc::new(RefreshCoordinator::new(
            &dir,
            Arc::new(WorkerExecutor::new(&dir)),
        ));
        let mut svc = SlotsService::new(
            Arc::new(StoreSlotData(lc.deps.store.clone())),
            Arc::new(|| 1_700_000_000_000),
        )
        .with_lifecycle(lc.clone())
        .with_cred_runtime(cred_rt.clone(), oauth);
        svc.create_runtime = Some(Arc::new(StubCreateRt {
            supplier_checked: supplier_checked.clone(),
        }));

        let state = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();
        let app = panel_app(state);

        let post_json = |app: axum::Router, uri: &str, payload: Value| {
            let uri = uri.to_owned();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .extension(IntegrationDelegated)
                    .body(Body::from(payload.to_string()))
                    .unwrap();
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = res.into_body().collect().await.unwrap().to_bytes();
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                (status, text, val)
            }
        };

        let (st1, _, v1) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "anthropic" }),
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "auth-url response: {v1}");
        let scope_id = v1["data"]["draft_scope_id"].as_str().unwrap().to_owned();
        let session_id = v1["data"]["session_id"].as_str().unwrap().to_owned();
        assert_eq!(v1["data"]["proxy_id"], json!("px-jp-01"));

        let (st2, raw2, v2) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/exchange",
            json!({
                "platform": "anthropic",
                "draft_scope_id": scope_id,
                "session_id": session_id,
                "code": "auth-code-123#test-state"
            }),
        )
        .await;
        assert_eq!(st2, StatusCode::OK, "exchange response: {v2}");
        assert!(!raw2.contains("SECRET-NEVER-LEAK"));
        assert!(!raw2.contains("sk-ant-"));
        assert_eq!(
            v2["data"]["profile"]["email"],
            json!("e2e-claude@example.com")
        );
        let draft_id = v2["data"]["draft_id"].as_str().unwrap().to_owned();

        let (st3, _, v3) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "draft_id": draft_id,
                "create": { "platform": "anthropic", "start": false },
                "config": {
                    "name": "e2e-max-slot",
                    "supplier_name": "self-owned",
                    "note": "imported via e2e",
                    "schedulable": false,
                    "max_concurrency": 6,
                    "active_hours": { "start": "08:30", "end": "22:30", "timezone": "Asia/Tokyo", "days": [1,2,3,4,5] },
                    "quota_override": { "limit_5h": 0.9, "limit_7d": 0.85 }
                }
            }),
        )
        .await;
        assert_eq!(st3, StatusCode::OK, "commit response: {v3}");
        assert_eq!(v3["data"]["created_new"], json!(true));
        assert_eq!(v3["data"]["credential_committed"], json!(true));
        assert!(
            supplier_checked.load(Ordering::SeqCst),
            "check_supplier must inspect config_obj"
        );
        let new_vm_id = v3["data"]["vm"]["id"].as_str().unwrap().to_owned();
        let persisted_rec: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("vms/{new_vm_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted_rec["name"], json!("e2e-max-slot"));
        assert_eq!(persisted_rec["note"], json!("imported via e2e"));
        assert_eq!(persisted_rec["schedulable"], json!(false));
        assert_eq!(persisted_rec["policy"]["maxConcurrency"], json!(6));
        assert_eq!(persisted_rec["proxy"]["id"], json!("px-jp-01"));

        let (st_replay, _, v_replay) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "draft_id": draft_id,
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(st_replay, StatusCode::NOT_FOUND);
        assert_eq!(v_replay["error"]["code"], json!("draft_expired"));

        let (st_min, _, v_min) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "anthropic",
                "create": { "platform": "anthropic", "start": false },
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(
            st_min,
            StatusCode::OK,
            "minimal default commit response: {v_min}"
        );

        let (st_cx1, _, v_cx1) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "openai" }),
        )
        .await;
        assert_eq!(st_cx1, StatusCode::OK);
        let (st_cx2, raw_cx2, v_cx2) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/exchange",
            json!({
                "platform": "openai",
                "draft_scope_id": v_cx1["data"]["draft_scope_id"],
                "session_id": v_cx1["data"]["session_id"],
                "code": "cx-code-123"
            }),
        )
        .await;
        assert_eq!(st_cx2, StatusCode::OK);
        assert!(!raw_cx2.contains("CODEX-SECRET"));
        let cx_draft_id = v_cx2["data"]["draft_id"].as_str().unwrap().to_owned();

        let count_slots = || {
            vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
                .0
                .len()
        };
        let slots_before_fail = count_slots();
        let (status, _, rejected) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai", "draft_id": cx_draft_id,
                "create": { "platform": "openai", "proxy_id": "px-other", "start": false }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");
        assert_eq!(count_slots(), slots_before_fail);
        cred_rt.refuse_slot_proxy.store(true, Ordering::SeqCst);
        let (st_cx_fail, _, v_cx_fail) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai",
                "draft_id": cx_draft_id,
                "create": { "platform": "openai", "start": false },
                "config": { "schedulable": true }
            }),
        )
        .await;
        assert_eq!(
            st_cx_fail,
            StatusCode::CONFLICT,
            "proxy refusal must fail closed: {v_cx_fail}"
        );
        assert_eq!(v_cx_fail["error"]["code"], json!("proxy_required"));
        assert_eq!(
            count_slots(),
            slots_before_fail,
            "failed new slot MUST be rolled back"
        );

        cred_rt.refuse_slot_proxy.store(false, Ordering::SeqCst);
        let (st_cx_retry, _, v_cx_retry) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/commit",
            json!({
                "platform": "openai",
                "draft_id": cx_draft_id,
                "create": { "platform": "openai", "start": false },
                "config": { "schedulable": true, "max_sessions": 8 }
            }),
        )
        .await;
        assert_eq!(
            st_cx_retry,
            StatusCode::OK,
            "retried codex commit response: {v_cx_retry}"
        );
        assert_eq!(v_cx_retry["data"]["created_new"], json!(true));
        assert_eq!(v_cx_retry["data"]["credential_committed"], json!(true));
        let id = v_cx_retry["data"]["vm"]["id"].as_str().unwrap();
        for action in ["oauth/generate-auth-url", "oauth/exchange-code", "start"] {
            let (status, _, rejected) = post_json(
                app.clone(),
                &format!("/api/panel/vms/{id}/{action}"),
                json!({"expected_proxy_id":"px-other", "flavor":"codex"}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{action}: {rejected}");
            assert_eq!(
                rejected["error"]["code"],
                if action == "start" {
                    "proxy_mismatch"
                } else {
                    "session_proxy_mismatch"
                }
            );
        }
        let (status, _, rejected) = post_json(
            app.clone(),
            "/api/panel/vms/import",
            json!({"vm_id":id, "type":"codex", "expected_proxy_id":"px-other"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");
        let (status, _, rejected) = post_json(app.clone(), "/api/panel/vms/account-import/exchange", json!({"platform":"openai", "target_vm_id":id, "previous_proxy_id":"px-other", "session_id":"s", "draft_scope_id":"d", "code":"code"})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejected["error"]["code"], "session_proxy_mismatch");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn account_import_rejects_siwc_and_empty_commits_before_side_effects() {
        use crate::IntegrationDelegated;
        use crate::app::panel_app;
        use crate::config::{Env, PanelConfig};
        use crate::handlers::slots::create::SlotCreateRuntime;
        use crate::handlers::slots::credw::port::{
            CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ResolvedImportProxy,
            SlotCredRuntime,
        };
        use crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle;
        use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
        use crate::state::PanelStateBuilder;
        use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
        use async_trait::async_trait;
        use http::{Request, StatusCode};
        use http_body_util::BodyExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt as _;
        use vm2_oauth::refresh::RefreshCoordinator;
        use vm2_oauth::worker::{EgressView, WorkerExecutor};
        use vm2_slot::lifecycle::create::{BuiltRecord, Caller, RecordFactory};

        struct CountingFactory;
        impl RecordFactory for CountingFactory {
            fn build<'a>(
                &'a self,
                id: &'a str,
                _index: u64,
                _live: &'a [JsObject],
            ) -> vm2_slot::lifecycle::BoxFut<'a, Result<BuiltRecord, vm2_slot::lifecycle::StepError>>
            {
                let mut record = JsObject::new();
                record.set("id", id);
                record.set("platform", "openai");
                record.set("schedulable", true);
                Box::pin(async move {
                    Ok(BuiltRecord {
                        record,
                        ..BuiltRecord::default()
                    })
                })
            }
        }

        struct CountingCreateRt {
            create_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl SlotCreateRuntime for CountingCreateRt {
            async fn factory(
                &self,
                _body: &JsObject,
                _caller: Caller,
            ) -> Box<dyn RecordFactory + '_> {
                self.create_calls.fetch_add(1, Ordering::SeqCst);
                Box::new(CountingFactory)
            }
            async fn historic_ids(&self) -> Vec<String> {
                vec![]
            }
            async fn codex_id_in_use(&self, _id: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn user_vm_create_quota(&self, _id: &str) -> Option<f64> {
                None
            }
            fn afo_enabled(&self) -> bool {
                false
            }
            fn check_supplier(
                &self,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Result<(), (u16, String, String)> {
                Ok(())
            }
            fn apply_supplier(
                &self,
                _vm_id: &str,
                _body: &Value,
                _owner: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn exit_row(&self, _vm_id: &str, _proxy_id: &str) -> Option<Value> {
                None
            }
        }

        struct CountingCredRt {
            codex_auth_url_calls: AtomicUsize,
            claude_auth_url_calls: AtomicUsize,
            codex_exchange_calls: AtomicUsize,
            codex_import_calls: AtomicUsize,
        }
        #[async_trait]
        impl SlotCredRuntime for CountingCredRt {
            fn routing(&self) -> Value {
                json!({})
            }
            fn require_slot_proxy(
                &self,
                _vm: &Value,
                _body: &Value,
            ) -> Result<String, ProxyRefusal> {
                Ok("socks5h://127.0.0.1:1080".into())
            }
            fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
                Some("px-jp-01".into())
            }
            fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
                None
            }
            fn egress_view(&self, _vm: &Value) -> EgressView {
                EgressView::Explicit("socks5h://127.0.0.1:1080".into())
            }
            fn invalidate_live_credentials(&self) {}
            async fn generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                _flavor: &Value,
            ) -> Result<Value, HelperError> {
                self.claude_auth_url_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "auth_url": "https://claude.ai/oauth/authorize?state=ok",
                    "session_id": "sess-claude-ok"
                }))
            }
            async fn exchange_auth_code(
                &self,
                _vm: &Value,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn complete_setup_token(
                &self,
                _vm_id: &str,
                _session_id: &str,
                _code: &str,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn session_key_to_oauth(
                &self,
                _vm: &Value,
                _session_key: &str,
                _inference: bool,
            ) -> Result<Grant, HelperError> {
                Err(HelperError::new("unused", "unused"))
            }
            async fn enrich_identity(&self, oauth: Value, _proxy_url: &str) -> Value {
                oauth
            }
            async fn finish_oauth_import(&self, _attempt: &str, _ok: bool) -> Option<Value> {
                None
            }
            fn ensure_machine_profile(
                &self,
                _vm: &mut Value,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
                _org_uuid: Option<&str>,
                _timezone_hint: Option<&str>,
                _force_reseed: bool,
            ) -> ProfileEnsured {
                ProfileEnsured::default()
            }
            fn sync_claude_profile_json(&self, _vm: &Value, _wipe_account_state: bool) {}
            fn kernel_supports_machine_profile(
                &self,
                _vm: &Value,
                _health: Option<&Value>,
            ) -> bool {
                false
            }
            fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}
            fn apply_official_fingerprint(&self, _vm_id: &str) {}
            async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}
            fn host_native(&self, _vm: &Value) -> bool {
                false
            }
            fn host_supports_official_cc(&self, _vm: &Value) -> bool {
                false
            }
            async fn host_wipe_credentials(&self, _vm: &Value) {}
            async fn host_sync_credentials(&self, _vm: &Value) -> Result<(), String> {
                Ok(())
            }
            async fn host_sync_claude_profile(&self, _vm: &Value) {}
            fn custom_kvm_slot(&self, _vm: &Value) -> bool {
                false
            }
            async fn sync_custom_kvm(&self, _vm: &Value, _targets: &[&str]) {}
            fn proxy_desynced(&self, _vm: &Value) -> bool {
                false
            }
            fn adopt_pool_proxy(&self, _vm_id: &str, _existing: &mut Value) {}
            async fn kernel_health(&self, _vm: &Value, _timeout_ms: Option<u64>) -> Option<Value> {
                None
            }
            fn kernel_reachable(&self, _health: Option<&Value>) -> bool {
                false
            }
            fn kernel_busy(&self, _health: Option<&Value>) -> bool {
                false
            }
            async fn prepare_slot(&self, _vm: &Value, _reload: bool) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn write_kernel_config(&self, _vm: &Value, _publish: bool, _caps: Option<&Value>) {}
            async fn kernel_slot_reset(&self, _vm: &Value, _health: Option<&Value>) {}
            fn trigger_kernel_slot_reset(&self, _vm: &Value) {}
            async fn restart_kernel(&self, _vm: &Value) -> Value {
                json!({ "ok": true })
            }
            fn wrap_hop_inflight(&self, _vm: &Value) -> f64 {
                0.0
            }
            fn reload_kernel_when_idle(&self, _vm: &Value) {}
            async fn client_credentials_sync(&self, _vm: &Value) -> Value {
                json!({ "ok": true })
            }
            fn write_seed_files(
                &self,
                _vm: &Value,
                _existing: Option<&Value>,
                _replace: Option<bool>,
            ) -> Value {
                json!({ "wrote": true })
            }
            fn host_kind(&self, _vm: &Value) -> String {
                "docker".into()
            }
            async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({ "published": true }))
            }
            async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
                None
            }
            async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
                json!({})
            }
            async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> Value {
                json!({})
            }
            fn clear_auth_cooldowns(&self, _vm_id: &str, _account_id: &str) {}
            fn rebind_account(&self, _account_uuid: &str, _vm_id: &str, _email: Option<&str>) {}
            fn set_max_rpm(&self, _account_uuid: &str, _rpm: f64) {}
            fn ensure_slot(
                &self,
                _vm_id: &str,
                _email: Option<&str>,
                _display_name: Option<&str>,
            ) -> Option<Value> {
                None
            }
            fn sync_slot_metadata(&self, _vm_id: &str, _email: Option<&str>, _clear_email: bool) {}
            fn lifecycle(&self, _call: vm2_oauth::lifecycle::TrackerCall) {}
            async fn delete_sticky(&self, _vm_id: &str) {}
            fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}
            async fn sync_config_now(&self, _reason: &str) {}
            async fn unrest_node(&self, _vm_id: &str) {}
            fn account_repo_clear_email(&self, _vm_id: &str) {}
            fn schedule_official_cc(
                &self,
                _vm_id: &str,
                _mode: &str,
                _account_uuid: Option<&str>,
                _email: Option<&str>,
            ) -> Value {
                json!({})
            }
            fn probe_usage(&self, _vm_id: &str) {}
            async fn codex_generate_auth_url(
                &self,
                _vm_id: &str,
                _proxy_url: &str,
                body: &Value,
            ) -> Result<Value, CodexCredError> {
                self.codex_auth_url_calls.fetch_add(1, Ordering::SeqCst);
                let is_siwc = ["flavor", "type"]
                    .iter()
                    .find_map(|k| body.get(*k).and_then(Value::as_str))
                    .is_some_and(|f| f.trim().eq_ignore_ascii_case("siwc"));
                Ok(json!({
                    "auth_url": if is_siwc {
                        "https://auth.openai.com/oauth/authorize?siwc=1"
                    } else {
                        "https://auth.openai.com/oauth/authorize?state=cx-ok"
                    },
                    "session_id": if is_siwc { "sess-siwc-bypass" } else { "sess-codex-ok" }
                }))
            }
            async fn codex_import_credential(
                &self,
                _vm: &Value,
                _body: &Value,
                _proxy_url: &str,
                _actor: &str,
            ) -> Result<Value, CodexCredError> {
                self.codex_import_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true }))
            }
            fn resolve_import_proxy_by_id(
                &self,
                _proxy_id: Option<&str>,
            ) -> Result<ResolvedImportProxy, ProxyRefusal> {
                Ok(ResolvedImportProxy {
                    proxy_id: Some("px-jp-01".into()),
                    proxy_url: "socks5h://127.0.0.1:1080".into(),
                    proxy_hint: Some("JP-1 · 127.0.0.1:1080".into()),
                })
            }
            async fn draft_exchange_codex(
                &self,
                _draft_scope_id: &str,
                _session_id: &str,
                _code: &str,
                _proxy_url: &str,
            ) -> Result<Value, CodexCredError> {
                self.codex_exchange_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "tokens_json": { "tokens": { "access_token": "at", "refresh_token": "rt" } },
                    "profile": { "email": "cx@example.com", "has_refresh": true }
                }))
            }
        }

        struct EmptySlotData;
        #[async_trait]
        impl SlotDataSource for EmptySlotData {
            async fn records(&self) -> Vec<Value> {
                vec![]
            }
            async fn inputs(&self, _recs: &[Value], _detail: bool) -> ListInputs {
                ListInputs::default()
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-account-import-siwc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();

        let lc = test_lifecycle(&dir);
        let cred_rt = Arc::new(CountingCredRt {
            codex_auth_url_calls: AtomicUsize::new(0),
            claude_auth_url_calls: AtomicUsize::new(0),
            codex_exchange_calls: AtomicUsize::new(0),
            codex_import_calls: AtomicUsize::new(0),
        });
        let create_calls = Arc::new(AtomicUsize::new(0));
        let oauth = Arc::new(RefreshCoordinator::new(
            &dir,
            Arc::new(WorkerExecutor::new(&dir)),
        ));
        let mut svc = SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 1_700_000_000_000))
            .with_lifecycle(lc.clone())
            .with_cred_runtime(cred_rt.clone(), oauth);
        svc.create_runtime = Some(Arc::new(CountingCreateRt {
            create_calls: create_calls.clone(),
        }));

        let state = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([
                ("VM2API_API_KEY", "test-master-key"),
                ("VM2API_ADMIN_USER", "admin"),
                ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
            ])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(svc))
        .build();
        let app = panel_app(state);

        let post_json = |app: axum::Router, uri: &'static str, payload: Value| async move {
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .extension(IntegrationDelegated)
                .body(Body::from(payload.to_string()))
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, val)
        };

        for payload in [
            json!({ "platform": "openai", "flavor": "siwc" }),
            json!({ "platform": "openai", "type": "SIWC" }),
            json!({ "platform": "codex", "flavor": " siwc " }),
            json!({ "platform": "openai", "flavor": "", "type": "siwc" }),
            json!({ "platform": "anthropic", "flavor": "siwc" }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/auth-url",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(
                v["error"]["code"],
                json!("siwc_not_supported"),
                "payload={payload} resp={v}"
            );
        }
        assert_eq!(cred_rt.codex_auth_url_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cred_rt.claude_auth_url_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({
                "platform": "openai",
                "flavor": "siwc",
                "draft_scope_id": "draft-1",
                "session_id": "sess-1",
                "code": "cb-1"
            }),
            json!({
                "platform": "openai",
                "type": "SIWC",
                "draft_scope_id": "draft-1",
                "session_id": "sess-1",
                "code": "cb-1"
            }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/exchange",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(v["error"]["code"], json!("siwc_not_supported"));
        }
        assert_eq!(cred_rt.codex_exchange_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({
                "platform": "openai",
                "flavor": "siwc",
                "create": { "platform": "openai", "start": false }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "flavor": "siwc", "start": false }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "type": "siwc",
                    "access_token": "tok-1"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": "{\"source\":\"siwc\",\"access_token\":\"tok-2\"}"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": "{\"authenticationKind\":\"siwc\",\"access_token\":\"tok-3\"}"
                }
            }),
            json!({
                "platform": "openai",
                "create": { "platform": "openai", "start": false },
                "manual_credential": {
                    "mode": "json",
                    "auth_json": { "ext_agent_host_id": "host-1", "access_token": "tok-4" }
                }
            }),
        ] {
            let (st, v) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/commit",
                payload.clone(),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "payload={payload} resp={v}");
            assert_eq!(v["error"]["code"], json!("siwc_not_supported"));
        }
        assert_eq!(
            create_calls.load(Ordering::SeqCst),
            0,
            "SIWC commit must be rejected before creating a slot"
        );
        assert_eq!(cred_rt.codex_import_calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({}),
            json!(null),
            json!([]),
            json!({ "platform": "openai" }),
            json!({ "draft_id": "  ", "manual_credential": {}, "create": {}, "config": {} }),
            json!({ "config": { "unknown": true } }),
        ] {
            let (status, response) = post_json(
                app.clone(),
                "/api/panel/vms/account-import/commit",
                payload.clone(),
            )
            .await;
            assert_eq!(
                (
                    status,
                    create_calls.load(Ordering::SeqCst),
                    std::fs::read_dir(lc.deps.store.vms_dir()).unwrap().count(),
                ),
                (StatusCode::BAD_REQUEST, 0, 0),
                "payload={payload}"
            );
            assert_eq!(response["error"]["code"], "invalid_request");
        }

        let (st_cx, v_cx) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "openai", "flavor": "codex" }),
        )
        .await;
        assert_eq!(st_cx, StatusCode::OK, "codex auth-url resp={v_cx}");
        assert_eq!(v_cx["data"]["flavor"], json!("codex"));
        assert_eq!(cred_rt.codex_auth_url_calls.load(Ordering::SeqCst), 1);

        let (st_cl, v_cl) = post_json(
            app.clone(),
            "/api/panel/vms/account-import/auth-url",
            json!({ "platform": "anthropic", "flavor": "cai" }),
        )
        .await;
        assert_eq!(st_cl, StatusCode::OK, "claude auth-url resp={v_cl}");
        assert_eq!(v_cl["data"]["flavor"], json!("cai"));
        assert_eq!(cred_rt.claude_auth_url_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
