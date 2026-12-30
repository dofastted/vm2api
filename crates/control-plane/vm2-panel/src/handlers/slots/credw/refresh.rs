//! `POST /vms/:id/oauth/refresh` (panel-routes.mjs:10507-10708, Claude branch) over vm2-oauth's
//! refresh single writer: `refreshWorkerCredentialForVm` (server.mjs:1408) is
//! [`vm2_oauth::refresh::RefreshCoordinator::refresh_for_vm_with`]. The coordinator serializes
//! each slot and holds the host lock while the in-process executor guards the exchange with
//! the credential lock and attempt journal. The slot queue handles vm.json updates and revocation.

use super::commit::{CommitCtx, persist_profile_hook};
use super::{commit_ctx, err, ok, read_existing, seg4, vm_not_found};
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{path, string_or_empty, truthy};
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_oauth::lifecycle::{CredentialEnded, LifecycleSink, TrackerCall};
use vm2_oauth::mode::{is_api_key_mode, is_official_setup_token_mode, is_setup_token_mode};
use vm2_oauth::refresh::{EnsureOptions, RefreshVmHooks, SlotRecordWriter, SlotRef, VmUpdate};
use vm2_schedcfg::claude::resolve_account_session_key;
use vm2_slot::json_bridge::from_serde;

/// vm.json transforms of the refresh path, applied on the slot queue through the vm2-slot store.
pub struct StoreRecords(pub CommitCtx);

#[async_trait]
impl SlotRecordWriter for StoreRecords {
    async fn update_vm(&self, vm_id: &str, f: VmUpdate) -> Result<(), String> {
        let cx = self.0.clone();
        let id = vm_id.to_owned();
        self.0
            .lc
            .exec
            .run(vm_id, move || async move {
                let Some(mut vm) = cx.read(&id) else {
                    return Err("vm_not_found".to_owned());
                };
                f(&mut vm);
                if cx.write(&id, &vm) {
                    Ok(())
                } else {
                    Err("vm_write_failed".to_owned())
                }
            })
            .await
            .map_err(|e| e.to_string())?
    }
}

/// The tracker calls of the refresh path (`markVmRefreshError` revocations) to the runtime's tracker.
pub struct RuntimeLifecycle(pub Arc<dyn super::port::SlotCredRuntime>);

impl LifecycleSink for RuntimeLifecycle {
    fn call(&self, call: TrackerCall) {
        self.0.lifecycle(call);
    }
}

