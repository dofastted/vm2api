//! Database side of the OAuth package, as traits. vm2-store implements them once it is merged; until then
//! vm2d wires [`NoStore`] (Node has no PG lock here either).

use async_trait::async_trait;

pub use crate::lifecycle::LifecycleStore;

/// A held advisory lock; dropping it releases the lock (`pg_advisory_unlock`).
pub trait AdvisoryGuard: Send {}

/// PG writes and locks the OAuth package needs.
#[async_trait]
pub trait OauthStore: Send + Sync {
    /// `pg_try_advisory_lock(hashtext('vm2api:oauth_refresh:' || slot_id))` for the duration of one refresh
    /// (architecture.md §4.3 layer 4). `Ok(None)` = another vm2d holds it: do not refresh now.
    async fn try_refresh_advisory_lock(
        &self,
        slot_id: &str,
    ) -> Result<Option<Box<dyn AdvisoryGuard>>, String>;
}

/// No database (tests, early bring-up): the lock is always granted.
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

/// The advisory lock key text (hashed by PG's `hashtext`).
pub fn refresh_lock_name(slot_id: &str) -> String {
    format!("vm2api:oauth_refresh:{slot_id}")
}
