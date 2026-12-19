-- Rows written before role tracking used last_seen_ms as the idle window start.
ALTER TABLE scheduler_sticky_bindings
    ADD COLUMN IF NOT EXISTS is_primary BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS idle_since_ms BIGINT,
    ADD COLUMN IF NOT EXISTS api_key_id TEXT NOT NULL DEFAULT '';
