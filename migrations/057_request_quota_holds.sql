-- Each row is one unresolved ordinary inference. A slow stream, an expired
-- Redis key or a dead gateway is not proof that upstream did no work.
CREATE TABLE request_quota_holds (
    op_id TEXT PRIMARY KEY CHECK (op_id LIKE 'req:%'),
    api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE RESTRICT,
    request_id TEXT NOT NULL,
    reserved_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX request_quota_holds_key_idx ON request_quota_holds (api_key_id);
CREATE INDEX request_quota_holds_age_idx ON request_quota_holds (reserved_at);
