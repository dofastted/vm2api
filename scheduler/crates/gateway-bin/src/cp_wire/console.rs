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
use vm2_hostports::BoxFut;
use vm2_panel::handlers::slots::credw::port::SlotCredRuntime;
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::jscompat_local::json::JsValue;

/// [`vm2_hostports::console::ConsoleSlot`] over the slot files and this host's Docker.
pub struct VmConsoleSlot {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub engine: Arc<Engine<UnixConnector>>,
    pub host: Arc<HostPlane>,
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
        slot: crate::cp_wire::refresh_record::oauth_slot_ref(&host.project_root, vm).unwrap_or(
            vm2_oauth::refresh::SlotRef {
                vm_id: id.to_owned(),
                home_dir: home.clone().unwrap_or_default(),
                egress: vm2_oauth::worker::EgressView::Unbound,
            },
        ),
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

    fn cli_bin(&self, vm: &Value) -> String {
        vm2_hostports::slothost::active_crag_claude_bin(
            &self.host.project_root.to_string_lossy(),
            vm,
            vm2_hostports::host::node_id(vm).is_some(),
            vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            "x64",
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
        if vm2_hostports::host::node_id(vm).is_some() {
            return Ok(());
        }
        let env = self.host.package.env();
        if let Some(installed) = env.installed_root(vm) {
            if installed.join("manifest.json").is_file() {
                let mut opts = vm2_crag::package::VerifyOpts::new(&env.slot_arch(vm));
                opts.allow_previous_claude = true;
                return vm2_crag::package::verify_crag_v2_tree(
                    &installed,
                    &opts,
                    self.host.package.digests(),
                )
                .map(|_| ())
                .map_err(|e| (e.code.clone(), e.error.clone()));
            }
        }
        let lic = self.host.license.clone();
        let check = move |v: &Value| lic.check_license(v, "crag", false);
        let ctx = vm2_hostports::materialize::LayoutCtx {
            project_root: &self.host.project_root,
            wrap: &self.host.wrap,
            package: &self.host.package,
            check_license: &check,
        };
        let o = vm2_slot::owner::slot_runtime_owner(
            &vm2_slot::json_bridge::from_serde(vm),
            &self.host.env,
        );
        let id = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
        let r =
            vm2_hostports::materialize::materialize_crag_v2(&ctx, vm, id(o.uid), id(o.gid), false);
        if r.get("ok") == Some(&Value::Bool(false)) {
            return Err((
                r["code"].as_str().unwrap_or("crag_stage_failed").to_owned(),
                r["error"].as_str().unwrap_or("").to_owned(),
            ));
        }
        Ok(())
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
