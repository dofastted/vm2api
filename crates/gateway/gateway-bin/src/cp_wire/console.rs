//! BOOT: the panel terminals (P2) over vm2-hostports — the slot shell
//! (`console::DockerSlotConsole` + [`VmConsoleSlot`]), the remote desktop (`desktop::SlotDesktop`,
//! the host plane's one instance) and the cluster node shell (`node_console::ClusterNodeConsole`
//! over `ManagerNodes`).
//!
//! The credential step before an attach (`prepareClaudeClientCredentials`) is vm2-oauth's
//! `client_sync` under the single writer (BOOT2), and BOOT-T1b wires `import_oauth` through
//! `commit_imported_oauth({ from_native_login: true })` plus `/internal/v1/credentials/sync`
//! over `vm2_sched_helpers::dataplane::uds::KernelClient`.

use crate::cp_wire::host::HostPlane;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_cluster::node_boot::AuthCragPush;
use vm2_hostports::BoxFut;
use vm2_panel::handlers::slots::credw::port::SlotCredRuntime;
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::jscompat_local::json::JsValue;

/// [`vm2_hostports::console::ConsoleSlot`] over the slot files and this host's Docker.
pub struct VmConsoleSlot {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub engine: Arc<Engine<UnixConnector>>,
    pub host: Arc<HostPlane>,
    pub proxies: Arc<vm2_panel::handlers::proxies::ProxyService>,
    /// The credential single writer (vm2-oauth).
    pub refresh: Option<Arc<vm2_oauth::refresh::RefreshCoordinator>>,
    /// The slot runtime (its cluster half projects credentials to a node).
    pub runtime: Option<Arc<crate::cp_wire::slotexec::EngineSlotRuntime>>,
    /// BOOT-T1b: credential runtime + lifecycle for `commitImportedOauth({ fromNativeLogin })`.
    pub cred: Option<(
        Arc<dyn SlotCredRuntime>,
        Arc<vm2_slot::lifecycle::SlotLifecycle>,
    )>,
}

/// The seams of [`vm2_oauth::client_sync::reconcile_client_credentials`] for one terminal.
struct ConsoleCredHooks<'a> {
    refresh: Arc<vm2_oauth::refresh::RefreshCoordinator>,
    vm: &'a Value,
    slot: vm2_oauth::refresh::SlotRef,
    host: &'a Arc<HostPlane>,
    node: Option<Arc<vm2_cluster::node_runtime::NodeSlotRuntime>>,
}

impl vm2_oauth::client_sync::ClientSyncHooks for ConsoleCredHooks<'_> {
    fn file_turn<'b>(
        &'b self,
        step: vm2_oauth::client_sync::TurnStep<'b>,
    ) -> vm2_oauth::client_sync::BoxFut<'b, Value> {
        Box::pin(self.refresh.with_slot_turn(&self.slot.vm_id, step))
    }
    /// `runSlotOauth(exec, 'refresh', { force: false })` = the single writer's `ensure`.
    fn refresh<'b>(&'b self) -> vm2_oauth::client_sync::BoxFut<'b, Result<Value, ()>> {
        Box::pin(async move {
            let r = self
                .refresh
                .ensure(&self.slot, &vm2_oauth::refresh::EnsureOptions::default())
                .await;
            Ok(json!({ "ok": r.ok(), "body": r.mapped }))
        })
    }
    /// `host.syncCredentials(vm, slotDir)`: a node slot gets the panel's credential pushed (the
    /// push also keeps the remote `.credentials.json` link, Node's `ensureRemoteLink`); then
    /// the kernel is told to re-read it (`triggerRustKernelCredentialsSync`, fire and forget).
    fn project<'b>(&'b self) -> vm2_oauth::client_sync::BoxFut<'b, Result<(), ()>> {
        Box::pin(async move {
            if vm2_hostports::host::node_id(self.vm).is_some() {
                let Some(node) = &self.node else {
                    return Err(());
                };
                let obj = match vm2_slot::json_bridge::from_serde(self.vm) {
                    JsValue::Object(o) => o,
                    _ => return Err(()),
                };
                node.sync_credentials(&obj).await.map_err(|_| ())?;
            }
            notify_credentials_sync(&self.host.project_root, self.vm);
            Ok(())
        })
    }
    fn now_ms(&self) -> f64 {
        vm2_jscompat::time::now_millis()
    }
}

/// `reconcileClaudeClientCredentials(slotExec(projectRoot, vm), { refreshInSlot })`
/// (go-worker-client.mjs:2930) over vm2-oauth's `client_sync` with the file steps under the single
/// writer's slot turn: `refresh_in_slot` = `prepareClaudeClientCredentials` (terminal attach),
/// without it = `syncClaudeClientCredentials` (the end of every panel import, import-commit.mjs:588,
/// and `POST /vms/:id/credentials/sync`, panel-routes.mjs:6227).
pub(crate) async fn reconcile_slot_client_credentials(
    host: &Arc<HostPlane>,
    proxies: &vm2_panel::handlers::proxies::ProxyService,
    refresh: Arc<vm2_oauth::refresh::RefreshCoordinator>,
    runtime: Option<&Arc<crate::cp_wire::slotexec::EngineSlotRuntime>>,
    vm: &Value,
    refresh_in_slot: bool,
) -> Value {
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let home = (!id.is_empty()).then(|| host.project_root.join("vms").join(id).join("cli-home"));
    let hooks = ConsoleCredHooks {
        refresh,
        vm,
        // The refresh leaves through the slot's own exit (fail closed without one).
        slot: crate::cp_wire::refresh_record::oauth_slot_ref(&host.project_root, vm, proxies)
            .unwrap_or(vm2_oauth::refresh::SlotRef {
                vm_id: id.to_owned(),
                home_dir: home.clone().unwrap_or_default(),
                egress: vm2_oauth::worker::EgressView::Unbound,
            }),
        host,
        node: runtime.and_then(|r| r.node.get().cloned()),
    };
    vm2_oauth::client_sync::reconcile_client_credentials(home.as_deref(), refresh_in_slot, &hooks)
        .await
}

