use super::GatewayCache;
use std::time::Duration;

const PREFIX: &str = "codex:file:";

/// Codex `file_id` ownership in state Redis. The TTL is the whole lifecycle: records are
/// short-lived and a lost one only costs the client a re-upload, so nothing is kept in PG.
/// Every method returns `None` when Redis cannot answer; callers must reject, not guess.
impl GatewayCache {
    pub async fn codex_file_put(&self, file_id: &str, value: &str, ttl: Duration) -> Option<()> {
        let mut connection = self.state_redis_connection()?;
        let key = self.redis_key(&format!("{PREFIX}{file_id}"));
        self.state_redis_op(async {
            redis::cmd("SET")
                .arg(key)
                .arg(value)
                .arg("PX")
                .arg(ttl.as_millis() as u64)
                .query_async(&mut connection)
                .await
        })
        .await
    }

    pub async fn codex_file_get(&self, file_id: &str) -> Option<Option<String>> {
        let mut connection = self.state_redis_connection()?;
        let key = self.redis_key(&format!("{PREFIX}{file_id}"));
        self.state_redis_op(async {
            redis::cmd("GET")
                .arg(key)
                .query_async(&mut connection)
                .await
        })
        .await
    }

    /// Restart the TTL. `Some(false)` means the record expired in the meantime.
    pub async fn codex_file_touch(&self, file_id: &str, ttl: Duration) -> Option<bool> {
        let mut connection = self.state_redis_connection()?;
        let key = self.redis_key(&format!("{PREFIX}{file_id}"));
        self.state_redis_op(async {
            redis::cmd("PEXPIRE")
                .arg(key)
                .arg(ttl.as_millis() as u64)
                .query_async(&mut connection)
                .await
        })
        .await
    }
}
