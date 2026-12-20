-- The key is a tagged scoped lookup (including the raw ID for an alias),
-- never a routing pin. A cleared lookup shadows previous sticky snapshots
-- until their TTL. Out-of-order batches use scheduler_seat_revisions.
CREATE TABLE scheduler_admission_state (
    lookup_key JSONB PRIMARY KEY,
    payload JSONB NOT NULL,
    expires_at_ms BIGINT NOT NULL
);
CREATE INDEX scheduler_admission_expiry ON scheduler_admission_state (expires_at_ms);