/// `triggerRustKernelCredentialsSync(vm, slotDir)` (rust-kernel-client.mjs:153): `POST
/// /internal/v1/credentials/sync {reason:'panel_sync'}` on the kernel socket with the internal
/// token, 2 s, in the background; a missing socket skips it.
pub fn notify_credentials_sync(project_root: &std::path::Path, vm: &Value) {
    let exec = vm2_kernelops::health::KernelExec::new(project_root, vm);
    let paths = vm2_kernelops::health::kernel_paths(&exec);
    let Some(socket) = paths.socket_path.filter(|s| s.exists()) else {
        return;
    };
    let token = paths
        .token_path
        .and_then(|t| std::fs::read_to_string(t).ok())
        .map(|t| t.trim().to_owned())
        .unwrap_or_default();
    tokio::spawn(async move {
        let client = vm2_sched_helpers::dataplane::uds::KernelClient::default();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.request(
                &socket,
                http::Method::POST,
                "/internal/v1/credentials/sync",
                &[("x-kin-internal-token", token)],
                bytes::Bytes::from_static(br#"{"reason":"panel_sync"}"#),
                Some(std::time::Duration::from_secs(2)),
                Some(std::time::Duration::from_secs(2)),
            ),
        )
        .await;
    });
}

/// What the post-refresh vm.json mirror needs (`persistOauthToVm`'s tracker and
/// `ensureVmSlotMachineProfile`).
#[derive(Clone)]
pub(crate) struct RefreshMirror {
    /// `activeLifecycleTracker` (the `auto_close_cancelled` event of a cleared pending auto-close).
    pub lifecycle: Arc<dyn vm2_oauth::lifecycle::LifecycleSink>,
    pub machine_profile: Option<vm2_oauth::import::MachineProfileHook>,
}

/// H11 `mirrorWorkerCredentialsToVm(vmPath, homeDir)` (oauth-credentials.mjs:1248): the refreshed
/// panel credential's metadata (never a token) onto the slot record — `claude.*`, the auth
/// cooldown and no-credential park cleared, a pending auto-close cancelled (`refresh_recovered`).
/// The transform is the one the monitor / panel refresh use (`persist_oauth_to_vm`, written back
/// whole, `refresh_record::write_whole_record`). It runs inside the refresh's credential locks
/// (Node: inside `withCredentialRefreshLock`) and writes under the record lock, not through the
/// slot queue: a caller already on the slot's queue (in-hop refresh, bring-up probe) would wait
/// for itself. The exit on disk is kept (`VmStore::patch`). No record / no grant → nothing.
pub(crate) fn mirror_refreshed_credential(
    vm_store: &vm2_slot::vm_file::VmStore,
    vm_id: &str,
    home: &std::path::Path,
    mirror: &RefreshMirror,
    refreshed: bool,
    now_ms: i64,
) -> Result<bool, String> {
    let Some(cred) = vm2_oauth::credfile::read_worker_credential_file(home) else {
        return Ok(false);
    };
    let present = |k: &str| cred.get(k).is_some_and(|v| vm2_oauth::js::truthy(Some(v)));
    if !present("access_token") && !present("refresh_token") {
        return Ok(false);
    }
    let mut calls = Vec::new();
    let opts = vm2_oauth::import::PersistOptions {
        accept_live_grant: refreshed,
        machine_profile: mirror.machine_profile.clone(),
        ..Default::default()
    };
    let written = vm_store
        .patch(vm_id, |vm| {
            crate::cp_wire::refresh_record::write_whole_record(vm, |v| {
                calls = vm2_oauth::import::persist_oauth_to_vm(v, &cred, &opts, now_ms);
            })
        })
        .map_err(|e| e.to_string())?;
    for call in calls {
        mirror.lifecycle.call(call);
    }
    Ok(written.is_some())
}

/// `ensureVmSlotMachineProfile(vm, { accountUuid, email, orgUuid, timezoneHint })` of
/// `persistOauthToVm` (oauth-credentials.mjs:1343-1356) over the S2b identity — the panel's
/// `persist_profile_hook` with `SlotIdentity::ensure_profile` (p6r `ensure_machine_profile`).
pub(crate) fn machine_profile_hook(
    identity: Arc<vm2_slot::identity::source::SlotIdentity>,
) -> vm2_oauth::import::MachineProfileHook {
    use vm2_slot::jscompat_local::json::JsObject;
    Arc::new(move |vm: &mut Value| {
        let claude = vm.get("claude").cloned().unwrap_or(Value::Null);
        let hint = |k: &str| {
            claude
                .get(k)
                .filter(|v| vm2_oauth::js::truthy(Some(v)))
                .map(|v| JsValue::from(vm2_oauth::js::str_or_empty(Some(v)).as_str()))
                .unwrap_or(JsValue::Null)
        };
        let tz =
            vm2_panel::handlers::slots::summary::valid_timezone(vm.pointer("/proxy/geo/timezone"))
                .or_else(|| {
                    vm2_panel::handlers::slots::summary::valid_timezone(vm.get("timezone"))
                });
        let mut hints = JsObject::new();
        hints.set("accountUuid", hint("account_uuid"));
        hints.set("email", hint("email"));
        hints.set("orgUuid", hint("org_uuid"));
        if let Some(tz) = &tz {
            hints.set("timezoneHint", tz.as_str());
        }
        let mut opts = JsObject::new();
        opts.set("forceReseed", false);
        let JsValue::Object(mut o) = vm2_slot::json_bridge::from_serde(vm) else {
            return;
        };
        let ensured =
            identity.ensure_profile(&mut o, &JsValue::Object(hints), &JsValue::Object(opts));
        *vm = vm2_slot::json_bridge::to_serde(&JsValue::Object(o));
        if let (Some(p), Some(m)) = (ensured.profile, vm.as_object_mut()) {
            for k in ["timezone", "locale"] {
                let missing = !m.get(k).is_some_and(|v| vm2_oauth::js::truthy(Some(v)));
                if let Some(v) = p.get(k).filter(|v| v.truthy()) {
                    if missing {
                        m.insert(k.into(), vm2_slot::json_bridge::to_serde(v));
                    }
                }
            }
        }
    })
}

