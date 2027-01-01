-- 074_pool_service_tier_policy - Persist per-pool OpenAI/Codex inference speed policy
-- (`follow_client` | `force_fast` | `force_standard`) on scheduler_pools (additive DDL only).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS service_tier_policy TEXT NOT NULL DEFAULT 'follow_client'
  CHECK (service_tier_policy IN ('follow_client', 'force_fast', 'force_standard'));
