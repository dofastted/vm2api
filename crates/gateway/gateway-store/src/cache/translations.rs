use super::GatewayCache;
use std::time::Duration;

const PREFIX: &str = "claude-translation:sent:";
/// Restarted by every read from Redis; a conversation idle for longer has no prompt cache to lose.
const TTL: Duration = Duration::from_secs(14 * 24 * 3600);

/// The text `claude-translation` sent in place of a prompt, in state Redis. The key is a digest.
/// A lost record only costs prompt cache, so a Redis that cannot answer reads as "no record".
impl GatewayCache {
    pub async fn sent_translations(&self, keys: &[String]) -> Vec<Option<String>> {
        let none = vec![None; keys.len()];
        let Some(mut connection) = self.state_redis_connection() else {
            return none;
        };
        if keys.is_empty() {
            return none;
        }
        let keys: Vec<String> = keys
            .iter()
            .map(|key| self.redis_key(&format!("{PREFIX}{key}")))
            .collect();
        let found: Option<Vec<Option<String>>> = self
            .state_redis_op(async {
                redis::cmd("MGET")
                    .arg(&keys)
                    .query_async(&mut connection)
                    .await
            })
            .await;
        let Some(found) = found.filter(|found| found.len() == keys.len()) else {
            return none;
        };
        let mut touch = redis::pipe();
        for (key, _) in keys.iter().zip(&found).filter(|(_, text)| text.is_some()) {
            touch
                .cmd("PEXPIRE")
                .arg(key)
                .arg(TTL.as_millis() as u64)
                .ignore();
        }
        if found.iter().any(Option::is_some) {
            let _: Option<()> = self
                .state_redis_op(async { touch.query_async(&mut connection).await })
                .await;
        }
        found
    }

    pub async fn put_sent_translations(&self, entries: &[(String, String)]) {
        let Some(mut connection) = self.state_redis_connection() else {
            return;
        };
        let mut pipe = redis::pipe();
        for (key, text) in entries {
            pipe.cmd("SET")
                .arg(self.redis_key(&format!("{PREFIX}{key}")))
                .arg(text)
                .arg("PX")
                .arg(TTL.as_millis() as u64)
                .ignore();
        }
        let _: Option<()> = self
            .state_redis_op(async { pipe.query_async(&mut connection).await })
            .await;
    }
}