/// RFPUB + H11 post-refresh publisher for `vm2-oauth`'s single-writer worker refresh pipeline:
///
/// 1. Mirrors refreshed credential metadata (never tokens) into `vms/<id>.json` via
///    [`mirror_refreshed_credential`] (which also triggers H11 PG `vms` write-through);
/// 2. Delegates credential projection to [`vm2_hostports::credentials::HostCredentialsService`]'s
///    [`vm2_cluster::node_runtime::ClusterRefreshPublisher`] (attached in `control_plane.rs` Step
///    6a), preserving local UDS kernel sync, cluster-node SSH 2x 200ms retry, and custom-erofs KVM
///    `kin-slot-agent` NDJSON-over-UDS projection.
pub(crate) struct MirroringRefreshPublisher {
    pub on_resync: super::slots::ResyncCallback,
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub mirror: RefreshMirror,
    pub delegate: Arc<std::sync::OnceLock<Arc<dyn vm2_oauth::worker::RefreshPublisher>>>,
}

#[async_trait::async_trait]
impl vm2_oauth::worker::RefreshPublisher for MirroringRefreshPublisher {
    fn publish_subscription(&self, vm_id: &str, profile: &Value) {
        use vm2_oauth::probe_host::subscription_profile_update;
        use vm2_slot::vm_file::Patch;

        let mut changed = false;
        let result = self.vm_store.patch(vm_id, |vm| {
            let mut record = vm2_slot::json_bridge::to_serde(&JsValue::Object(vm.clone()));
            if subscription_profile_update(&mut record, profile, false).is_none() {
                return Patch::Skip;
            }
            let JsValue::Object(next) = vm2_slot::json_bridge::from_serde(&record) else {
                return Patch::Skip;
            };
            *vm = next;
            changed = true;
            Patch::Mutated
        });
        if result.is_err() {
            tracing::warn!(vm = %vm_id, "could not save subscription after OAuth refresh");
        } else if changed {
            (self.on_resync)("oauth_subscription");
        }
    }

    async fn after_refresh(
        &self,
        vm_id: &str,
        slot_dir: &std::path::Path,
        refreshed: bool,
    ) -> Result<(), String> {
        // slot-oauth.mjs:540-546: seal (done by the worker), mirror to vm.json, then project.
        mirror_refreshed_credential(
            &self.vm_store,
            vm_id,
            &slot_dir.join("cli-home"),
            &self.mirror,
            refreshed,
            vm2_oauth::js::now_ms(),
        )?;
        let Some(delegate) = self.delegate.get() else {
            tracing::warn!(
                vm = %vm_id,
                "[rfpub] HostCredentialsService refresh publisher not attached yet; refusing projection (fail-closed)"
            );
            return Err("credential refresh publisher delegate not attached".into());
        };
        delegate.after_refresh(vm_id, slot_dir, refreshed).await
    }
}

/// Code returned when an optional credential step backend is not attached.
pub const CONSOLE_CREDENTIALS_UNPORTED: &str = "console_credentials_unported";

impl vm2_hostports::console::ConsoleSlot for VmConsoleSlot {
    fn get(&self, id: &str) -> Option<Value> {
        self.vm_store
            .read(id)
            .ok()
            .flatten()
            .map(|o| vm2_slot::json_bridge::to_serde(&JsValue::Object(o)))
    }

    fn exec_user(&self, vm: &Value) -> String {
        vm2_hostports::slothost::exec_user(vm, &self.host.env)
    }

    fn ipv6_enabled(&self) -> bool {
        crate::cp_wire::refresh_record::pool_ipv6_enabled(Some(&self.proxies))
    }

    fn cli_bin(&self, vm: &Value) -> String {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        vm2_hostports::slothost::active_crag_claude_bin(
            &self.host.project_root.to_string_lossy(),
            vm,
            vm2_hostports::host::node_id(vm).is_some(),
            vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            arch,
            &self.host.env,
        )
    }

