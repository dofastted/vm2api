-- 068_pool_zero_inject_thinking_signature - Persist per-pool thinking-signature
-- replacement override (`inherit` | `on` | `off`) for `zero_inject` pools (additive DDL only).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS thinking_signature_replace_mode TEXT NOT NULL DEFAULT 'inherit';
