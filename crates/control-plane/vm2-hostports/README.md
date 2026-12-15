# vm2-hostports

Plan I2: the production implementations of the slot-side ports other packages left as traits,
so vm2d (I1) only wires them. Departures from Node: `DIFFERENCES.md` (H-*).

## Ports

| port (crate) | implementation | tested |
|---|---|---|
| AFO backend-mode store (P6) | `stores::AfoBackendModeStore` over `settings::PgSettingsKv` | Node oracle golden (10 scenarios / 43 steps), PG |
| supplier-tag store (P6, Gemini panel `SupplierTags`) | `stores::SupplierTagStore`, `stores::GeminiSupplierTags` | Node oracle golden (6 / 47), PG |
| `SlotConsole` (vm2-panel P2) | `console::DockerSlotConsole` (+ `shell` texts, `slothost`) | Node golden: 6 attach scenarios / 37 Docker calls replayed on fake dockerd; shell texts 9 cases |
| `DesktopConsole` (P2) + desktop status / toggle (P6) | `desktop::SlotDesktop` | Node golden (body 3, ownership 8, action 7); flow on fake dockerd |
| `NodeConsole` (P2 via vm2-cluster) | `node_console::ClusterNodeConsole` over `ManagerNodes` (+ `SshSession::shell`) | fake SSH session |
| `GuestTransport` (vm2-crag) | `crag::HostGuestTransport` | vm2-crag `KvmProjection` on fake dockerd + fake slot agent |
| `InventoryProbe` (vm2-crag) | `crag::HostInventoryProbe` | fake dockerd (running / stopped / missing / unknown) |
| `ReadinessDocker` (vm2-kernelops) | `readiness::HostReadiness` | fake dockerd |
| `PackageExit` (vm2-slot) | `package_exit::ControllerPackageExit` over vm2-panel `ProxyService` | real exit controller |
| `CreateEnv` host half (vm2-slot) | `create_env::HostCreateEnv` + `LocalKvmProbe` | Node golden (`canBindProxyToVm` 8), probe paths on fake dockerd |
| `NodeBootEnv` (vm2-cluster) | `node_boot::HostNodeBootEnv` | Node golden (`cragSlotPayload` 7 files + digest, `pushLiveWrap` list), run files |
| kernel supervisor (`restartRustKernel`) | `kernel::KernelSupervisor` | Node golden: 5 Docker scenarios, command sequence on fake dockerd + fake kernel |
| kernel layout (`materializeWrapCli` / `materializeCragV2`) | `materialize` | Node golden: 5 steps, result + whole `.kin` tree |
| `KernelExecution` (vm2-kernelops) incl. `InstallOps`, `KernelSwitchRuntime` (vm2-slot), `FleetOps` (vm2-slot), `OfficialCcExec` (vm2-slot), `DataplaneOps` | `execution::HostKernelExecution` (`HostInstallOps`, `HostSwitchRuntime`, `HostFleetOps`, `HostOfficialCc`, `HostDataplaneOps`) | vm2-slot `apply_slot_policy` through the runtime; install rules |
| P6 `Slot*Runtime` / `SlotDataSource` (store + slot-side halves) | `p6::P6Host` | shapes |
| seed files `initializeSlotSeedFiles` (I2b) | `seed` (+ `SeedHosts`: local / node `slotHost`) | Node oracle: 17 scenarios, whole `vms/` tree |
| CRAG rollback copy `prepare/restoreCragRollback` (I2b) | `rollback` (wired in `HostInstallOps`) | Node oracle: 19 scenarios |
| identity collection `collectSlotIdentity` (I2b) | `identity` (guest script byte-identical) | Node oracle: 16 scenarios |
| kernel change check `inspectKernelChanges` (I2b) | `materialize::inspect_kernel_change` | Node oracle: 11 scenarios |
| exit executor `ensureProxyEgress` / `stopProxyEgress` (I2b, I1b-02) | `egress` (`EngineEgressDocker`, `SystemHostNet`, `SystemHostProcs`, `EgressExec`) | Node oracle: 8 scenarios on fake dockerd + recorded iptables / ip / ss; vm2d BOOT parity 3 scenarios |
| node image payload `slotPayload` (I2b) | `slot_payload::SlotPayloadEnv` | Node oracle: 13 scenarios |
| node kernel deploy / payload refresh (I2b) | vm2-cluster `push_kernel_selection` / `refresh_docker_slot_payload`, wired in `HostInstallOps::deploy_baked` / `refresh_cluster_slot` | Node replay: 8 + 9 scenarios (every ssh / SFTP / Engine op) |
| official-CC memory / seed steps (I2b) | `HostOfficialCc::{idle,raise,restore}_memory`, `apply_seed` | Node oracle: 5 scenarios |