    fn local_running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
            let name = vm2_slot::naming::container_name(id);
            matches!(
                self.engine.inspect_container(&name).await,
                Ok(Some(d)) if d.get("State").and_then(|s| s.get("Running")).is_some_and(JsValue::truthy)
            )
        })
    }

    /// `stageBundledAuthClaude(projectRoot, vm)` (claude-auth-login.mjs:160): node slots ship
    /// their CLIs; an installed tree is verified as is; otherwise the package is staged
    /// (`materializeCragV2(.., { select: false })`).
    fn stage_auth_claude(&self, vm: &Value) -> Result<(), (String, String)> {
        let lic = self.host.license.clone();
        let check = move |v: &Value| lic.check_license(v, "crag", false);
        let routing = vm2_slot::json_bridge::from_serde(&(self.host.routing)());
        let ctx = vm2_hostports::materialize::LayoutCtx {
            project_root: &self.host.project_root,
            wrap: &self.host.wrap,
            package: &self.host.package,
            check_license: &check,
            routing: &routing,
        };
        stage_auth_claude_with(&ctx, &self.host.env, vm)
    }

    fn push_remote_auth_cli<'a>(
        &'a self,
        vm: &'a Value,
    ) -> BoxFut<'a, vm2_cluster::error::ClusterResult<AuthCragPush>> {
        Box::pin(async move {
            let node = self.runtime.as_ref().and_then(|r| r.node.get().cloned());
            let (Some(node), JsValue::Object(obj)) = (node, vm2_slot::json_bridge::from_serde(vm))
            else {
                return Ok(AuthCragPush::Unsupported);
            };
            node.push_auth_crag_slot(&obj).await
        })
    }

    /// `prepareClaudeClientCredentials(slotExec(projectRoot, vm))` (go-worker-client.mjs:3021):
    /// vm2-oauth's `reconcile_client_credentials` with the refresh through the slot, the file
    /// steps under the single writer's slot turn.
    fn prepare_client_credentials<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<Value, ()>> {
        Box::pin(async move {
            let Some(refresh) = self.refresh.clone() else {
                return Ok(json!({ "ok": false, "error": {
                    "code": CONSOLE_CREDENTIALS_UNPORTED,
                    "message": "kin-gateway: the credential writer is not attached",
                } }));
            };
            Ok(reconcile_slot_client_credentials(
                &self.host,
                &self.proxies,
                refresh,
                self.runtime.as_ref(),
                vm,
                true,
            )
            .await)
        })
    }

    /// `importOauth({ vmId, existing, oauth, source, fromNativeLogin: true, loadSource: 'native_login', actor })`
    /// (slot-shell.mjs:644) = vm2-panel `commit_imported_oauth` with `from_native_login` (BOOT-T1b). The
    /// credential is written only by vm2-oauth's single writer (`RefreshCoordinator::import_credential`).
    fn import_oauth<'a>(
        &'a self,
        vm_id: &'a str,
        existing: &'a Value,
        oauth: Value,
        actor: &'a str,
    ) -> BoxFut<'a, Result<Value, (Option<String>, String)>> {
        Box::pin(async move {
            let (Some((rt, lc)), Some(refresh)) = (self.cred.clone(), self.refresh.clone()) else {
                return Err((
                    Some(CONSOLE_CREDENTIALS_UNPORTED.to_owned()),
                    "kin-gateway: the credential runtime is not attached".to_owned(),
                ));
            };
            use vm2_panel::handlers::slots::credw::commit::{
                CommitArgs, CommitCtx, commit_imported_oauth,
            };
            let cx = CommitCtx {
                rt: rt.clone(),
                lc,
                oauth: refresh,
                clock: Arc::new(|| vm2_jscompat::time::now_millis() as i64),
                import_retry_ms: 100,
            };
            let mut existing = existing.clone();
            let source = oauth
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let r = commit_imported_oauth(
                &cx,
                &mut existing,
                CommitArgs {
                    vm_id: vm_id.to_owned(),
                    oauth,
                    source,
                    name: None,
                    skip_official_cc: false,
                    actor: if actor.is_empty() {
                        "operator".into()
                    } else {
                        actor.to_owned()
                    },
                    load_source: "native_login".into(),
                    attempt: None,
                    from_native_login: true,
                    force_overwrite: true,
                    allow_duplicate_refresh: false,
                },
            )
            .await;
            Ok(if r.ok {
                json!({ "ok": true, "official_cc_bootstrap": r.official_cc_bootstrap })
            } else {
                json!({ "ok": false, "status": r.status, "error": r.error })
            })
        })
    }

    fn now_ms(&self) -> i64 {
        vm2_jscompat::time::now_millis() as i64
    }
}

pub(crate) fn stage_auth_claude_with(
    ctx: &vm2_hostports::materialize::LayoutCtx<'_>,
    slot_env: &vm2_slot::env::SlotEnv,
    vm: &Value,
) -> Result<(), (String, String)> {
    if vm2_hostports::host::node_id(vm).is_some() {
        return Ok(());
    }
    let env = ctx.package.env();
    let owner_ids = || {
        let o =
            vm2_slot::owner::slot_runtime_owner(&vm2_slot::json_bridge::from_serde(vm), slot_env);
        let id = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
        (id(o.uid), id(o.gid))
    };
    if env.is_custom_os_slot(Some(vm)) {
        let arch = env.slot_arch(vm);
        let store_root_str = env.store_for_arch(&arch);
        let store_root = std::path::PathBuf::from(&store_root_str);
        let resolve_tree = || {
            env.installed_root(vm)
                .filter(|p| p.join("manifest.json").is_file())
                .or_else(|| {
                    vm2_crag::shared_store::resolve_shared_store_crag_current_dir(&store_root)
                        .filter(|p| p.join("manifest.json").is_file())
                })
                .or_else(|| {
                    let legacy = store_root.join("crag");
                    legacy.join("manifest.json").is_file().then_some(legacy)
                })
        };
        let crag_tree = resolve_tree();
        if vm2_crag::shared_store::verify_shared_store_auth_claude(
            &store_root,
            &arch,
            crag_tree.as_deref(),
            ctx.package.digests(),
        )
        .is_ok()
        {
            return Ok(());
        }
        let (uid, gid) = owner_ids();
        let r = vm2_hostports::materialize::materialize_crag_v2(ctx, vm, uid, gid, false);
        if r.get("ok") == Some(&Value::Bool(false)) {
            return Err((
                r["code"].as_str().unwrap_or("crag_stage_failed").to_owned(),
                r["error"].as_str().unwrap_or("").to_owned(),
            ));
        }
        let crag_tree = resolve_tree();
        return vm2_crag::shared_store::verify_shared_store_auth_claude(
            &store_root,
            &arch,
            crag_tree.as_deref(),
            ctx.package.digests(),
        )
        .map(|_| ())
        .map_err(|e| (e.code, e.error));
    }
    if let Some(installed) = env.installed_root(vm) {
        if installed.join("manifest.json").is_file() {
            let arch = env.slot_arch(vm);
            let mut opts = vm2_crag::package::VerifyOpts::new(&arch);
            opts.allow_previous_claude = true;
            if vm2_hostports::materialize::is_crag_inference_slot(env, vm, ctx.routing) {
                return vm2_crag::package::verify_crag_v2_tree(
                    &installed,
                    &opts,
                    ctx.package.digests(),
                )
                .map(|_| ())
                .map_err(|e| (e.code.clone(), e.error.clone()));
            }
            let installed_ok =
                vm2_crag::package::verify_crag_v2_tree(&installed, &opts, ctx.package.digests());
            let pkg_root = env.package_root(&arch);
            let needs_refresh = match (&installed_ok, &pkg_root) {
                (Ok(_), Ok(Some(src))) => !vm2_hostports::materialize::files_equal(
                    &src.join("manifest.json"),
                    &installed.join("manifest.json"),
                ),
                (Ok(_), Ok(None) | Err(_)) => false,
                (Err(_), _) => true,
            };
            if !needs_refresh {
                return Ok(());
            }
            let (uid, gid) = owner_ids();
            let r = vm2_hostports::materialize::materialize_crag_v2(ctx, vm, uid, gid, false);
            // Verified again either way: a failed refresh may have touched the tree.
            let now =
                vm2_crag::package::verify_crag_v2_tree(&installed, &opts, ctx.package.digests())
                    .map(|_| ())
                    .map_err(|e| (e.code.clone(), e.error.clone()));
            if r.get("ok") == Some(&Value::Bool(false)) {
                let code = r["code"].as_str().unwrap_or("crag_stage_failed");
                let error = r["error"].as_str().unwrap_or("");
                if installed_ok.is_err() || now.is_err() {
                    return Err((code.to_owned(), error.to_owned()));
                }
                // Outside the macro: `tracing` brings its own `Value` into scope there.
                let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
                tracing::warn!(
                    vm = vm_id,
                    code,
                    error = %vm2_cluster::migration::redact_secrets(error),
                    "[slot-shell] CRAG auth CLI refresh failed; login goes on with the installed, still valid tree"
                );
            }
            return now;
        }
    }
    let (uid, gid) = owner_ids();
    let r = vm2_hostports::materialize::materialize_crag_v2(ctx, vm, uid, gid, false);
    if r.get("ok") == Some(&Value::Bool(false)) {
        return Err((
            r["code"].as_str().unwrap_or("crag_stage_failed").to_owned(),
            r["error"].as_str().unwrap_or("").to_owned(),
        ));
    }
    Ok(())
}

