-- 031_scheduler_pool_allowed_models - Persist optional pool-level model allowlist / tier tokens
-- (empty '[]' = unrestricted; supports '@anthropic:new', '@anthropic:legacy', and explicit model IDs).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS allowed_models_json TEXT NOT NULL DEFAULT '[]';