/// Shared SSOT refresh entry for legacy `POST /admin/vm/oauth/refresh` (`panel-routes.mjs:12488-12504`),
/// routing Codex slots to `codex_refresh_credential` and Claude slots to `RefreshCoordinator`.
pub async fn refresh_slot_for_admin(cx: &CommitCtx, id: &str, vm: &Value) -> Value {
    let rt = Arc::clone(&cx.rt);
    if vm2_slot::kind::is_codex_vm(&from_serde(vm)) {
        return match rt.codex_refresh_credential(vm).await {
            Ok(data) => {
                rt.invalidate_live_credentials();
                let latest = read_existing(cx, id);
                let acct = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "chatgpt_account_id"]))
                    .or_else(|| path(Some(vm), &["codex", "chatgpt_account_id"]))
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string_or_empty(Some(v)))
                    .unwrap_or_else(|| id.to_owned());
                rt.clear_auth_cooldowns(id, &acct);
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.to_owned(),
                    provider: "openai".into(),
                    ok: true,
                });
                let refreshed_email = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "email"]))
                    .or_else(|| {
                        data.get("vm")
                            .and_then(|v| path(Some(v), &["codex", "email"]))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(ref e) = refreshed_email {
                    rt.sync_slot_metadata(id, Some(e), false);
                }
                match data {
                    Value::Object(mut m) => {
                        m.insert("ok".into(), Value::Bool(true));
                        m.entry("vm_id").or_insert_with(|| json!(id));
                        Value::Object(m)
                    }
                    other => json!({ "ok": true, "vm_id": id, "data": other }),
                }
            }
            Err(e) => {
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.to_owned(),
                    provider: "openai".into(),
                    ok: false,
                });
                if e.code == "oauth_revoked" {
                    rt.lifecycle(TrackerCall::CredentialEnded(CredentialEnded {
                        slot_id: id.to_owned(),
                        provider: "openai".into(),
                        status: "revoked".into(),
                        reason: "oauth_revoked".into(),
                        end_detail: Some(e.message.clone()),
                        actor: "operator".into(),
                    }));
                    rt.invalidate_live_credentials();
                }
                let mut out = serde_json::Map::new();
                out.insert("ok".into(), Value::Bool(false));
                out.insert("vm_id".into(), json!(id));
                out.insert(
                    "error".into(),
                    json!({ "code": e.code, "message": e.message }),
                );
                if let Some(data) = e.data {
                    out.insert("data".into(), data);
                }
                Value::Object(out)
            }
        };
    }

    let mode = string_or_empty(path(Some(vm), &["claude", "mode"]));
    if is_api_key_mode(&mode) {
        return json!({
            "ok": false,
            "vm_id": id,
            "error": { "code": "credential_mode_unsupported", "message": "Console API Key 不能刷新" }
        });
    }
    if is_official_setup_token_mode(&mode)
        || (is_setup_token_mode(&mode) && !truthy(path(Some(vm), &["claude", "has_refresh"])))
    {
        return json!({
            "ok": false,
            "vm_id": id,
            "error": { "code": "credential_mode_unsupported", "message": "官方 Setup Token（无 refresh）不能刷新" }
        });
    }

    let slot = SlotRef {
        vm_id: id.to_owned(),
        home_dir: cx.home_dir(id),
        egress: rt.egress_view(vm),
    };
    let reap =
        vm2_oauth::revocation::normalize_dead_slot_reap_config(rt.routing().get("dead_slot_reap"));
    let hooks = RefreshVmHooks {
        machine_profile: Some(persist_profile_hook(Arc::clone(&rt))),
        now_ms: Some(Arc::clone(&cx.clock)),
    };
    let data = cx
        .oauth
        .refresh_for_vm_with(
            &slot,
            &EnsureOptions {
                force: true,
                ..Default::default()
            },
            &StoreRecords(cx.clone()),
            &RuntimeLifecycle(Arc::clone(&rt)),
            reap,
            &hooks,
        )
        .await;
    let ok_ = truthy(data.get("ok"));
    if ok_ {
        rt.invalidate_live_credentials();
        let latest = read_existing(cx, id);
        let account = resolve_account_session_key(latest.as_ref().unwrap_or(vm));
        rt.clear_auth_cooldowns(id, &account);
    } else if data.get("refresh_class") != Some(&json!("retryable")) {
        rt.invalidate_live_credentials();
    }
    if !ok_ || data.get("refreshed") != Some(&json!(false)) {
        rt.lifecycle(TrackerCall::CredentialRefresh {
            slot_id: id.to_owned(),
            provider: "anthropic".into(),
            ok: ok_,
        });
    }
    data
}

