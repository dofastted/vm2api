use super::GatewayCache;
use std::time::Duration;

#[derive(Clone, Copy)]
pub enum TurnLeaseOp {
    Claim,
    Renew,
    Release,
}

impl GatewayCache {
    pub async fn gemini_turn_lease(
        &self,
        operation: TurnLeaseOp,
        digests: &[String],
        owner: &str,
        ttl: Duration,
    ) -> Option<bool> {
        if digests.is_empty() || owner.is_empty() || ttl.is_zero() {
            return None;
        }
        let mut connection = self.state_redis_connection()?;
        static SCRIPT: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
            redis::Script::new(
                r#"
                local op, owner, ttl = ARGV[1], ARGV[2], ARGV[3]
                if op == 'release' then
                    for _, key in ipairs(KEYS) do
                        if redis.call('GET', key) == owner then redis.call('DEL', key) end
                    end
                    return 1
                end
                for _, key in ipairs(KEYS) do
                    local current = redis.call('GET', key)
                    if (op == 'claim' and current) or (op == 'renew' and current ~= owner) then return 0 end
                end
                for _, key in ipairs(KEYS) do redis.call('SET', key, owner, 'PX', ttl) end
                return 1
                "#,
            )
        });
        let mut invocation = SCRIPT.prepare_invoke();
        for digest in digests {
            invocation.key(self.redis_key(&format!("lock:{{gemini-turn}}:{digest}")));
        }
        let action = match operation {
            TurnLeaseOp::Claim => "claim",
            TurnLeaseOp::Renew => "renew",
            TurnLeaseOp::Release => "release",
        };
        invocation
            .arg(action)
            .arg(owner)
            .arg(ttl.as_millis() as u64);
        self.state_redis_op(invocation.invoke_async(&mut connection))
            .await
    }
}
