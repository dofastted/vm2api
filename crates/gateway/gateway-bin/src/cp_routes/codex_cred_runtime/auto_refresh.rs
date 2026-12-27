//! Proactive renewal uses the same owner, grant checks and slot lock as manual refresh.
use super::*;
use futures_util::{StreamExt, stream};

#[derive(Clone, Copy)]
pub(super) struct AutomaticRefresh<'a> {
    pub now_ms: i64,
    pub active_only: bool,
    pub should_stop: Option<&'a (dyn Fn() -> bool + Sync)>,
}

fn active_codex(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&from_serde(vm))
        && vm.get("enabled").and_then(Value::as_bool) != Some(false)
        && !matches!(
            vm.get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "stopped" | "dead" | "error" | "disabled"
        )
}

impl GatewaySlotCredRuntime {
    /// Called with the slot lock held, after checking the grant. Re-read both metadata and
    /// credentials: another caller may have rotated the RT while we waited for that lock.
    pub(super) fn skip_automatic_refresh(
        &self,
        vm_id: &str,
        check: AutomaticRefresh<'_>,
    ) -> Result<Option<Value>, CodexCredError> {
        let current = self
            .vm_store
            .read(vm_id)
            .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        let vm = to_serde(&JsValue::Object(current));
        let ended = [
            vm.get("refresh_error"),
            vm.get("codex").and_then(|c| c.get("refresh_error")),
            vm.get("unschedulable").and_then(|u| u.get("reason")),
            vm.get("schedule_disabled_reason"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|code| is_shared_kernel_revocation(code, 401, code));
        let first = read_codex_accounts(&self.project_root, vm_id)
            .into_iter()
            .next()
            .unwrap_or(Value::Null);
        let text = |key| first.get(key).and_then(Value::as_str).unwrap_or("").trim();
        let access = text("access_token");
        let expires_at = decode_openai_jwt_full(access)
            .expires_at_ms
            .or_else(|| normalize_epoch_ms(first.get("expires_at")));
        let due = !text("refresh_token").is_empty()
            && (access.is_empty()
                || expires_at.is_some_and(|exp| {
                    exp <= check
                        .now_ms
                        .saturating_add(vm2_oauth::revocation::PROACTIVE_REFRESH_SKEW_MS as i64)
                }));
        if !check.should_stop.is_some_and(|stop| stop())
            && !ended
            && !self.siwc().holds(vm_id)
            && (!check.active_only || active_codex(&vm))
            && due
        {
            return Ok(None);
        }
        Ok(Some(json!({
            "ok": true, "refreshed": false,
            "vm": summarize_vm_with_routing(&vm, check.now_ms as f64, Some(&self.routing.current()))
        })))
    }

    async fn refresh_codex_if_due(
        &self,
        vm: &Value,
        check: AutomaticRefresh<'_>,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            self.refresh_via_shared_kernel_when(vm_id, vm, Some(check))
                .await
        } else {
            self.refresh_per_slot_when(vm_id, vm, Some(check)).await
        }
    }

    /// Saving succeeds independently of a transient renewal failure. Keep the saved credential
    /// for the next pass; importing the original RT again could overwrite a rotated token.
    pub(super) async fn commit_codex_import(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
        source: &str,
    ) -> Result<Value, CodexCredError> {
        // Retain this commit's grant snapshot: a different import can replace it before renewal.
        let (mut out, current) = self
            .commit_codex_tokens_with_vm(vm_id, tokens, source, TokenCommit::Replace)
            .await?;
        let check = AutomaticRefresh {
            now_ms: CpRoutesState::now_ms(),
            active_only: false,
            should_stop: None,
        };
        match self.refresh_codex_if_due(&current, check).await {
            Ok(result) => {
                out["refreshed"] = result["refreshed"].clone();
                out["vm"] = result["vm"].clone();
            }
            Err(error) => {
                tracing::warn!(vm_id, code = %error.code, "imported Codex credential renewal failed");
                out["refreshed"] = json!(false);
                out["refresh_error"] = json!(error.code);
                out["refresh_pending"] =
                    json!(error.code != "oauth_revoked" && error.code != "account_changed");
                if let Ok(Some(current)) = self.vm_store.read(vm_id) {
                    out["vm"] = summarize_vm_with_routing(
                        &to_serde(&JsValue::Object(current)),
                        check.now_ms as f64,
                        Some(&self.routing.current()),
                    );
                }
            }
        }
        Ok(out)
    }

