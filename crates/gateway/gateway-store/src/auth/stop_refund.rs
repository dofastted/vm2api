use super::{GatewayAuthStore, StoreError};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const REPLY_MARGIN: Duration = Duration::from_millis(200);

impl GatewayAuthStore {
    /// Never cancel externally: that returns a busy connection to the pool.
    pub async fn refund_unbilled_holds(&self, within: Duration) -> Result<u64, StoreError> {
        let error = |e: &dyn std::fmt::Display| StoreError::Database(format!("stop refund: {e}"));
        let deadline = Instant::now() + within;
        // Read `pending_overlay` before `for_review`; `report_unresolved` moves ops in the reverse order.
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
        // Zero disables `statement_timeout` in PG.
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
        crate::db::abandon(db);
        Err(failed)
    }
}
