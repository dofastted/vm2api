-- Reserve an egress proxy for the account whose slot was retired while bound to it
-- (2.0.214-slot-lifecycle: proxies-repo.mjs / proxy-pool.mjs).
ALTER TABLE proxies ADD COLUMN IF NOT EXISTS retired_for TEXT;