/// The three terminal backends of the panel.
pub struct Consoles {
    pub slot: Arc<dyn vm2_panel::ws::console::SlotConsole>,
    pub desktop: Arc<dyn vm2_panel::ws::console::DesktopConsole>,
    pub node: Arc<dyn vm2_panel::ws::console::NodeConsole>,
}

/// Build the backends from the slot plane and the host plane.
pub fn consoles(
    slots: &crate::cp_wire::slots::SlotPlane,
    host: &Arc<HostPlane>,
    cred: Option<Arc<dyn SlotCredRuntime>>,
) -> Consoles {
    let slot = Arc::new(VmConsoleSlot {
        vm_store: slots.vm_store.clone(),
        engine: slots.engine.clone(),
        host: host.clone(),
        proxies: slots.proxies.clone(),
        refresh: Some(slots.refresh.clone()),
        runtime: Some(slots.runtime.clone()),
        cred: cred.map(|r| (r, slots.lifecycle.clone())),
    });
    Consoles {
        slot: Arc::new(vm2_hostports::console::DockerSlotConsole::new(
            slot,
            host.docker.clone(),
            host.env.clone(),
        )),
        desktop: host.desktop.clone(),
        node: Arc::new(vm2_hostports::node_console::ClusterNodeConsole(Arc::new(
            vm2_hostports::node_console::ManagerNodes(slots.cluster.clone()),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_crag::kernel_catalog::CatalogEnv;
    use vm2_crag::package::{FsPackageTrust, PackageEnv};
    use vm2_hostports::materialize::LayoutCtx;
    use vm2_kernelops::wrap::WrapFiles;

    fn temp_root(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vm2-console-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn refresh_publisher_mirrors_plan_changes_and_preserves_verified_profile() {
        use vm2_oauth::refresh::SlotRef;
        use vm2_oauth::worker::{EgressView, NoPublish, RefreshPublisher};
        use vm2_sched_helpers::panel::slots::quota::fable_plan_eligible;

        let root = temp_root("refresh-plan");
        let slot = SlotRef {
            vm_id: "vm-1".into(),
            home_dir: root.join("vms/vm-1/cli-home"),
            egress: EgressView::Explicit(String::new()),
        };
        fs::create_dir_all(slot.home_dir.join(".claude")).unwrap();
        fs::write(
            vm2_oauth::credfile::slot_worker_credential_path(&slot.home_dir),
            json!({"claudeAiOauth":{"accessToken":"test", "refreshToken":"test",
                "accountUuid":"a", "orgUuid":"o", "subscriptionType":"pro"}})
            .to_string(),
        )
        .unwrap();
        let path = root.join("vms/vm-1.json");
        fs::write(
            &path,
            json!({"id":"vm-1", "claude":{"account_uuid":"a", "org_uuid":"o",
            "subscription_type":"pro"}})
            .to_string(),
        )
        .unwrap();
        let syncs = Arc::new(AtomicUsize::new(0));
        let count = syncs.clone();
        let publisher = MirroringRefreshPublisher {
            vm_store: Arc::new(vm2_slot::vm_file::VmStore::new(
                root.to_string_lossy(),
                Arc::new(vm2_slot::util::SystemClock),
            )),
            mirror: RefreshMirror {
                lifecycle: Arc::new(vm2_oauth::lifecycle::NoLifecycle),
                machine_profile: None,
            },
            delegate: Arc::new(std::sync::OnceLock::from(
                Arc::new(NoPublish) as Arc<dyn vm2_oauth::worker::RefreshPublisher>
            )),
            on_resync: Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        };
        let read = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
        let mirror = || publisher.after_refresh(&slot.vm_id, slot.home_dir.parent().unwrap(), true);
        assert!(!fable_plan_eligible(&read()));
        mirror().await.unwrap();
        let observed_at = vm2_oauth::js::now_ms();
        let profile = vm2_oauth::usage_probe::oauth_subscription_from_profile(
            &json!({"account":{"uuid":"a"},"organization":{"uuid":"o",
                "organization_type":"claude_team","seat_tier":"team_premium"}}),
            observed_at,
        );
        publisher.publish_subscription(&slot.vm_id, &profile);
        assert!(fable_plan_eligible(&read()));
        mirror().await.unwrap();
        assert_eq!(read()["claude"]["subscription_type"], "team");
        assert!(fable_plan_eligible(&read()));
        mirror().await.unwrap();
        let refreshed_at =
            vm2_oauth::js::date_parse(read()["claude"]["refreshed_at"].as_str().unwrap()).unwrap();
        let pro_observed_at = vm2_oauth::js::now_ms()
            .max(refreshed_at)
            .max(observed_at + 1);
        publisher.publish_subscription(
            &slot.vm_id,
            &json!({"subscription_type":"pro",
            "account_uuid":"a", "org_uuid":"o", "observed_at":pro_observed_at}),
        );
        assert!(!fable_plan_eligible(&read()));
        assert_eq!(syncs.load(Ordering::Relaxed), 2);
        fs::remove_dir_all(root).unwrap();
    }

    fn fake_elf64(tag: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&3u16.to_le_bytes());
        b[18..20].copy_from_slice(&62u16.to_le_bytes());
        b[64..64 + tag.len().min(64)].copy_from_slice(&tag[..tag.len().min(64)]);
        b
    }

    fn seed_signed_crag_pkg(dir: &Path) {
        fs::create_dir_all(dir.join("claude-code-2.1.321")).unwrap();
        let crag_bin = fake_elf64(b"crag-5.0.3");
        let claude_bin = fake_elf64(b"claude-2.1.321");
        let mut payload_enc = b"CRAGV2E1".to_vec();
        payload_enc.extend_from_slice(&[0x42u8; 64]);
        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=\n-----END PUBLIC KEY-----\n";

        fs::write(dir.join("crag-v2"), &crag_bin).unwrap();
        fs::set_permissions(dir.join("crag-v2"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("crag-v2.payload.enc"), &payload_enc).unwrap();
        fs::write(dir.join("crag-license-public.pem"), pem).unwrap();
        let claude_path = dir.join("claude-code-2.1.321/claude");
        fs::write(&claude_path, &claude_bin).unwrap();
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = json!({
            "family": "crag",
            "version": "v2",
            "software_version": "5.0.3",
            "arch": "amd64",
            "runtime": "native",
            "entrypoint": "crag-v2",
            "encrypted": true,
            "authorization": {
                "scheme": "ed25519-x25519-v1",
                "product": "crag-v2",
                "public_key": "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw",
                "public_key_id": "fe812c12f3ab4ce6ac5db69ac352f906cb1b11ef43fb33e252ef7ff552263889",
            },
            "payload": {
                "path": "crag-v2.payload.enc",
                "format": "CRAGV2E1",
                "algorithm": "aes-256-gcm",
                "key_id": "26a7b94c20fd44867de7c7f211d490a70fb562c417d58eb7ced7af1588cbd073",
                "plaintext_sha256": "a0048eab957e905de426e9af3a412075c0579a9bc711dd92242d0b57a1ccde83",
                "ciphertext_sha256": "6b9a269d2b7a23ff779bcd2a942ec0d92518b41053029fd73bb07505405ab5fc",
                "signature": "r9Lm5tZiOZxhJe0iocWtN-e-ureuR2qwmV1AQdr2r9Sw-cBpKv2rYKf_Pq-OWQAY8ZwdbUZGT2JRul9AhpTyBQ",
            },
            "officialClaude": {
                "version": "2.1.321",
                "bundled": true,
                "path": "claude-code-2.1.321/claude",
                "sha256": "a1e52e03e98af6b15ee2e35a883b72169a295c12d057267212096f04871542af",
                "signature": "zm_-l4sEnB5RWJQoQ04M9isRd-K2pOOChgMOwfwymXzho4KSyYYeEZGwJ2W8z557k9QQIYbIesmnLB5Z6w32Bw",
                "elf": { "format": "ELF64", "endian": "little", "machine": 62 },
            },
            "capabilities": [
                "official_full",
                "zero",
                "cancel",
                "telemetry",
                "unix_socket_envelope",
                "headless_claude_bridge_v1",
            ],
            "sha256": {
                "crag-v2": "402764fd39d7044f09bdd993add030f202bdaf7b4fe71d12f302fe62c3c2c080",
                "crag-v2.payload.enc": "6b9a269d2b7a23ff779bcd2a942ec0d92518b41053029fd73bb07505405ab5fc",
                "crag-license-public.pem": "5cc558a6d81dbb983bb823d90d832fe06569c2cd75488b299986fc36b3d5306f",
                "claude-code-2.1.321/claude": "a1e52e03e98af6b15ee2e35a883b72169a295c12d057267212096f04871542af",
            }
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn make_pkg_and_wrap(root: &Path) -> (FsPackageTrust, WrapFiles) {
        let pkg_env = PackageEnv {
            project_root: root.to_path_buf(),
            host_arch: "amd64".into(),
            docker_default_platform: String::new(),
            crag_v2_root: String::new(),
            os_runtime_mode: String::new(),
            shared_store_dir: String::new(),
        };
        let wrap = WrapFiles {
            catalog: CatalogEnv {
                package: pkg_env.clone(),
                wrap_cli_root: String::new(),
                kernel_bin: String::new(),
            },
            native_cli_capture: false,
            now_ms: || 1_700_000_000_000,
        };
        (FsPackageTrust::new(pkg_env), wrap)
    }

    #[test]
    fn stage_auth_claude_self_heals_missing_or_restrictive_store_and_rejects_escape() {
        let root = temp_root("stage");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let slot_env = vm2_slot::env::SlotEnv::empty();
        let vm = json!({
            "id": "slot-auth-d13",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
        });

        let store = root.join("store");
        assert!(!store.exists());
        // 1. Missing store is healed via materialize_crag_v2(..., select=false).
        stage_auth_claude_with(&ctx, &slot_env, &vm).expect("initial stage must heal store");
        let bin = vm2_crag::shared_store::resolve_shared_store_claude_current_bin(&store)
            .expect("store/claude/current must resolve");
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // 2. Restrictive 0700 store / 0500 binary fails verification, triggers heal, and is fixed back to 0755/0555.
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect("restrictive store permissions must be healed for non-root Docker slots");
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o555
        );

        // 3. Escaping symlink with no package available fails closed.
        fs::remove_dir_all(&pkg_dir).unwrap();
        let claude_link = store.join("claude/current");
        fs::remove_file(&claude_link).unwrap();
        symlink("/bin/sh", &claude_link).unwrap();
        let err = stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect_err("escaping symlink with missing package must fail closed");
        assert!(!err.0.is_empty());

        fn make_writable_tree(p: &Path) {
            if let Ok(st) = fs::symlink_metadata(p) {
                if st.is_dir() {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
                    if let Ok(rd) = fs::read_dir(p) {
                        for e in rd.flatten() {
                            make_writable_tree(&e.path());
                        }
                    }
                }
            }
        }
        make_writable_tree(&root);
        let _ = fs::remove_dir_all(&root);
    }

    fn seed_legacy_unsigned_crag_tree(dir: &Path) {
        // Reproduce the legacy CRAG v2 layout where the encrypted payload and sha256 map are
        // intact, but `officialClaude` is bundled without `sha256`/`signature` -> fails
        // verification specifically with `crag_v2_auth_invalid`.
        seed_signed_crag_pkg(dir);
        let manifest_path = dir.join("manifest.json");
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest["software_version"] = json!("3.1.3");
        if let Some(official) = manifest
            .get_mut("officialClaude")
            .and_then(Value::as_object_mut)
        {
            official.remove("sha256");
            official.remove("signature");
        }
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn stage_auth_claude_self_heals_legacy_unsigned_wrap_slot_without_touching_wrapper() {
        let root = temp_root("wrap-self-heal");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);

        let vm = json!({
            "id": "slot-wrap-1",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
            // Left over from before the slot was switched back to `wrap`.
            "kernel_installation": { "kernel": "crag" },
        });
        let kin_dir = root.join("vms/slot-wrap-1/cli-home/.kin");
        let installed = kin_dir.join("crag-v2");
        seed_legacy_unsigned_crag_tree(&installed);

        let wrapper_path = kin_dir.join("kin-kernel");
        let wrap_wrapper = vm2_kernelops::wrap::wrap_kernel_wrapper_script();
        fs::write(&wrapper_path, &wrap_wrapper).unwrap();
        fs::set_permissions(&wrapper_path, fs::Permissions::from_mode(0o755)).unwrap();

        let kernel_json_path = root.join("vms/slot-wrap-1/run/kernel.json");
        fs::create_dir_all(kernel_json_path.parent().unwrap()).unwrap();
        let kernel_json_before = br#"{"dataplane":"wrap","kernel":"wrap"}"#;
        fs::write(&kernel_json_path, kernel_json_before).unwrap();

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let slot_env = vm2_slot::env::SlotEnv::empty();

        stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect("wrap slot with legacy unsigned CRAG tree must self-heal");

        assert_eq!(
            fs::read_to_string(&wrapper_path).unwrap(),
            wrap_wrapper,
            "wrap kin-kernel wrapper must remain untouched (select=false)"
        );
        assert_eq!(
            fs::read(&kernel_json_path).unwrap(),
            kernel_json_before,
            "run/kernel.json must remain byte-identical"
        );
        let mut opts = vm2_crag::package::VerifyOpts::new("amd64");
        opts.allow_previous_claude = true;
        let verified = vm2_crag::package::verify_crag_v2_tree(&installed, &opts, package.digests())
            .expect("healed tree must verify cleanly");
        assert_eq!(verified.manifest["software_version"], "5.0.3");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_auth_claude_refuses_overwrite_on_active_crag_inference_slot() {
        let crag =
            vm2_slot::json_bridge::from_serde(&json!({ "inference": { "dataplane": "crag" } }));
        let unset = JsValue::Null;
        for (tag, vm, routing, install_crag_wrapper) in [
            (
                "crag-inherited",
                json!({
                    "id": "slot-crag-inherited",
                    "kernel": "ubuntu-24.04",
                    "runtime_type": "docker",
                }),
                &crag,
                false,
            ),
            (
                "crag-dataplane",
                json!({
                    "id": "slot-crag-dp",
                    "kernel": "ubuntu-24.04",
                    "runtime_type": "docker",
                    "dataplane": "crag",
                }),
                &unset,
                false,
            ),
            // No dataplane anywhere: the last kernel install decides.
            (
                "crag-kernel-install",
                json!({
                    "id": "slot-crag-ki",
                    "kernel": "ubuntu-24.04",
                    "runtime_type": "docker",
                    "kernel_installation": { "kernel": "crag" },
                }),
                &unset,
                false,
            ),
            (
                "crag-wrapper",
                json!({
                    "id": "slot-crag-wr",
                    "kernel": "ubuntu-24.04",
                    "runtime_type": "docker",
                    "dataplane": "wrap",
                }),
                &unset,
                true,
            ),
        ] {
            let root = temp_root(tag);
            let pkg_dir = root.join("share/crag/kernels/v2/amd64");
            seed_signed_crag_pkg(&pkg_dir);

            let id = vm["id"].as_str().unwrap();
            let kin_dir = root.join("vms").join(id).join("cli-home/.kin");
            let installed = kin_dir.join("crag-v2");
            seed_legacy_unsigned_crag_tree(&installed);
            if install_crag_wrapper {
                let wrapper = kin_dir.join("kin-kernel");
                fs::write(
                    &wrapper,
                    vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
                )
                .unwrap();
                fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let manifest_before = fs::read(installed.join("manifest.json")).unwrap();

            let (package, wrap) = make_pkg_and_wrap(&root);
            let allow_license = |_: &Value| json!({ "ok": true });
            let ctx = LayoutCtx {
                project_root: &root,
                wrap: &wrap,
                package: &package,
                check_license: &allow_license,
                routing,
            };
            let slot_env = vm2_slot::env::SlotEnv::empty();

            let err = stage_auth_claude_with(&ctx, &slot_env, &vm)
                .expect_err("active CRAG inference slot must fail closed");
            assert_eq!(err.0, "crag_v2_manifest_invalid", "case {tag}: {err:?}");
            assert!(
                err.1.contains("authorization is invalid"),
                "case {tag}: {err:?}"
            );
            assert_eq!(
                fs::read(installed.join("manifest.json")).unwrap(),
                manifest_before,
                "case {tag}: existing manifest must not be overwritten"
            );

            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn stage_auth_claude_fails_closed_when_control_plane_package_tampered() {
        let root = temp_root("wrap-tampered-src");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        fs::write(pkg_dir.join("crag-v2"), fake_elf64(b"tampered")).unwrap();

        let vm = json!({
            "id": "slot-wrap-tampered",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
        });
        let installed = root.join("vms/slot-wrap-tampered/cli-home/.kin/crag-v2");
        seed_legacy_unsigned_crag_tree(&installed);
        let manifest_before = fs::read(installed.join("manifest.json")).unwrap();

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let slot_env = vm2_slot::env::SlotEnv::empty();

        let err = stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect_err("tampered control-plane package must fail closed");
        assert!(!err.0.is_empty());
        assert_eq!(
            fs::read(installed.join("manifest.json")).unwrap(),
            manifest_before,
            "existing slot tree must be preserved when control-plane source is invalid"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_auth_claude_keeps_valid_wrap_tree_when_control_plane_package_absent() {
        let root = temp_root("wrap-offline-valid");
        let vm = json!({
            "id": "slot-wrap-offline",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
        });
        let installed = root.join("vms/slot-wrap-offline/cli-home/.kin/crag-v2");
        seed_signed_crag_pkg(&installed);

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let slot_env = vm2_slot::env::SlotEnv::empty();

        stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect("valid pre-staged wrap tree must succeed when control-plane package is absent");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_auth_claude_keeps_valid_wrap_tree_when_the_refresh_fails() {
        let root = temp_root("wrap-valid-tampered-src");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);
        fs::write(pkg_dir.join("crag-v2"), fake_elf64(b"tampered")).unwrap();
        let vm = json!({
            "id": "slot-wrap-keep",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
        });
        let installed = root.join("vms/slot-wrap-keep/cli-home/.kin/crag-v2");
        seed_signed_crag_pkg(&installed);
        let manifest_path = installed.join("manifest.json");
        let mut old: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        old["software_version"] = json!("5.0.2");
        fs::write(&manifest_path, serde_json::to_vec_pretty(&old).unwrap()).unwrap();
        let before = fs::read(&manifest_path).unwrap();

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        stage_auth_claude_with(&ctx, &vm2_slot::env::SlotEnv::empty(), &vm)
            .expect("a valid installed tree must survive a damaged control-plane package");
        assert_eq!(fs::read(&manifest_path).unwrap(), before);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_auth_claude_syncs_valid_outdated_wrap_slot_without_touching_wrapper() {
        let root = temp_root("wrap-valid-outdated");
        let pkg_dir = root.join("share/crag/kernels/v2/amd64");
        seed_signed_crag_pkg(&pkg_dir);

        let vm = json!({
            "id": "slot-wrap-outdated",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "dataplane": "wrap",
        });
        let kin_dir = root.join("vms/slot-wrap-outdated/cli-home/.kin");
        let installed = kin_dir.join("crag-v2");
        seed_signed_crag_pkg(&installed);
        let manifest_path = installed.join("manifest.json");
        let mut old_manifest: Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        old_manifest["software_version"] = json!("5.0.2");
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&old_manifest).unwrap(),
        )
        .unwrap();

        let wrapper_path = kin_dir.join("kin-kernel");
        let wrap_wrapper = vm2_kernelops::wrap::wrap_kernel_wrapper_script();
        fs::write(&wrapper_path, &wrap_wrapper).unwrap();
        fs::set_permissions(&wrapper_path, fs::Permissions::from_mode(0o755)).unwrap();

        let (package, wrap) = make_pkg_and_wrap(&root);
        let allow_license = |_: &Value| json!({ "ok": true });
        let ctx = LayoutCtx {
            project_root: &root,
            wrap: &wrap,
            package: &package,
            check_license: &allow_license,
            routing: &JsValue::Null,
        };
        let slot_env = vm2_slot::env::SlotEnv::empty();

        // Precondition: the outdated slot tree itself passes verification.
        let mut opts = vm2_crag::package::VerifyOpts::new("amd64");
        opts.allow_previous_claude = true;
        let before = vm2_crag::package::verify_crag_v2_tree(&installed, &opts, package.digests())
            .expect("outdated slot tree must verify before sync");
        assert_eq!(before.manifest["software_version"], "5.0.2");

        stage_auth_claude_with(&ctx, &slot_env, &vm)
            .expect("valid outdated wrap slot must auto-sync to control-plane package");

        let after = vm2_crag::package::verify_crag_v2_tree(&installed, &opts, package.digests())
            .expect("synced slot tree must verify");
        assert_eq!(after.manifest["software_version"], "5.0.3");
        assert_eq!(
            fs::read_to_string(&wrapper_path).unwrap(),
            wrap_wrapper,
            "wrap kin-kernel wrapper must remain untouched"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
