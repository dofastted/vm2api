use async_trait::async_trait;

pub use crate::lifecycle::LifecycleStore;

pub trait AdvisoryGuard: Send {}

#[async_trait]
pub trait OauthStore: Send + Sync {
    async fn try_refresh_advisory_lock(
        &self,
        slot_id: &str,
    ) -> Result<Option<Box<dyn AdvisoryGuard>>, String>;
}

pub struct NoStore;

struct NoGuard;
impl AdvisoryGuard for NoGuard {}

#[async_trait]
impl OauthStore for NoStore {
    async fn try_refresh_advisory_lock(
        &self,
        _slot_id: &str,
    ) -> Result<Option<Box<dyn AdvisoryGuard>>, String> {
        Ok(Some(Box::new(NoGuard)))
    }
}
