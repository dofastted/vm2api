//! vm2d CRAG (plan.md S8): per-slot CRAG licenses, the host subscription (Authority protocol,
//! host identity, H2 seat roster), the CRAG runtime inventory, the native Claude store updater
//! and the CRAG shop (orders, supplier, receipts, polling jobs).
//!
//! Node sources (read-only reference, `.cache/vm2-merge-2148/src/lib`):
//! - `vm/crag-license.mjs`, `vm/kvm-crag-license.mjs` → [`license`], [`kvm`]
//! - `vm/crag-subscription.mjs`, `vm/kvm-crag-subscription.mjs` → [`subscription`], [`kvm`],
//!   [`authority`], [`host_id`]
//! - `vm/crag-runtime-inventory.mjs` → [`inventory`]
//! - `vm/claude-store-updater.mjs` → [`store_updater`]
//! - `admin/crag-shop*.mjs`, `admin/crag-subscription-routes.mjs` → [`shop`], [`routes`]
//!
//! - P8 additions: [`package`] (CRAG v2 package trust), [`kernel_catalog`]
//!   (`describeKernelCatalog`, release pins), [`release_kernel`] (release-host listing and asset
//!   rules). The panel wiring (vm2-panel `p8::wiring`) assembles these for vm2d.
//!
//! Deliberate departures from Node are listed in DIFFERENCES.md.
//!
//! ## Wiring (panel package P8 / integration)
//!
//! - Build one [`license::slot::FsLicense`] (with [`package::FsPackageTrust`], the port of
//!   `verifyCragV2Tree` / `trust()`) and one [`subscription::HostSubscription`]
//!   (`SubscriptionHost` = slot registry + [`kvm::KvmProjection`] + [`inventory::RuntimeInventory`]
//!   + cluster publisher). `HostSubscription::recover(false)` once at startup (server.mjs).
//! - Slot start: wrap the start in `with_runtime_admission`; inference: `admit_inference` before a
//!   CRAG hop, `resync_slot_binding` on `license_invalid`.
//! - Slot delete / traits reset: call `HostSubscription::teardown(vm, destroy)` where `destroy`
//!   reports `teardown_confirmed` only on an Engine-API 404 (vm2-slot `Destroy`). Keep-mode reset
//!   passes no subscription.
//! - `/api/panel/crag-subscription*` and `/api/panel/vms/:id/crag-license/bind`:
//!   [`routes::crag_subscription_route`] + [`routes::handle_crag_subscription`].
//! - `/api/panel/crag-shop/*`, `/api/panel/crag-shop/device/*`, `/api/panel/gemini/crag-shop/*`:
//!   [`shop::view::crag_shop_route`] / [`shop::view::gemini_crag_shop_route`] +
//!   [`shop::ShopService::handle`] (one service per shop, [`shop::ShopConfig::crag`] /
//!   [`shop::ShopConfig::gemini`]). The response carries `Cache-Control`, `ETag`,
//!   `X-Snapshot-Cache`, `Set-Cookie`; the panel adds CORS headers (304 included).
//! - Jobs: [`shop::jobs::register`] (activation 2 s, credit sync 3 s, expiry 60 s, catalog warm
//!   5 min), [`shop::jobs::register_subscription_refresh`] and
//!   [`shop::jobs::register_seat_settlement`] (15 s), all leader-only.

pub mod artifacts;
pub mod authority;
pub mod env;
pub mod error;
pub mod fetch;
pub mod fsx;
pub mod host_id;
pub mod inventory;
pub mod js;
pub mod kernel_catalog;
pub mod kvm;
pub mod license;
pub mod package;
pub mod release_kernel;
pub mod routes;
pub mod shared_store;
pub mod shop;
pub mod store_updater;
pub mod subscription;

pub use error::{CragError, CragResult};