    /// Leader job; finish in-flight exchanges during handover so rotated tokens are persisted.
    /// Never put a cancellable outer timeout around the OAuth exchange/credential commit.
    pub(crate) async fn codex_credential_keepalive(
        &self,
        now_ms: i64,
        should_stop: impl Fn() -> bool + Sync,
    ) -> (usize, usize) {
        let cfg = vm2_oauth::monitor::normalize_credential_refresh_config(
            self.routing.current().get("credential_refresh"),
        );
        if !cfg.enabled || should_stop() {
            return (0, 0);
        }
        let (records, _) = vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir());
        let mut pending = stream::iter(records)
            .map(|(vm_id, record)| {
                let should_stop = &should_stop;
                async move {
                    let vm = to_serde(&JsValue::Object(record));
                    if should_stop() || !active_codex(&vm) || self.siwc().holds(&vm_id) {
                        return (0, 0);
                    }
                    let check = AutomaticRefresh {
                        now_ms,
                        active_only: true,
                        should_stop: Some(should_stop),
                    };
                    match self.refresh_codex_if_due(&vm, check).await {
                        Ok(result) => (usize::from(result["refreshed"] == true), 0),
                        Err(error) => {
                            tracing::warn!(vm_id, code = %error.code, "Codex credential keep-alive failed");
                            (0, 1)
                        }
                    }
                }
            })
            .buffer_unordered(cfg.concurrency.max(1));
        let (mut refreshed, mut failed) = (0, 0);
        while let Some((ok, err)) = pending.next().await {
            refreshed += ok;
            failed += err;
        }
        (refreshed, failed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        EmptyFleet, build_test_runtime, make_jwt, seed_codex_vm, spawn_mock_oauth_server,
    };
    use super::*;

