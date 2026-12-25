-- Account remediation tracking and AFO sync outbox (Track 2: Control Plane Remediation).

CREATE TABLE IF NOT EXISTS account_remediation_actions (
    id BIGSERIAL PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    platform TEXT NOT NULL,
    pool TEXT NOT NULL DEFAULT '',
    node_type TEXT NOT NULL,
    node_id TEXT NOT NULL,
    email_masked TEXT NOT NULL DEFAULT '',
    ownership_type TEXT NOT NULL DEFAULT 'owned',
    supplier_id TEXT,
    supplier_name TEXT,
    severity_class TEXT NOT NULL,
    reason_code TEXT NOT NULL,
    evidence_summary TEXT NOT NULL DEFAULT '',
    action_url TEXT NOT NULL DEFAULT '',
    trigger_source TEXT NOT NULL DEFAULT 'reconciler',
    remediation_state TEXT NOT NULL DEFAULT 'open',
    actions_taken_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    reclaim_after_at TIMESTAMPTZ,
    resolved_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_account_remediation_node_state
    ON account_remediation_actions (node_type, node_id, remediation_state);

CREATE INDEX IF NOT EXISTS idx_account_remediation_reclaim
    ON account_remediation_actions (remediation_state, reclaim_after_at);

CREATE TABLE IF NOT EXISTS afo_sync_outbox (
    id BIGSERIAL PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE,
    event_type TEXT NOT NULL,
    payload_json JSONB NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    attempts INT NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_error TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    delivered_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_afo_sync_outbox_status_next
    ON afo_sync_outbox (status, next_attempt_at);
