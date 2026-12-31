use super::GatewayCache;
use std::time::Duration;

#[derive(Clone, Copy)]
pub enum TurnLeaseOp {
    Claim,
    Renew,
    Release,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnLeaseClaim {
    Acquired,
    Busy {
        /// True when at least one conflicting key is held in unconfirmed-cancel quarantine
        /// rather than by an active in-flight turn.
        quarantined: bool,
        /// Remaining TTL in milliseconds for quarantined keys (`None` for active turns).
        remaining_ms: Option<u64>,
    },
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

    /// Atomically claim all turn lease keys or report whether a conflict is an active turn
    /// versus an unconfirmed-cancel quarantine along with its remaining quarantine TTL.
    pub async fn gemini_turn_claim_lease(
        &self,
        digests: &[String],
        owner: &str,
        ttl: Duration,
    ) -> Option<TurnLeaseClaim> {
        if digests.is_empty() || owner.is_empty() || ttl.is_zero() {
            return None;
        }
        let mut connection = self.state_redis_connection()?;
        static CLAIM_SCRIPT: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
            redis::Script::new(
                r#"
                local owner, ttl = ARGV[1], ARGV[2]
                local busy = 0
                local quarantined = 0
                local max_quarantined_pttl = 0
                for _, key in ipairs(KEYS) do
                    local current = redis.call('GET', key)
                    if current then
                        busy = 1
                        if string.sub(current, 1, 12) == 'quarantined:' then
                            quarantined = 1
                            local pttl = redis.call('PTTL', key)
                            if pttl > max_quarantined_pttl then
                                max_quarantined_pttl = pttl
                            end
                        end
                    end
                end
                if busy == 1 then
                    return {0, quarantined, max_quarantined_pttl}
                end
                for _, key in ipairs(KEYS) do
                    redis.call('SET', key, owner, 'PX', ttl)
                end
                return {1, 0, 0}
                "#,
            )
        });
        let mut invocation = CLAIM_SCRIPT.prepare_invoke();
        for digest in digests {
            invocation.key(self.redis_key(&format!("lock:{{gemini-turn}}:{digest}")));
        }
        invocation.arg(owner).arg(ttl.as_millis() as u64);
        let (acquired, quarantined, remaining_ms): (i64, i64, i64) = self
            .state_redis_op(invocation.invoke_async(&mut connection))
            .await?;
        if acquired == 1 {
            Some(TurnLeaseClaim::Acquired)
        } else {
            let quarantined = quarantined == 1;
            let remaining_ms = (quarantined && remaining_ms > 0).then_some(remaining_ms as u64);
            Some(TurnLeaseClaim::Busy {
                quarantined,
                remaining_ms,
            })
        }
    }

    /// Mark keys still owned by `owner` as unconfirmed-cancel quarantine while preserving
    /// their exact remaining `PTTL`. Returns the maximum remaining `PTTL` in milliseconds.
    pub async fn gemini_turn_quarantine_lease(
        &self,
        digests: &[String],
        owner: &str,
    ) -> Option<u64> {
        if digests.is_empty() || owner.is_empty() {
            return None;
        }
        let mut connection = self.state_redis_connection()?;
        static QUARANTINE_SCRIPT: std::sync::LazyLock<redis::Script> =
            std::sync::LazyLock::new(|| {
                redis::Script::new(
                    r#"
                    local owner = ARGV[1]
                    local max_pttl = 0
                    for _, key in ipairs(KEYS) do
                        if redis.call('GET', key) == owner then
                            local pttl = redis.call('PTTL', key)
                            if pttl > 0 then
                                redis.call('SET', key, 'quarantined:' .. owner, 'PX', pttl)
                                if pttl > max_pttl then
                                    max_pttl = pttl
                                end
                            end
                        end
                    end
                    return max_pttl
                    "#,
                )
            });
        let mut invocation = QUARANTINE_SCRIPT.prepare_invoke();
        for digest in digests {
            invocation.key(self.redis_key(&format!("lock:{{gemini-turn}}:{digest}")));
        }
        invocation.arg(owner);
        let max_pttl: i64 = self
            .state_redis_op(invocation.invoke_async(&mut connection))
            .await?;
        Some(max_pttl.max(0) as u64)
    }
}