    async fn fixture(routing: Value) -> (PathBuf, Arc<GatewaySlotCredRuntime>) {
        let (dir, mut rt, _) = build_test_runtime(routing).await;
        let runtime = Arc::get_mut(&mut rt).unwrap();
        Arc::get_mut(&mut runtime.codex_supervisor)
            .unwrap()
            .use_per_slot_fixture();
        runtime.codex_per_slot_refresher = Some(Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None),
        ));
        runtime.set_token_url_override("http://127.0.0.1:1/oauth/token");
        (dir, rt)
    }

    fn seed(rt: &GatewaySlotCredRuntime, id: &str, expiry: i64, refresh: &str) -> Value {
        let vm = json!({
            "id": id, "platform": "openai", "family": "codex", "status": "running",
            "schedulable": true, "proxy": {"id": "px-local"},
            "codex": {"_token_version": 1, "has_access": true, "has_refresh": !refresh.is_empty()}
        });
        seed_codex_vm(rt, id, vm.clone());
        write_codex_accounts(
            &rt.project_root,
            id,
            &[json!({
                "access_token": make_jwt(&json!({"exp": expiry / 1000})),
                "refresh_token": refresh, "expires_at": expiry,
            })],
        )
        .unwrap();
        vm
    }

    fn rotated() -> Value {
        json!({"access_token": make_jwt(&json!({"exp": 4_102_444_800i64})),
            "refresh_token": "rt-rotated", "expires_in": 3600})
    }

    #[tokio::test]
    async fn imported_expired_access_survives_transient_failure_and_recovers_next_pass() {
        let (dir, rt) = fixture(json!({})).await;
        let vm = seed(&rt, "import-retry", 1_000_000, "old");
        let (url, server) = spawn_mock_oauth_server(vec![
            (503, json!({"error": "temporarily_unavailable"})),
            (200, rotated()),
        ])
        .await;
        rt.set_token_url_override(url);
        let result = rt
            .codex_import_credential(
                &vm,
                &json!({"tokens": {
                    "access_token": make_jwt(&json!({"exp": 1_000})), "refresh_token": "rt-imported"
                }}),
                "",
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["refreshed"], false);
        assert_eq!(result["refresh_pending"], true);
        assert_eq!(
            read_codex_accounts(&dir, "import-retry")[0]["refresh_token"],
            "rt-imported"
        );
        let before = to_serde(&JsValue::Object(
            rt.vm_store.read("import-retry").unwrap().unwrap(),
        ));
        assert!(before.get("refresh_error").is_none());
        assert_eq!(
            rt.codex_credential_keepalive(CpRoutesState::now_ms() + 60_000, || false)
                .await,
            (1, 0)
        );
        let after = to_serde(&JsValue::Object(
            rt.vm_store.read("import-retry").unwrap().unwrap(),
        ));
        assert_eq!(
            after["codex"]["_token_version"],
            before["codex"]["_token_version"]
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn import_fresh_access_skips_refresh_and_edit_reports_revoked_rt() {
        let (dir, rt) = fixture(json!({})).await;
        let vm = seed(&rt, "import-fresh", 1_000_000, "old");
        let (url, server) =
            spawn_mock_oauth_server(vec![(401, json!({"error": "invalid_grant"}))]).await;
        rt.set_token_url_override(url);
        let result = rt.codex_import_credential(&vm, &json!({"tokens": {
            "access_token": make_jwt(&json!({"exp": 4_102_444_800i64})), "refresh_token": "rt-fresh"
        }}), "", "admin").await.unwrap();
        assert_eq!(result["refreshed"], false);
        assert!(result.get("refresh_error").is_none());
        let result = rt
            .codex_edit_credential(
                &vm,
                &json!({"tokens": {
                    "access_token": make_jwt(&json!({"exp": 1_000})), "refresh_token": "rt-revoked"
                }}),
                "admin",
            )
            .await
            .unwrap();
        assert_eq!(result["refresh_error"], "oauth_revoked");
        assert_eq!(result["refresh_pending"], false);
        assert_eq!(result["vm"]["schedulable"], false);
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn shared_import_renews_via_kernel_and_does_not_refresh_twice() {
        let _spawn_guard = crate::codex_supervisor::TEST_FORK_LISTENER_GATE
            .read()
            .await;
        let (dir, mut rt) = fixture(json!({})).await;
        let run_dir =
            PathBuf::from("/tmp").join(format!("codex-renew-{}", Uuid::new_v4().simple()));
        Arc::get_mut(&mut Arc::get_mut(&mut rt).unwrap().codex_supervisor)
            .unwrap()
            .use_shared_refresh_fixture(run_dir.clone());
        let vm = seed(&rt, "shared-import", 1_000_000, "old");
        let result = rt.codex_import_credential(&vm, &json!({"tokens": {
            "access_token": make_jwt(&json!({"exp": 1_000})), "refresh_token": "rt-owned-by-kernel"
        }}), "", "admin").await;
        let accounts = read_codex_accounts(&dir, "shared-import");
        let next = rt
            .codex_credential_keepalive(CpRoutesState::now_ms(), || false)
            .await;
        rt.codex_supervisor.stop_shared_codex_kernel().await;
        assert_eq!(result.unwrap()["refreshed"], true);
        assert!(
            accounts[0]["access_token"]
                .as_str()
                .unwrap()
                .starts_with("mock-rotated-")
        );
        assert_eq!(accounts[0]["refresh_token"], "rt-owned-by-kernel");
        assert_eq!(next, (0, 0));
        std::fs::remove_dir_all(dir).unwrap();
        let _ = std::fs::remove_dir_all(run_dir);
    }

    #[tokio::test]
    async fn proactive_refresh_coalesces_at_the_slot_lock_and_preserves_restrictions() {
        let (dir, rt) = fixture(json!({})).await;
        let now = CpRoutesState::now_ms();
        let mut vm = seed(&rt, "near-expiry", now + 60_000, "rt-once");
        vm["status"] = json!("paused");
        vm["schedulable"] = json!(false);
        vm["unschedulable"] = json!({"reason": "account_verification"});
        seed_codex_vm(&rt, "near-expiry", vm);
        let (url, server) = spawn_mock_oauth_server(vec![(200, rotated())]).await;
        rt.set_token_url_override(url);
        let (a, b) = tokio::join!(
            rt.codex_credential_keepalive(now, || false),
            rt.codex_credential_keepalive(now, || false)
        );
        assert_eq!((a.0 + b.0, a.1 + b.1), (1, 0));
        let saved = to_serde(&JsValue::Object(
            rt.vm_store.read("near-expiry").unwrap().unwrap(),
        ));
        assert_eq!(saved["codex"]["_token_version"], 1);
        assert_eq!(saved["status"], "paused");
        assert_eq!(saved["schedulable"], false);
        assert_eq!(saved["unschedulable"]["reason"], "account_verification");
        assert_eq!(
            read_codex_accounts(&dir, "near-expiry")[0]["refresh_token"],
            "rt-rotated"
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn proactive_refresh_retries_transient_failure_without_reimporting_old_rt() {
        let (dir, rt) = fixture(json!({})).await;
        seed(&rt, "retry", 1_000_000, "rt-valid");
        let (url, server) = spawn_mock_oauth_server(vec![
            (503, json!({"error": "temporarily_unavailable"})),
            (200, rotated()),
        ])
        .await;
        rt.set_token_url_override(url);
        let now = CpRoutesState::now_ms();
        assert_eq!(rt.codex_credential_keepalive(now, || false).await, (0, 1));
        assert_eq!(
            read_codex_accounts(&dir, "retry")[0]["refresh_token"],
            "rt-valid"
        );
        let saved = to_serde(&JsValue::Object(
            rt.vm_store.read("retry").unwrap().unwrap(),
        ));
        assert_eq!(saved["status"], "running");
        assert!(saved.get("refresh_error").is_none());
        let next_pass = now + 60_000;
        assert_eq!(
            rt.codex_credential_keepalive(next_pass, || false).await,
            (1, 0)
        );
        assert_eq!(
            rt.codex_credential_keepalive(next_pass, || false).await,
            (0, 0)
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn proactive_refresh_does_not_retry_revoked_tokens() {
        let (dir, rt) = fixture(json!({})).await;
        seed(&rt, "revoked", 1_000_000, "rt-revoked");
        let (url, server) =
            spawn_mock_oauth_server(vec![(401, json!({"error": "invalid_grant"}))]).await;
        rt.set_token_url_override(url);
        let now = CpRoutesState::now_ms();
        assert_eq!(rt.codex_credential_keepalive(now, || false).await, (0, 1));
        assert_eq!(rt.codex_credential_keepalive(now, || false).await, (0, 0));
        let saved = to_serde(&JsValue::Object(
            rt.vm_store.read("revoked").unwrap().unwrap(),
        ));
        assert_eq!(saved["refresh_error"], "oauth_revoked");
        assert_eq!(saved["schedulable"], false);
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn proactive_refresh_skips_fresh_missing_rt_stopped_disabled_and_demoted() {
        for enabled in [true, false] {
            let (dir, rt) = fixture(json!({"credential_refresh": {"enabled": enabled}})).await;
            let now = CpRoutesState::now_ms();
            seed(&rt, "fresh", now + 3_600_000, "rt-fresh");
            seed(&rt, "no-rt", 1_000_000, "");
            seed(&rt, "unknown-expiry", 1_000_000, "rt-unknown");
            write_codex_accounts(
                &dir,
                "unknown-expiry",
                &[json!({
                    "access_token": "opaque-without-expiry", "refresh_token": "rt-unknown"
                })],
            )
            .unwrap();
            let mut disabled = seed(&rt, "disabled", 1_000_000, "rt-disabled");
            disabled["enabled"] = json!(false);
            seed_codex_vm(&rt, "disabled", disabled);
            let mut stopped = seed(&rt, "stopped", 1_000_000, "rt-stopped");
            stopped["status"] = json!("stopped");
            seed_codex_vm(&rt, "stopped", stopped);
            assert_eq!(rt.codex_credential_keepalive(now, || false).await, (0, 0));
            seed(&rt, "due", 1_000_000, "rt-due");
            assert_eq!(rt.codex_credential_keepalive(now, || true).await, (0, 0));
            if !enabled {
                assert_eq!(rt.codex_credential_keepalive(now, || false).await, (0, 0));
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn proactive_refresh_rejects_a_replaced_grant_before_spending_rt() {
        let (dir, rt) = fixture(json!({})).await;
        let old = seed(&rt, "replaced", 1_000_000, "rt-new");
        let mut current = old.clone();
        current["codex"]["_token_version"] = json!(2);
        seed_codex_vm(&rt, "replaced", current);
        let result = rt
            .refresh_codex_if_due(
                &old,
                AutomaticRefresh {
                    now_ms: CpRoutesState::now_ms(),
                    active_only: true,
                    should_stop: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(result.code, "account_changed");
        assert_eq!(
            read_codex_accounts(&dir, "replaced")[0]["refresh_token"],
            "rt-new"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn keepalive_job_obeys_enable_run_on_start_interval_and_leadership() {
        use vm2_core::role::{Role, RoleCell};
        use vm2_jobs::{JobRunner, TriggerResult};
        for (enabled, run_on_start, refreshed) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let (dir, rt) = fixture(json!({"credential_refresh": {
                "enabled": enabled, "run_on_start": run_on_start, "interval_sec": 300
            }}))
            .await;
            seed(&rt, "job", 1_000_000, "rt-initial");
            let (url, server) = spawn_mock_oauth_server(vec![(200, rotated())]).await;
            rt.set_token_url_override(url);
            let role = Arc::new(RoleCell::new(Role::Leader));
            let runner = JobRunner::new(
                tokio::runtime::Handle::current(),
                role.subscribe(),
                Duration::ZERO,
            );
            let live = Arc::clone(&rt);
            crate::cp_wire::jobs::register_codex_credential_keepalive(
                &runner,
                Arc::clone(&rt),
                Arc::new(move || (*live.routing.current()).clone()),
                Arc::clone(&role),
            );
            assert!(runner.stats()[0].must_finish);
            assert!(matches!(
                runner.trigger("codex-credential-keepalive").await,
                TriggerResult::Ran(Ok(_))
            ));
            assert_eq!(
                read_codex_accounts(&dir, "job")[0]["refresh_token"],
                if refreshed {
                    "rt-rotated"
                } else {
                    "rt-initial"
                }
            );
            assert!(matches!(
                runner.trigger("codex-credential-keepalive").await,
                TriggerResult::Ran(Ok(vm2_jobs::JobOutcome::Skipped(_)))
            ));
            role.stop_leader_jobs();
            assert_eq!(
                runner.trigger("codex-credential-keepalive").await,
                TriggerResult::NotAllowed
            );
            server.abort();
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn keepalive_handover_finishes_rotation_but_does_not_start_next_slot() {
        use axum::{Router, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use vm2_core::role::{Role, RoleCell};
        use vm2_jobs::{JobRunner, TriggerResult};
        let (dir, rt) = fixture(json!({"credential_refresh": {"concurrency": 1}})).await;
        seed(&rt, "first", 1_000_000, "rt-first");
        seed(&rt, "second", 1_000_000, "rt-second");
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/oauth/token",
            post({
                let (entered, release, calls) = (entered.clone(), release.clone(), calls.clone());
                move || {
                    let (entered, release, calls) =
                        (entered.clone(), release.clone(), calls.clone());
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        axum::Json(rotated())
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        rt.set_token_url_override(format!(
            "http://{}/oauth/token",
            listener.local_addr().unwrap()
        ));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let role = Arc::new(RoleCell::new(Role::Leader));
        let runner = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::ZERO,
        );
        let live = Arc::clone(&rt);
        crate::cp_wire::jobs::register_codex_credential_keepalive(
            &runner,
            Arc::clone(&rt),
            Arc::new(move || (*live.routing.current()).clone()),
            Arc::clone(&role),
        );
        let job_runner = runner.clone();
        let run =
            tokio::spawn(async move { job_runner.trigger("codex-credential-keepalive").await });
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        role.stop_leader_jobs();
        assert!(runner.cancel_leader_runs().is_empty());
        release.notify_one();
        assert_eq!(
            run.await.unwrap(),
            TriggerResult::Ran(Ok(vm2_jobs::JobOutcome::Done))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_codex_accounts(&dir, "first")[0]["refresh_token"],
            "rt-rotated"
        );
        assert_eq!(
            read_codex_accounts(&dir, "second")[0]["refresh_token"],
            "rt-second"
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
