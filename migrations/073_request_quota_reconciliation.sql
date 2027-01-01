CREATE TABLE request_quota_reconciliation (
    op_id text PRIMARY KEY CHECK (op_id LIKE 'req:%'),
    api_key_id text NOT NULL,
    request_id text NOT NULL,
    dispatched_at timestamptz NOT NULL,
    decision text NOT NULL CHECK (decision IN ('release', 'used')),
    actor text NOT NULL CHECK (btrim(actor) <> ''),
    actor_id text,
    resolved_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