/// `POST /api/panel/vms/:id/oauth/refresh`.
pub async fn refresh(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(vm) = read_existing(&cx, &id) else {
        return vm_not_found();
    };
    let rt = Arc::clone(&cx.rt);
    if vm2_slot::kind::is_codex_vm(&from_serde(&vm)) {
        return match rt.codex_refresh_credential(&vm).await {
            Ok(data) => {
                rt.invalidate_live_credentials();
                let latest = read_existing(&cx, &id);
                let acct = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "chatgpt_account_id"]))
                    .or_else(|| path(Some(&vm), &["codex", "chatgpt_account_id"]))
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string_or_empty(Some(v)))
                    .unwrap_or_else(|| id.clone());
                rt.clear_auth_cooldowns(&id, &acct);
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.clone(),
                    provider: "openai".into(),
                    ok: true,
                });
                let refreshed_email = latest
                    .as_ref()
                    .and_then(|v| path(Some(v), &["codex", "email"]))
                    .or_else(|| {
                        data.get("vm")
                            .and_then(|v| path(Some(v), &["codex", "email"]))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(ref e) = refreshed_email {
                    rt.sync_slot_metadata(&id, Some(e), false);
                }
                ok(data)
            }
            Err(e) => {
                rt.lifecycle(TrackerCall::CredentialRefresh {
                    slot_id: id.clone(),
                    provider: "openai".into(),
                    ok: false,
                });
                if e.code == "oauth_revoked" {
                    rt.lifecycle(TrackerCall::CredentialEnded(CredentialEnded {
                        slot_id: id.clone(),
                        provider: "openai".into(),
                        status: "revoked".into(),
                        reason: "oauth_revoked".into(),
                        end_detail: Some(e.message.clone()),
                        actor: "operator".into(),
                    }));
                    rt.invalidate_live_credentials();
                }
                if let Some(data) = e.data {
                    json(
                        super::st(e.status),
                        &json!({ "ok": false, "error": { "code": e.code, "message": e.message }, "data": data }),
                    )
                } else {
                    err(e.status, &e.code, &e.message)
                }
            }
        };
    }
    let mode = string_or_empty(path(Some(&vm), &["claude", "mode"]));
    if is_api_key_mode(&mode) {
        return err(
            400,
            "credential_mode_unsupported",
            "Console API Key 不能刷新",
        );
    }
    if is_official_setup_token_mode(&mode)
        || (is_setup_token_mode(&mode) && !truthy(path(Some(&vm), &["claude", "has_refresh"])))
    {
        return err(
            400,
            "credential_mode_unsupported",
            "官方 Setup Token（无 refresh）不能刷新",
        );
    }
    let slot = SlotRef {
        vm_id: id.clone(),
        home_dir: cx.home_dir(&id),
        egress: rt.egress_view(&vm),
    };
    let reap =
        vm2_oauth::revocation::normalize_dead_slot_reap_config(rt.routing().get("dead_slot_reap"));
    let hooks = RefreshVmHooks {
        machine_profile: Some(persist_profile_hook(Arc::clone(&rt))),
        now_ms: Some(Arc::clone(&cx.clock)),
    };
    let data = cx
        .oauth
        .refresh_for_vm_with(
            &slot,
            &EnsureOptions {
                force: true,
                ..Default::default()
            },
            &StoreRecords(cx.clone()),
            &RuntimeLifecycle(Arc::clone(&rt)),
            reap,
            &hooks,
        )
        .await;
    let ok_ = truthy(data.get("ok"));
    if ok_ {
        rt.invalidate_live_credentials();
        let latest = read_existing(&cx, &id);
        let account = resolve_account_session_key(latest.as_ref().unwrap_or(&vm));
        rt.clear_auth_cooldowns(&id, &account);
    } else if data.get("refresh_class") != Some(&json!("retryable")) {
        rt.invalidate_live_credentials();
    }
    if !ok_ || data.get("refreshed") != Some(&json!(false)) {
        rt.lifecycle(TrackerCall::CredentialRefresh {
            slot_id: id.clone(),
            provider: "anthropic".into(),
            ok: ok_,
        });
    }
    if !ok_ {
        return json(
            StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": data.get("error").cloned().unwrap_or(Value::Null), "data": data }),
        );
    }
    ok(data)
}

#[cfg(test)]
pub(crate) mod admin_refresh_tests {
    use super::*;
    use crate::handlers::slots::credw::port::{
        CodexCredError, Grant, HelperError, ProfileEnsured, ProxyRefusal, ServiceOutcome,
        SlotCredRuntime,
    };
    use std::sync::Mutex;
    use vm2_oauth::refresh::RefreshCoordinator;
    use vm2_oauth::worker::{EgressView, WorkerExecutor};
    use vm2_slot::env::SlotEnv;
    use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
    use vm2_slot::jscompat_local::json::{JsObject, JsValue};
    use vm2_slot::lifecycle::remove::IdentitySource;
    use vm2_slot::lifecycle::{
        Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt,
        LifecycleSink as SlotLifecycleSink, PanelPort, Reloaded, SchedulerPort, SlotLifecycle,
        SlotRuntime, StartOpts, StepError, VmPgMirror, WatchdogPort,
    };
    use vm2_slot::trash::SlotTrash;
    use vm2_slot::util::SystemClock;
    use vm2_slot::vm_file::VmStore;

