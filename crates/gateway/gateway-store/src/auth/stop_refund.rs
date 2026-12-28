use super::{GatewayAuthStore, StoreError};

impl GatewayAuthStore {
    /// Gives back the units of this process's requests which have no bill. Only for a gateway
    /// about to exit: a request it still runs is refunded too and can no longer be charged.
    /// Holds with a bill, and those reported for review, stay.
    pub async fn refund_unbilled_holds(&self) -> Result<u64, StoreError> {
        let mut keep: Vec<String> = self.settlements.for_review.lock().clone();
        for ops in self.pending_overlay.iter() {
            keep.extend(ops.keys().cloned());
        }
        let error = |e: &dyn std::fmt::Display| StoreError::Database(format!("stop refund: {e}"));
        let db = self.db.pool().get().await.map_err(|e| error(&e))?;
        db.execute(
            "DELETE FROM request_quota_holds
             WHERE owner_id=$1 AND terminal_delta IS NULL AND op_id <> ALL($2::text[])",
            &[&self.instance_id, &keep],
        )
        .await
        .map_err(|e| error(&e))
    }
}
