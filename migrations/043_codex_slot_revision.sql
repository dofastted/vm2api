-- A credential replacement deletes the runtime row. Keep its commit order
-- separately so a delayed snapshot cannot outrank a recreated slot.
CREATE TABLE IF NOT EXISTS codex_slot_revision (
    vm_id TEXT PRIMARY KEY,
    last_deleted BIGINT NOT NULL CHECK (last_deleted >= 0)
);
