//! Package P8 (CRAG / 内核) service ports.
//!
//! The P8 handlers (`handlers::{crag, kernels}`) call through these; vm2d wires the production
//! implementations (vm2-crag's `HostSubscription` / `ShopService` / `FsLicense`, the vm2-slot
//! lifecycle for kernel install / switch / official CC). `None` in
//! [`crate::state::PanelInner::p8`] means the panel runs without them (framework tests): the P8
//! routes then answer 503 `crag_unconfigured`.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use vm2_crag::routes::SubscriptionOps;
use vm2_crag::shop::ShopService;

pub mod wiring;

/// Slot records as the CRAG / kernel routes read them (`getVm(projectRoot, id)`, `listVms`).
pub trait SlotRecords: Send + Sync {
    /// `getVm(cfg.paths.project, id)` (`None` for an unknown or invalid id).
    fn get(&self, id: &str) -> Option<Value>;
    /// `listVms(projectRoot)` summaries in file order (the `kernel_installation` field included).
    fn list(&self) -> Vec<Value>;
    /// `isNativeNodeVm(vm)` (a macOS native cluster node).
    fn is_native_node(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
}

/// No slots.
pub struct NoSlotRecords;

impl SlotRecords for NoSlotRecords {
    fn get(&self, _id: &str) -> Option<Value> {
        None
    }
    fn list(&self) -> Vec<Value> {
        Vec::new()
    }
}

/// The per-slot CRAG license operations of `GET/POST /vms/:id/crag-license`
/// (`getCragLicense` / `activateCragLicense` / `resolveCragVoucherKind` /
/// `redeemCragDeviceVoucher` / `activateVoucher` / `distributeCragUniversalGrant`).
#[async_trait]
pub trait SlotLicenses: Send + Sync {
    /// `getCragLicense(projectRoot, vm, { initialize, preferInstalled })` → the public object.
    fn get(&self, vm: &Value, initialize: bool, prefer_installed: bool) -> Value;
    /// `activateCragLicense(projectRoot, vm, code)` → `{ license, machine_code, ... }`.
    fn activate(&self, vm: &Value, code: &str) -> Result<Value, LicenseFailure>;
    /// `resolveCragVoucherKind(projectRoot, vm, voucher)` → `device` | `host`.
    async fn voucher_kind(&self, vm: &Value, voucher: &str) -> Result<String, LicenseFailure>;
    /// `cragSubscription.activateVoucher(vm.id, voucher)`.
    async fn activate_host_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, LicenseFailure>;
    /// `redeemCragDeviceVoucher(projectRoot, vm, voucher, { getTarget })`.
    async fn redeem_device_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, LicenseFailure>;
    /// `distributeCragUniversalGrant(projectRoot)`.
    async fn distribute_universal(&self);
}

/// A thrown license failure: `CragLicenseError` (typed, carries its message) or any other coded
/// error (`status` + `code`), or an untyped one.
#[derive(Clone, Debug, PartialEq)]
pub struct LicenseFailure {
    pub code: String,
    pub status: Option<u16>,
    pub message: String,
    /// `error instanceof CragLicenseError`.
    pub license_error: bool,
}

/// Everything the P8 routes need.
#[derive(Clone)]
pub struct P8Deps {
    pub slots: Arc<dyn SlotRecords>,
    /// `ctx.cragSubscription` (`/crag-subscription*`, `/vms/:id/crag-license/bind`).
    pub subscription: Option<Arc<dyn SubscriptionOps>>,
    /// `createCragShopHandler` (`/crag-shop/*`, `/crag-shop/device/*`).
    pub shop: Option<Arc<ShopService>>,
    /// `createGeminiCragShopHandler` (`/gemini/crag-shop/*`).
    pub gemini_shop: Option<Arc<ShopService>>,
    /// Per-slot license operations (`/vms/:id/crag-license`).
    pub licenses: Option<Arc<dyn SlotLicenses>>,
    /// Kernel catalogue / install / switch / wrap-cli / official CC (`handlers::kernels`).
    pub kernels: Option<Arc<crate::handlers::kernels::KernelDeps>>,
}

impl P8Deps {
    pub fn new(slots: Arc<dyn SlotRecords>) -> Self {
        Self {
            slots,
            subscription: None,
            shop: None,
            gemini_shop: None,
            licenses: None,
            kernels: None,
        }
    }
}

/// The panel was built without the CRAG services.
pub fn unconfigured() -> axum::response::Response {
    crate::response::json(
        http::StatusCode::SERVICE_UNAVAILABLE,
        &crate::response::fail_body("crag_unconfigured", "CRAG services are not configured"),
    )
}
