use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use vm2_crag::routes::SubscriptionOps;
use vm2_crag::shop::ShopService;

pub mod wiring;

pub trait SlotRecords: Send + Sync {
    fn get(&self, id: &str) -> Option<Value>;
    fn list(&self) -> Vec<Value>;
    fn is_native_node(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
}

pub struct NoSlotRecords;

impl SlotRecords for NoSlotRecords {
    fn get(&self, _id: &str) -> Option<Value> {
        None
    }
    fn list(&self) -> Vec<Value> {
        Vec::new()
    }
}

#[async_trait]
pub trait SlotLicenses: Send + Sync {
    fn get(&self, vm: &Value, initialize: bool, prefer_installed: bool) -> Value;
    fn activate(&self, vm: &Value, code: &str) -> Result<Value, LicenseFailure>;
    async fn voucher_kind(&self, vm: &Value, voucher: &str) -> Result<String, LicenseFailure>;
    async fn activate_host_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, LicenseFailure>;
    async fn redeem_device_voucher(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<Value, LicenseFailure>;
    async fn distribute_universal(&self);
}

#[derive(Clone, Debug, PartialEq)]
pub struct LicenseFailure {
    pub code: String,
    pub status: Option<u16>,
    pub message: String,
    pub license_error: bool,
}

#[derive(Clone)]
pub struct P8Deps {
    pub slots: Arc<dyn SlotRecords>,
    pub subscription: Option<Arc<dyn SubscriptionOps>>,
    pub shop: Option<Arc<ShopService>>,
    pub gemini_shop: Option<Arc<ShopService>>,
    pub licenses: Option<Arc<dyn SlotLicenses>>,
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

pub fn unconfigured() -> axum::response::Response {
    crate::response::json(
        http::StatusCode::SERVICE_UNAVAILABLE,
        &crate::response::fail_body("crag_unconfigured", "CRAG services are not configured"),
    )
}
