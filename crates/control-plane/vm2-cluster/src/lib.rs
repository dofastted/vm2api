//! vm2d cluster nodes (plan S10): remote machines that host slots, reached over one long-lived
//! SSH connection per node. macOS native nodes are dropped (user decision 12-10).
//!
//! | Node (2.0.148.2, `src/lib/cluster`) | here |
//! |---|---|
//! | `ssh-link.mjs` (connectSsh, SshLink, execCollect, bridges), `ssh-auth.mjs` | [`ssh`] (russh, pinned host keys, SFTP v3 client) |
//! | `remote-fs.mjs` | [`remote_fs`] |
//! | `docker-remote.mjs` `sshDocker` | [`docker_ssh`] (vm2-slot's Engine client over streamlocal) |
//! | `socket-relay.mjs` | [`relay`] |
//! | `direct-link.mjs` (KSG1 dial / ping, link input) | [`direct`] |
//! | `node-egress-socks.mjs` | [`egress_socks`] |
//! | `cluster-manager.mjs` | [`manager`] (+ [`jobs`] for its two loops) |
//! | `node-edit.mjs` readNodeHost, `node-host.mjs` | [`node_host`] |
//! | `auto-placement.mjs`, `placement.mjs` parseMemoryBytes | [`placement`] |
//! | `placement.mjs` preflightNode | [`preflight`] |
//! | `remote-slot.mjs` stop / destroy / egress release | [`remote_slot`] |
//! | `slot-migration.mjs` | [`migration`] |
//! | `slot-migration-remote.mjs`, `slot-transfer.py` | [`migration_remote`], [`node_migration`] |
//! | `crag-subscription-files.mjs` | [`crag_publish`] |
//! | `db/repos/cluster-nodes-repo.mjs` (seam) | [`repo`], [`store_repo`] |
//! | `direct-link.mjs` ensureNodeGate / removeNodeGate (S10b) | [`gate`] |
//! | `slot-image.mjs`, `tar.mjs` (S10b) | [`slot_image`] |
//! | `placement.mjs` image jobs / warm / prune, `docker-remote.mjs` build / pull (S10b) | [`node_images`], [`docker_stream`] |
//! | `remote-slot.mjs` container bodies, exit helper, IPAM, applyRuntime (S10b) | [`node_spec`] |
//! | `remote-slot.mjs` startRemoteSlot / reloadRemoteSlot / ensureRemoteEgress (S10b) | [`node_boot`] |
//! | `remote-slot-files.mjs`, `slot-computer-files.mjs` (S10b) | [`node_files`] |
//! | `node-edit.mjs` + manager edit (S10b) | [`node_edit`], [`manager`] |
//! | `slot-host.mjs` nodeHost (S10b) | [`node_runtime`] (vm2-slot `SlotRuntime` for node slots) |
//! | `rust-kernel-supervisor.mjs` NODE_CLAUDE_SETUP_PY (S10b) | [`node_setup`] |
//! | `docker-remote.mjs` buildCreateSpec / createAndStartContainer / containerAction / removeContainer / containerLogs / dockerInfo (C1x) | [`node_containers`] |
//! | `local-status.mjs`, `cluster-manager.mjs` localStatus (C1x) | [`local_status`] |
//!
//! ## Wiring (vm2d / panel package P7)
//!
//! - Build `ClusterManager::new(Arc::new(StoreRepo::new(store)), ManagerConfig { socket_dir:
//!   VM2API_CLUSTER_SOCKET_DIR or <data>/cluster, public_ip }, hooks)` where `hooks.vms_on_node`
//!   lists slot ids with that `node_id`; `start()` then `restore_slot_relays()` at activation;
//!   `jobs::register(runner, mgr)`; `stop(unlink)` on shutdown / handover.
//! - vm2-slot lifecycle: `Deps.cluster = Some(Arc::new(node_migration::ManagerClusterPort(mgr)))`
//!   (recover's node_link / relay steps, `DELETE ?force=1` of node slots).
//! - `/api/panel/cluster/*` (cluster-routes.mjs, P7): list → `repo.list` + `manager.view`; probe →
//!   `probe`; add → `add` (StoreRepo.created_by per request); remove; reconnect;
//!   `start_docker_install` / `install_job`; direct link set / clear; preflight →
//!   `preflight::preflight_node`; never answer 401 (Node maps auth failure to 422).
//! - `/api/panel/vms/:id/migration` (P6/P7): `migration::start_slot_migration` with
//!   `NodeMigrationOps { mgr, boot: <BootPort over vm2-slot power_on / diagnose>, poll_scale: 1.0 }`
//!   run on the slot's serial executor; `Migrations::job_view` for GET.
//! - CRAG (P8): `SubscriptionHost::publish_cluster_binding` → `crag_publish::Publications::publish`
//!   with the files from vm2-crag `FsLicense::read_subscription_files`.
//! - Node slot egress: `egress_socks::NodeEgressSocks::start` once, `url(node_id)` for the
//!   control plane's own requests on behalf of a node-local-egress slot.
//!
//! ## Wiring added by S10b
//!
//! - Slot runtime: vm2d's `Deps.runtime` = `node_runtime::NodeSlotRuntime::new(mgr, env, images,
//!   records, local_runtime)`; it serves records with `node_id` and delegates the rest to the
//!   local runtime. `env` implements `node_boot::NodeBootEnv` (routing, `write_worker_files` via
//!   vm2-slot `kernel_config::write_worker_files` with `node_boot::node_host_shape()`, the slot
//!   payload / CRAG package from S6b's packaging, `subscription_files` from vm2-crag, KVM CRAG
//!   license from vm2-crag); `images` = `node_boot::JobsImageSource(jobs)`; `records` persists
//!   `runtime` like `persistVmRuntime`. Wrap boot / reload in vm2-crag's runtime admission.
//! - Migration: `NodeMigrationOps { boot: Arc::new(node_runtime::LifecycleBootPort { .. }) }`
//!   (boots through `SlotLifecycle::power_on_with(.., Some(pinned_image_id))`).
//! - Images: one `node_images::SlotImageJobs::new(payload_source, ManagerImageHost(mgr), env)`;
//!   panel routes (P7): `POST /cluster/nodes/:id/slot-image` → `jobs.start(id, kernel,
//!   image_runtime_kind(runtime_type))` → `ImageJob::to_json`; `GET …/slot-image?kernel=` →
//!   `jobs.job(..)`; node edit's busy check → `jobs.build_running(id)`. On a node link turning
//!   `ready` (`ManagerHooks::link_state`) spawn `Warmer::warm(&ManagerWarmHost { .. }, id,
//!   &catalog_kernels())`.
//! - Direct gateway: `mgr.set_gate_bin(path)` (`KIN_CLUSTER_GATE_BIN` / `<project>/bin` /
//!   `<project>/image-bin`); `ManagerHooks::handover_overlap` = `isOverlap()`; at
//!   `markExclusive` call `mgr.run_deferred_gates()`; after a deploy `mgr.refresh_gates(&[])`.
//! - Node edit (P7): `PATCH /cluster/nodes/:id` → `mgr.update(id, body)`; `POST
//!   …/probe-update` → `mgr.probe_update(id, body)`; `ManagerHooks::vm_records_on_node` and
//!   `assert_node_editable` (in-flight requests, slot locks, `jobs.build_running`).
//! - Blue/green standby: `mgr.prewarm_links()` before activation, `mgr.prewarm_ready(20 s,
//!   200 ms)` for the `standby-warm` log; `start()` adopts the pre-dialled links.
//! - cli-node guard (vm2-slotjobs `SlotShell::baked_kernel_setup`) →
//!   `node_setup::guard_setup_cmd(vm, env)`; the supervisor hop reconcile →
//!   `node_setup::supervisor_setup_argv` + `SetupMemo`.
//!
//! ## Wiring added by C1x
//!
//! - vm2-panel `handlers::cluster_manager::ManagerApi { mgr, images, local, facts, migrations, .. }`:
//!   `images` = the process's one `SlotImageJobs` (the S10b one above); `local` =
//!   `local_status::LocalStatus::new(mgr, Arc::new(SystemLocalHost { listen_host: cfg.host,
//!   listen_port: cfg.port, container_name: VM2API_CONTAINER_NAME, data_dir: KIN_DATA_DIR or cwd,
//!   kvm: <vm2-slot's local KVM probe → { ok, accel, error }> }))`.
//! - `ManagerHooks::assert_node_editable(id)` → `node_edit::assert_node_editable(<requests in
//!   flight on the node's slots or a stale scheduler snapshot, or a slot lock held>,
//!   images.build_running(id))`; `vm_records_on_node` returns the slot records with that `node_id`.
//! - Container panel routes and docker info go through `node_containers` on `manager.docker(id)`.
//!
//! Deliberate departures from Node are listed in `DIFFERENCES.md`.

pub mod crag_publish;
pub mod direct;
pub mod docker_ssh;
pub mod docker_stream;
pub mod egress_socks;
pub mod error;
pub mod gate;
pub mod jobs;
pub mod js;
pub mod local_status;
pub mod machines;
pub mod manager;
pub mod migration;
pub mod migration_remote;
pub mod node_boot;
pub mod node_containers;
pub mod node_edit;
pub mod node_files;
pub mod node_host;
pub mod node_images;
pub mod node_migration;
pub mod node_runtime;
pub mod node_setup;
pub mod node_spec;
pub mod placement;
pub mod preflight;
pub mod relay;
pub mod remote_fs;
pub mod remote_slot;
pub mod repo;
pub mod slot_image;
pub mod ssh;
pub mod store_repo;

pub use error::{ClusterError, ClusterResult, SshError};
