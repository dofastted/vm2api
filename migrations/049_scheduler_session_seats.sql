-- The previous leader and rollback binary still use migration 008's four-column key.
CREATE TABLE scheduler_seat_bindings (
    LIKE scheduler_sticky_bindings INCLUDING DEFAULTS,
    is_primary BOOLEAN NOT NULL DEFAULT TRUE,
    idle_since_ms BIGINT,
    api_key_id TEXT NOT NULL DEFAULT ''
);
