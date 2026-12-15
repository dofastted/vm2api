-- 035_credential_lifecycle_last_health.sql
-- Persist active credential health reason and detail on `credential_lifecycles`
-- so live unavailability reasons survive restarts and blue-green handovers.

ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS last_reason TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS last_detail TEXT;
