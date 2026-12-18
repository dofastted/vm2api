//! `gemini_environment_owners`: tenant owner of a host-managed Gemini environment (no row = the
//! platform owns it). Port of the async paths of `src/lib/db/repos/gemini-owners-repo.mjs`. Node's
//! 1-second owner snapshot for the synchronous `getOwner` becomes the vm2d config snapshot fed by
//! [`GeminiOwnersRepo::owner_map`] and this table's invalidation.

use super::{Committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::loose::clean_str;
use std::collections::BTreeMap;

pub struct GeminiOwnersRepo {
    store: Store,
}

impl GeminiOwnersRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `getOwnerAsync(envId)`.
    pub async fn get_owner(&self, env_id: &str) -> Result<Option<String>> {
        let Some(id) = clean_str(Some(env_id)) else {
            return Ok(None);
        };
        let c = self.store.db().hot().await?;
        Ok(c
            .query_opt(
                "SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE env_id = $1",
                &[&id],
            )
            .await?
            .and_then(|r| clean_str(r.get::<_, Option<&str>>(1))))
    }

    /// `setOwnerAsync(envId, ownerUserId)`: empty owner deletes the row; an unchanged owner is a
    /// no-op write (no invalidation).
    pub async fn set_owner(
        &self,
        env_id: &str,
        owner_user_id: Option<&str>,
    ) -> Result<Committed<Option<String>>> {
        let Some(id) = clean_str(Some(env_id)) else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let owner = clean_str(owner_user_id);
        let c = self.store.db().write().await?;
        let n = match &owner {
            None => {
                c.execute("DELETE FROM gemini_environment_owners WHERE env_id = $1", &[&id])
                    .await?
            }
            Some(o) => {
                c.execute(
                    "INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at) VALUES ($1, $2, $3) \
                     ON CONFLICT(env_id) DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id \
                     WHERE gemini_environment_owners.owner_user_id <> EXCLUDED.owner_user_id",
                    &[&id, o, &self.store.now_iso()],
                )
                .await?
            }
        };
        Ok(committed_if(owner, n > 0, &["gemini_environment_owners"]))
    }

    /// `removeAsync(envId)`.
    pub async fn remove(&self, env_id: &str) -> Result<Committed<bool>> {
        let Some(id) = clean_str(Some(env_id)) else {
            return Ok(Committed::new(false, super::Invalidation::none()));
        };
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM gemini_environment_owners WHERE env_id = $1",
                &[&id],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["gemini_environment_owners"]))
    }

    /// `ownerMapAsync()`: env id → owner (rows with a blank owner skipped).
    pub async fn owner_map(&self) -> Result<BTreeMap<String, String>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners",
                &[],
            )
            .await?;
        let mut out = BTreeMap::new();
        for r in &rows {
            let env: String = r.get(0);
            if let Some(o) = clean_str(r.get::<_, Option<&str>>(1)) {
                if !env.is_empty() {
                    out.insert(env, o);
                }
            }
        }
        Ok(out)
    }

    /// `listEnvIdsByOwnerAsync(ownerUserId)` (table order, like Node).
    pub async fn list_env_ids_by_owner(&self, owner_user_id: &str) -> Result<Vec<String>> {
        let Some(owner) = clean_str(Some(owner_user_id)) else {
            return Ok(Vec::new());
        };
        let c = self.store.db().hot().await?;
        Ok(c
            .query(
                "SELECT env_id, owner_user_id, created_at FROM gemini_environment_owners WHERE owner_user_id = $1",
                &[&owner],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }
}
