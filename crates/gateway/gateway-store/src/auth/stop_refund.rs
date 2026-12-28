use super::{GatewayAuthStore, StoreError};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

/// PG ends the statement this much earlier than the caller stops waiting for it.
const REPLY_MARGIN: Duration = Duration::from_millis(200);

impl GatewayAuthStore {
    /// Gives back the units of this process's requests which have no bill. Only for a gateway
    /// about to exit: a request it still runs is refunded too and can no longer be charged.
    /// Holds with a bill, and those reported for review, stay.
    ///
    /// Ends after `within`. An error leaves open whether the units came back. Never cancel this
    /// from outside: that returns a busy connection to the pool.
    pub async fn refund_unbilled_holds(&self, within: Duration) -> Result<u64, StoreError> {
        let error = |e: &dyn std::fmt::Display| StoreError::Database(format!("stop refund: {e}"));
        let deadline = Instant::now() + within;
        // `report_unresolved` adds an operation to `for_review` before it leaves
        // `pending_overlay`. Reading in the other order could miss it in both.
        let mut keep: Vec<String> = Vec::new();
        for ops in self.pending_overlay.iter() {
            keep.extend(ops.keys().cloned());
        }
        keep.extend(self.settlements.for_review.lock().iter().cloned());
        let mut db = timeout_at(deadline, self.db.pool().get())
            .await
            .map_err(|_| error(&"no connection in time"))?
            .map_err(|e| error(&e))?;
        let limit = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(REPLY_MARGIN)
            .as_millis();
        // Zero would switch the limit off.
        if limit == 0 {
            return Err(error(&"no time left"));
        }
        let limit = format!("SET LOCAL statement_timeout={limit}");
        let refund = async {
            let tx = db.transaction().await?;
            tx.batch_execute(&limit).await?;
            let refunded = tx
                .execute(
                    "DELETE FROM request_quota_holds
                     WHERE owner_id=$1 AND terminal_delta IS NULL AND op_id <> ALL($2::text[])",
                    &[&self.instance_id, &keep],
                )
                .await?;
            tx.commit().await?;
            Ok::<_, tokio_postgres::Error>(refunded)
        };
        let failed = match timeout_at(deadline, refund).await {
            Ok(Ok(refunded)) => return Ok(refunded),
            Ok(Err(e)) => error(&e),
            Err(_) => error(&"timed out"),
        };
        // It may still be busy, and the pool would hand it to the next caller.
        drop(deadpool_postgres::Object::take(db));
        Err(failed)
    }
}
