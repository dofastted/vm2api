-- 031_proxies_retired_for - A proxy whose slot was retired stays reserved for that account
-- (JSON: provider, email, account_uuid, slot_id, at). Add-only: an older build ignores it.

ALTER TABLE proxies
  ADD COLUMN IF NOT EXISTS retired_for TEXT;