Reused, not duplicated: vm2-slot's Engine client / `run_in_slot` / agent RPC / `write_kernel_config` /
`write_worker_files` / image-mismatch rule, vm2-kernelops' health client / `WrapFiles`, vm2-crag's
package verify / `FsLicense`, vm2-oauth's native-login launcher, vm2-gemini-admin's tag parsing,
vm2-panel P8's `observe_state` / `published_config`.

## vm2d wiring (I1)

```rust
use vm2_hostports::*;
let local = Arc::new(Engine::new(UnixConnector::new(docker_socket), &public_ip));
let docker: Arc<dyn host::DockerHosts> =
    Arc::new(host::LocalAndNodes { local: local.clone(), cluster: Some(cluster_mgr.clone()) });

// 1. Stores (leader, after the store opens)
let kv = settings::PgSettingsKv::load(store.clone(),
    &[stores::AFO_BACKEND_MODE_KEY, stores::AFO_SUPPLIER_TAGS_KEY]).await?;
let afo = Arc::new(stores::AfoBackendModeStore::from_process_env(Some(kv.clone()), now.clone()));
let tags = Arc::new(stores::SupplierTagStore::new(Some(kv.clone()), Some(list_cache_invalidate), now));
//    Gemini panel: supplier_tags = Some(Arc::new(stores::GeminiSupplierTags(tags.clone())))
//    standby → leader: kv.reload().await;  shutdown: kv.flush().await

// 2. Panel terminals (P2)
let console = Arc::new(console::DockerSlotConsole::new(Arc::new(<ConsoleSlot impl>), docker.clone(), env.clone()));
//    ConsoleSlot: get = getVm; exec_user = slothost::exec_user(vm, &env);
//    cli_bin = slothost::active_crag_claude_bin(root, vm, node_id(vm).is_some(), DEFAULT_CRAG_CLAUDE_VERSION, "x64", &env);
//    local_running = inspect running; stage_auth_claude = materialize::materialize_crag_v2(.., select: false) result;
//    prepare_client_credentials / import_oauth = vm2-oauth (RefreshCoordinator / import), now_ms.
let desktop = Arc::new(desktop::SlotDesktop::new(Arc::new(<DesktopRecords impl>), docker.clone(),
    desktop::DesktopConfig::from_env(&env, |k| std::env::var(k).ok())));
let nodes = Arc::new(node_console::ClusterNodeConsole(Arc::new(node_console::ManagerNodes(cluster_mgr.clone()))));
panel_state.slot_console(console).desktop_console(desktop.clone()).node_console(nodes);
//    P2 req. 9: vm2-slotjobs SlotShell::live_tokens → panel_state.shell.live_tokens()

// 3. CRAG (replaces P8 DockerGuestTransport / DockerInventoryProbe so node slots work)
let transport = Arc::new(crag::HostGuestTransport { docker: docker.clone(), project_root: root.clone() });
let probe = crag::HostInventoryProbe { docker: docker.clone(), kernel: slot_kernel_health, run_root };
let readiness = readiness::HostReadiness { docker: docker.clone() };   // SlotSubscriptionHost.docker

// 4. Slot lifecycle pieces
let pkg_exit = package_exit::ControllerPackageExit::new(proxy_service.clone(), Arc::new(move || afo.get_config()["allow_platform_proxy_fallback"] == true));
let kvm = Arc::new(create_env::LocalKvmProbe::new(Arc::new(create_env::SystemKvmHost { container_name, docker_socket }), host::SlotDocker::Local(local.clone())));
let create_env = vm2_slot::identity::source::IdentityCreateEnv { identity, host: Arc::new(create_env::HostCreateEnv { kvm: kvm.clone(), routing, crag_supported, wrap: wrap_files.clone(), package: package.clone(), ensure_slot, proxy_row, random }) };
//    vm2-cluster SystemLocalHost.kvm = || kvm.probe(&routing(), false).to_json()
let boot_env = node_boot::HostNodeBootEnv { env, project_root, routing, wrap: wrap_files.clone(), package, license, remote_grant: Some(cluster_remote_grant), guest: Some(transport.clone()), publishing: node_license_publishing.clone() /* shared with SlotSubscriptionHost::node_kvm */, worker_bin: node_boot::HostNodeBootEnv::default_worker_bin(&env, &root), egress_bin, egress_go, pool_config, ipv6, allow_tcg, persist_machine, after_credentials, now_ms };

// 5. Kernel execution (S6c)
let supervisor = Arc::new(kernel::KernelSupervisor::new(root.clone(), env.clone(), docker.clone(), Arc::new(<KernelHooks impl>)));
//    KernelHooks: sync_run = node push of run/ (local: Ok), publish_kvm_license / clear_kvm_subscription = vm2-crag KvmProjection,
//    check_license = FsLicense::check_license(vm, dp, true), kernel_cpu_script / apparmor_script = docker/kin-kvm/guest files.
let deps = Arc::new(execution::ExecDeps { project_root, env, docker, kernel: supervisor, wrap: wrap_files, package, license, subscription: Some(host_subscription), lifecycle, routing, wait_drain, reset_health, schedulable_credential, target_image_id, now_ms });
let exec = Arc::new(execution::HostKernelExecution { deps: deps.clone(),
    fleet: Arc::new(execution::HostFleetOps { deps: deps.clone(), installer: Some(install_fn) }),
    dataplane: Arc::new(execution::HostDataplaneOps { deps: deps.clone(), kernel_sync: Some(kernel_sync_fn) }) });
//    SlotKernelInstaller.exec = exec

// 5b. I2b: ExecDeps.seed_hosts (node slots' seed publication, baked kernel deploy and payload
//     refresh go through `seed_hosts.node`, set in vm2d `attach`); the exit executor
//     `egress::EgressExec` (vm2d `wire::egress::host_executor`) behind the start path and the
//     proxy routes; `slot_payload::SlotPayloadEnv` as the node image jobs' payload source.
// 6. P6 runtimes: forward the store / slot-side methods to
let p6 = p6::P6Host { afo, tags, desktop: Some(desktop), kvm: Some(kvm), crag_supported, crag_debian13_assets, routing };
```

