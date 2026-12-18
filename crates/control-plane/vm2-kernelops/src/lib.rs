//! vm2d slot-side kernel execution (plan S6c): the production implementations behind the P8
//! kernel / CRAG routes.
//!
//! | Node (2.0.148.2, `src/lib`) | here |
//! |---|---|
//! | `transport/go-worker-client.mjs` `workerHealth`, `transport/rust-kernel-client.mjs` `rustKernelHealth` / `rustKernelReachable` | [`health`] |
//! | `vm/crag-runtime-inventory.mjs` probe (kernel side) | [`kernel_health::SlotKernelHealth`] (vm2-panel `KernelHealth`) |
//! | `vm/kernel-install.mjs` `installKernelTargets` + cancel registry | [`install`] |
//! | `admin/kernel-catalog.mjs` `pullKernelRelease`, `admin/release-kernel.mjs` downloads | [`release`] |
//! | `vm/wrap-cli-runtime.mjs` wrap sample + binary writers | [`wrap`] |
//! | `admin/panel-routes.mjs` `POST /dataplane` | [`dataplane`] |
//! | the P8 `KernelInstaller` | [`installer::SlotKernelInstaller`] |
//! | `createCragSubscription` wiring, `subscriptionTargetChecks` | [`subhost`] |
//! | `projectRemoteGrant` | [`remote_grant`] |
//! | `publishClusterSubscription` (files + session) | [`cluster_publish`] |
//! | `teardownSlot` destroy callback | [`teardown`] |
//!
//! vm2d wiring: `README.md`. Deliberate departures from Node: `DIFFERENCES.md`.

pub mod cluster_publish;
pub mod dataplane;
pub mod health;
pub mod install;
pub mod installer;
pub mod kernel_health;
pub mod release;
pub mod remote_grant;
pub mod subhost;
pub mod teardown;
pub mod wrap;
