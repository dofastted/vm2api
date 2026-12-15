-- 032_prompt_mask_controls - Persist pool-level, pool-member-level, and per-VM prompt
-- response masking & billing deduction controls (additive DDL only).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS prompt_mask_mode TEXT NOT NULL DEFAULT 'inherit';

ALTER TABLE scheduler_pool_members
  ADD COLUMN IF NOT EXISTS prompt_mask_override TEXT;

ALTER TABLE vms
  ADD COLUMN IF NOT EXISTS prompt_mask_override TEXT;
