-- 069_credential_lifecycle_billed_requests.sql
-- Persist slot/account billed-request counts (including settled free/0-cost requests)
-- and lifecycle billing boundaries so permanent slot/account history survives log pruning.

ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS billed_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS unbilled_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS image_billed_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS first_billed_at TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS last_billed_at TEXT;
