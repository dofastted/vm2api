-- 025_credential_lifecycle_events_and_meta.sql
-- Tenant ownership, load source, actor/end detail metadata on `credential_lifecycles`,
-- plus append-only `credential_lifecycle_events` audit/event stream (shared with
-- dead-slot auto-close).
-- Mirrors SQLite migration 084_credential_lifecycle_events_and_meta.sql.

ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS owner_user_id TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS load_source TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS end_detail TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS actor TEXT;

CREATE INDEX IF NOT EXISTS idx_cred_lc_loaded_at
  ON credential_lifecycles (loaded_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_lc_status_ended
  ON credential_lifecycles (status, ended_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_lc_owner_loaded
  ON credential_lifecycles (owner_user_id, loaded_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_lc_email
  ON credential_lifecycles (email);

CREATE TABLE IF NOT EXISTS credential_lifecycle_events (
  event_id TEXT PRIMARY KEY,
  idempotency_key TEXT UNIQUE,
  lifecycle_id TEXT,
  credential_key TEXT,
  provider TEXT NOT NULL,
  slot_id TEXT NOT NULL,
  slot_code TEXT,
  email TEXT,
  owner_user_id TEXT,
  event_type TEXT NOT NULL,
  reason TEXT,
  detail TEXT,
  actor TEXT NOT NULL DEFAULT 'system',
  meta_json TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cred_ev_created
  ON credential_lifecycle_events (created_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_ev_lifecycle
  ON credential_lifecycle_events (lifecycle_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_ev_slot
  ON credential_lifecycle_events (slot_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_ev_type_created
  ON credential_lifecycle_events (event_type, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_ev_owner_created
  ON credential_lifecycle_events (owner_user_id, created_at DESC);