    struct StubCredRt {
        codex_result: Mutex<Option<Result<Value, CodexCredError>>>,
        invalidated: Mutex<usize>,
        cleared: Mutex<Vec<(String, String)>>,
        synced_emails: Mutex<Vec<(String, Option<String>)>>,
        calls: Mutex<Vec<String>>,
    }

    impl StubCredRt {
        fn with_codex(res: Result<Value, CodexCredError>) -> Self {
            Self {
                codex_result: Mutex::new(Some(res)),
                invalidated: Mutex::new(0),
                cleared: Mutex::new(Vec::new()),
                synced_emails: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SlotCredRuntime for StubCredRt {
        fn routing(&self) -> Value {
            json!({})
        }
        fn require_slot_proxy(&self, _vm: &Value, _body: &Value) -> Result<String, ProxyRefusal> {
            Ok(String::new())
        }
        fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
            None
        }
        fn supplier_tag(&self, _vm_id: &str) -> Option<Value> {
            None
        }
        fn egress_view(&self, _vm: &Value) -> EgressView {
            EgressView::Explicit(String::new())
        }
        fn invalidate_live_credentials(&self) {
            *self.invalidated.lock().unwrap() += 1;
        }
        async fn generate_auth_url(
            &self,
            _vm_id: &str,
            _proxy_url: &str,
            _flavor: &Value,
        ) -> Result<Value, HelperError> {
            Err(HelperError::new("unused", "unused"))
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
        fn kernel_supports_machine_profile(&self, _vm: &Value, _health: Option<&Value>) -> bool {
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
        fn write_kernel_config(&self, _vm: &Value, _publish: bool, _capabilities: Option<&Value>) {}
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
            _existing_settings: Option<&Value>,
            _replace_env: Option<bool>,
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
            Ok(json!({}))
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
        async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> ServiceOutcome {
            json!({})
        }
        fn clear_auth_cooldowns(&self, vm_id: &str, account_id: &str) {
            self.cleared
                .lock()
                .unwrap()
                .push((vm_id.to_owned(), account_id.to_owned()));
        }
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
        fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, _clear_email: bool) {
            self.synced_emails
                .lock()
                .unwrap()
                .push((vm_id.to_owned(), email.map(str::to_owned)));
        }
        fn lifecycle(&self, call: TrackerCall) {
            let tag = match call {
                TrackerCall::CredentialRefresh { provider, ok, .. } => {
                    format!("refresh:{provider}:{ok}")
                }
                TrackerCall::CredentialEnded(e) => format!("ended:{}:{}", e.provider, e.reason),
                _ => "other".into(),
            };
            self.calls.lock().unwrap().push(tag);
        }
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
        async fn codex_refresh_credential(&self, _vm: &Value) -> Result<Value, CodexCredError> {
            self.codex_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(CodexCredError::new(500, "missing", "missing")))
        }
    }

    #[derive(Default)]
    pub(crate) struct NoopRt {
        /// `bind_subscription` of every start.
        pub(crate) binds: Mutex<Vec<bool>>,
    }
    impl SlotRuntime for NoopRt {
        fn start_ready<'a>(&'a self, _vm: &'a JsObject, opts: StartOpts) -> BoxFut<'a, Boot> {
            self.binds.lock().unwrap().push(opts.bind_subscription);
            Box::pin(async { Boot::default() })
        }
        fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
            Box::pin(async {
                Halt {
                    ok: true,
                    ..Halt::default()
                }
            })
        }
        fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            Box::pin(async { Reloaded::default() })
        }
        fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            Box::pin(async {
                Destroy {
                    ok: true,
                    ..Destroy::default()
                }
            })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            Box::pin(async {
                Diagnosis {
                    ok: true,
                    checks: Vec::new(),
                    raw: JsValue::Null,
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
        fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
            Ok(())
        }
        fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct NoopExit;
    impl ExitPort for NoopExit {
        fn boot(
            &self,
            _vm_id: &str,
            _kind: BootKind,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            Ok(None)
        }
        fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
            Ok(())
        }
        fn create_exit(
            &self,
            _vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            Ok(None)
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, _vm_id: &str) {}
    }

    struct NoopMirror;
    impl VmPgMirror for NoopMirror {
        fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct NoopSlotEvents;
    impl SlotLifecycleSink for NoopSlotEvents {
        fn record_event(&self, _event: JsObject) {}
        fn credential_state_change(&self, _event: JsObject) {}
        fn credential_ended(&self, _event: JsObject) {}
    }

    struct NoopSched;
    impl SchedulerPort for NoopSched {
        fn unrest_node(&self, _node_key: &str) {}
        fn notify_capacity(&self, _key: &str) {}
        fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
        fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
        fn reset_session_state(
            &self,
            _vm_id: &str,
            _account_id: Option<&str>,
            _epoch: Option<f64>,
        ) {
        }
    }

    struct NoopWd;
    impl WatchdogPort for NoopWd {
        fn hold(&self, _vm_id: &str, _tag: &str) {}
        fn release(&self, _vm_id: &str, _tag: &str) {}
        fn reset(&self, _vm_id: &str) -> bool {
            false
        }
        fn release_install_hold(&self, _vm_id: &str) {}
    }

    struct NoopCredPort;
    impl CredentialPort for NoopCredPort {
        fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
            false
        }
        fn invalidate_live_cache(&self) {}
    }

    struct NoopPanel;
    impl PanelPort for NoopPanel {
        fn supplier_tag_remove(&self, _vm_id: &str) {}
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn active_cleared(&self) {}
    }

    struct NoopId;
    impl IdentitySource for NoopId {
        fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
            Ok(JsObject::new())
        }
        fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
            JsObject::new()
        }
        fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
            fp.clone()
        }
        fn rotate_machine_profile(
            &self,
            _prev: &JsObject,
            _nonce: &str,
            _tz: &JsValue,
            _loc: Option<&JsValue>,
        ) -> JsObject {
            JsObject::new()
        }
        fn nonce_hex(&self) -> String {
            "0123456789abcdef".into()
        }
    }

    pub(crate) fn test_lifecycle(dir: &std::path::Path) -> Arc<SlotLifecycle> {
        test_lifecycle_on(dir, Arc::new(NoopRt::default()))
    }

    pub(crate) fn test_lifecycle_on(
        dir: &std::path::Path,
        runtime: Arc<NoopRt>,
    ) -> Arc<SlotLifecycle> {
        let root_str = dir.to_string_lossy().to_string();
        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        SlotLifecycle::new(Deps {
            project_root: root_str,
            store,
            trash,
            runtime,
            exit: Arc::new(NoopExit),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopSlotEvents),
            scheduler: Arc::new(NoopSched),
            watchdog: Arc::new(NoopWd),
            credentials: Arc::new(NoopCredPort),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(NoopId),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        })
    }

    fn make_ctx(dir: &std::path::Path, rt: Arc<StubCredRt>) -> CommitCtx {
        let lc = test_lifecycle(dir);
        let oauth = Arc::new(RefreshCoordinator::new(
            dir,
            Arc::new(WorkerExecutor::new(dir)),
        ));
        CommitCtx {
            rt,
            lc,
            oauth,
            clock: Arc::new(|| 1_700_000_000_000),
            import_retry_ms: 1,
        }
    }

    #[tokio::test]
    async fn clear_drops_a_chatgpt_sign_in_file_and_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-siwc-clear-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let slot_dir = dir.join("vms").join("vm-c-01");
        std::fs::create_dir_all(&slot_dir).unwrap();
        let cx = make_ctx(&dir, Arc::new(StubCredRt::with_codex(Ok(json!({})))));
        let vm = json!({
            "id": "vm-c-01",
            "platform": "openai",
            "codex": {
                "installation_id": "iid",
                "siwc": { "subject": "user-1", "email": "a@example.invalid" },
            },
        });
        let summary = crate::handlers::slots::summary::summarize_vm(&vm, 0.0);
        assert_eq!(summary["credential_mode"], json!("siwc"));
        assert_eq!(summary["siwc"]["subject"], json!("user-1"));
        assert_eq!(summary["email"], json!("a@example.invalid"));
        assert_eq!(summary["has_token"], json!(false));
        assert_eq!(summary["has_refresh"], json!(false));
        let JsValue::Object(record) = vm2_slot::json_bridge::from_serde(&vm) else {
            unreachable!()
        };
        cx.lc.deps.store.write("vm-c-01", &record).unwrap();
        let file = slot_dir.join(vm2_slot::siwc::CREDENTIAL_FILE);
        std::fs::write(&file, "{}").unwrap();

        let res = super::super::clear::clear_locked(&cx, "vm-c-01", false, None, "admin").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!file.exists());
        let after = cx.read("vm-c-01").unwrap();
        assert_eq!(after["codex"].get("siwc"), None);
        assert_eq!(after["codex"]["installation_id"], json!("iid"));
        assert_eq!(after["unschedulable"]["reason"], json!("no_credential"));
        let summary = crate::handlers::slots::summary::summarize_vm(&after, 0.0);
        assert_eq!(summary["credential_mode"], json!("oauth"));
        assert_eq!(summary.get("siwc"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_slot_for_admin_routes_codex_and_claude_slots() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-panel-admin-refresh-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();

        // 1. Codex slot success path
        let rt_ok = Arc::new(StubCredRt::with_codex(Ok(json!({
            "refreshed": true,
            "vm": { "codex": { "email": "fresh@openai.example" } }
        }))));
        let cx_ok = make_ctx(&dir, rt_ok.clone());
        let codex_vm = json!({
            "id": "vm-cx-1",
            "platform": "openai",
            "codex_kernel": true,
            "codex": { "chatgpt_account_id": "acct-99" },
        });
        let res = refresh_slot_for_admin(&cx_ok, "vm-cx-1", &codex_vm).await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["vm_id"], json!("vm-cx-1"));
        assert_eq!(*rt_ok.invalidated.lock().unwrap(), 1);
        assert_eq!(
            *rt_ok.cleared.lock().unwrap(),
            vec![("vm-cx-1".to_owned(), "acct-99".to_owned())]
        );
        assert_eq!(
            *rt_ok.synced_emails.lock().unwrap(),
            vec![(
                "vm-cx-1".to_owned(),
                Some("fresh@openai.example".to_owned())
            )]
        );
        assert_eq!(*rt_ok.calls.lock().unwrap(), vec!["refresh:openai:true"]);

        // 2. Codex slot oauth_revoked records CredentialEnded and invalidates cache
        let rt_rev = Arc::new(StubCredRt::with_codex(Err(CodexCredError::new(
            401,
            "oauth_revoked",
            "refresh token revoked",
        ))));
        let cx_rev = make_ctx(&dir, rt_rev.clone());
        let res_rev = refresh_slot_for_admin(&cx_rev, "vm-cx-1", &codex_vm).await;
        assert_eq!(res_rev["ok"], json!(false));
        assert_eq!(res_rev["error"]["code"], json!("oauth_revoked"));
        assert_eq!(*rt_rev.invalidated.lock().unwrap(), 1);
        assert_eq!(
            *rt_rev.calls.lock().unwrap(),
            vec!["refresh:openai:false", "ended:openai:oauth_revoked"]
        );

        // 3. Claude api_key returns credential_mode_unsupported (never worker_unavailable stub)
        let rt_cl = Arc::new(StubCredRt::with_codex(Ok(json!({}))));
        let cx_cl = make_ctx(&dir, rt_cl);
        let claude_api_key = json!({
            "id": "vm-cl-1",
            "claude": { "mode": "api_key" },
        });
        let res_cl = refresh_slot_for_admin(&cx_cl, "vm-cl-1", &claude_api_key).await;
        assert_eq!(res_cl["ok"], json!(false));
        assert_eq!(
            res_cl["error"]["code"],
            json!("credential_mode_unsupported")
        );
        assert_ne!(res_cl["error"], json!("worker_unavailable"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
