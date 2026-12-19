ALTER TABLE scheduler_seat_bindings ADD COLUMN stand_in_node TEXT, ADD COLUMN held_until_ms BIGINT,
    ADD COLUMN raw_session_id TEXT, ADD COLUMN root_session_id TEXT;

-- Unscoped legacy rows are routing hints only. Prefer the new writer for duplicate hints.
CREATE VIEW scheduler_binding_hints AS
SELECT * FROM scheduler_seat_bindings
UNION ALL
SELECT old.*, TRUE, NULL::BIGINT, ''::TEXT, NULL::TEXT, NULL::BIGINT, NULL::TEXT, NULL::TEXT
FROM scheduler_sticky_bindings old
WHERE NOT EXISTS (
    SELECT 1 FROM scheduler_seat_bindings b
    WHERE (b.scope_kind, b.pool_id, b.model_family, b.identity_id, b.api_key_id) =
          (old.scope_kind, old.pool_id, old.model_family, old.identity_id, '')
);