### P6 runtimes: method → source

| P6 method | source |
|---|---|
| `afo_config` / `afo_view` / `afo_update` / `afo_enabled` / `allow_external_owner_ids` | `P6Host` |
| `supplier_tag(s)` / `supplier_apply` / `apply_supplier` / `check_supplier`, `PanelPort::supplier_tag_remove` | `P6Host` |
| `create_options`, `desktop_status`, `desktop_set` | `P6Host` |
| `fleet_ops`, `package_exit`, `package_identity` (fleet) | `HostFleetOps`, `ControllerPackageExit`, vm2-slot `IdentityPackage` |
| `factory` (create) | vm2-slot `BodyFactory { env: &IdentityCreateEnv{ host: HostCreateEnv } }` |
| `SlotDataSource::inputs.live_health` | `KernelSupervisor::health` per slot |
| account quota, scheduler, request log, health / usage monitors, lifecycle tracker, panel users, test schedule, inventory runner | other crates (vm2d forwards) |

## Tests

`bash .cache/vm2-rust/tools/lbuild.sh <slot> <worktree> -- test -p vm2-hostports`
(`VM2API_TEST_PG_URL` for the PG test, schema `i2_*` dropped at the end;
`VM2_DIFFTEST_NODE_MODULES` for oracle goldens). Goldens regenerate with `VM2_DIFFTEST_REGEN=1`
(oracle ones) or `node --experimental-test-module-mocks tests/golden/gen/<name>.mjs > tests/golden/<name>.json`
from the worktree root with `node_modules` linked; synthetic data only.
