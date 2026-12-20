-- Keep the accepted grant even while the runtime row is absent. Older writers
-- can still insert (vm_id,last_deleted) and use their existing conflict target.
ALTER TABLE codex_slot_revision
    ADD COLUMN IF NOT EXISTS grant_version NUMERIC(20,0),
    ADD COLUMN IF NOT EXISTS grant_account TEXT;
