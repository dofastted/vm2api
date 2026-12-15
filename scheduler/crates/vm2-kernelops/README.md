# vm2-kernelops

Slot-side kernel execution for vm2d (plan S6c): the production implementations behind the P8
kernel / CRAG routes of vm2-panel.

| piece | Node (2.0.148.2) | module |
|---|---|---|
| `KernelHealth` (P8 trait) | `rustKernelHealth` / `workerHealth` / `rustKernelReachable`, inventory probe | `health`, `kernel_health::SlotKernelHealth` |
| `KernelInstaller` (P8 trait) | `installKernelTargets`, cancel registry, pull, download, wrap sample, binary writers, dataplane batch, wrap repair | `install`, `release`, `wrap`, `dataplane`, `installer::SlotKernelInstaller` |
| `SubscriptionHost` (vm2-crag) | `createCragSubscription` wiring (server.mjs:2077-2098), `subscriptionTargetChecks` | `subhost::SlotSubscriptionHost`, `subhost::build_host_subscription` |
| `RemoteGrant` (P8 trait) | `projectRemoteGrant` | `remote_grant::ClusterRemoteGrant` |
| cluster delivery | `publishClusterSubscription` | `cluster_publish::ClusterSubscriptionPublisher` |
| teardown callback | `teardownSlot` → `destroySlot({ requireConfirmation })` | `teardown::destroy_callback` |

Departures from Node: `DIFFERENCES.md` (S6c-1..8).

## vm2d wiring

1. **Kernel health** (inventory probe): `SlotKernelHealth { project_root, list: listVms→getVm,
   routing, run_root: KIN_SLOT_RUN_ROOT, relay_paths: |node, vm| mgr.slot_relay_paths(..),
   check: |vm| FsLicense::check_license(&{...vm, dataplane:'crag', crag_kernel_version:'v2'}, "crag", true),
   linux: cfg!(linux), now_ms }` → `DockerInventoryProbe { engine, kernel: Arc<SlotKernelHealth>, run_root }`
   → `RuntimeInventory::new(probe, license, env)`.
2. **Subscription host**: `SlotSubscriptionHost { registry: LifecycleRegistry(lifecycle),
   routing, trust: FsTrust { license, package }, kvm: KvmProjection(DockerGuestTransport, FsLicense,
   GuestScripts::load(root)) with is_custom = is_custom_kvm_mode, inventory: Some(inventory),
   cluster: Some(ClusterSubscriptionPublisher::new(ManagerSessions { mgr, env }, license)),
   docker: <ReadinessDocker over vm2-slot's Engine: inspect running / mounts, run_in_slot>,
   public_dir: public_directory(root, KIN_DATA_DIR) as the host sees it, linux, slot_env }`, then
   `build_host_subscription(HostParts { project_root, kin_data_dir, origin, sources, env, fetch:
   NodeFetch, host, license })` → `HostSubscription` for P8 (`P8Deps.subscription`, `boot`).
3. **Remote grant**: `FsSlotLicenses.remote = Some(Arc::new(ClusterRemoteGrant::new(Arc::new(
   ManagerSessions { mgr, env }))))`.
4. **Kernel installer**: `SlotKernelInstaller { lifecycle, installer: Installer::new(lifecycle,
   registry), registry: InstallRegistry::new() (one per process; also the cache reservations the
   pull checks), pull: PullEnv { project_root, package: FsPackageTrust, crag_v2_root, wrap_cli_root,
   kernel_bin, registry, now_ms, uuid }, release: ReleaseSource::github(NodeFetch, GITHUB_TOKEN),
   wrap: WrapFiles { catalog, native_cli_capture: false, now_ms }, dataplane: DataplaneSwitch {
   lifecycle, routing, ops, batch_lock }, routing: SharedRouting { routing.json + persist },
   exec: <vm2d's KernelExecution>, official_cc_config: || routing.official_cc }` →
   `SlotKernelOps.installer`.
   `KernelExecution` is vm2d's execution layer: `install_ops(bind)` = an `InstallOps` over the
   slot runtime (start/stop/suspend restart via vm2-slot's Engine driver, `materialize` /
   `write_kernel_config` / seed via vm2-slot, `image_outdated` = `slot_container_image_mismatch`,
   `runtime_admission` = `HostSubscription::with_runtime_admission(desired, install: true, ..)`,
   `authorize_install` = `HostSubscription::authorize_install` when `bind`,
   `release_stopped_binding` = `HostSubscription::release_stopped_binding`, watchdog = the S9
   watchdog holds, `kernel_health` = `health::rust_kernel_health(.., 3000 ms)`).
5. **Resume**: vm2-slotjobs' `KernelInstallResumePort::resume` →
   `lifecycle.resume_pending_kernel_installs(..)` decides; for every `Resume { operation_id }`
   call `Installer::install(ops, InstallReq { targets: [{ id, kernel, expected_tag?,
   payload_tag?, update_existing? }], resume_id: Some(operation_id), .. })` (Node's
   `resumePendingKernelInstalls` re-enters `installKernelTargets`).
6. **Slot delete / traits reset**: `HostSubscription::teardown(vm, destroy_callback(engine, vm))`.

## Tests

`bash .cache/vm2-rust/tools/lbuild.sh <slot> <worktree> -- test -p vm2-kernelops`.
Goldens regenerate with `VM2_NODE_MODULES=<.cache/vm2-merge-201201/node_modules> bash
tests/golden/gen/run.sh [health install pull wrap dataplane subhost grant]` (synthetic data only;
the generator never reaches Docker, the release host, the Authority or PostgreSQL).
