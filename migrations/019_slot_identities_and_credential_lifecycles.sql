-- 019_slot_identities_and_credential_lifecycles.sql
-- Persistent slot code identities (`vm-a-01`, `vm-c-01`, `g-01`) and
-- full-lifecycle credential statistics starting from normal loading.
-- Mirrors SQLite migration 078_slot_identities_and_credential_lifecycles.sql.

CREATE TABLE IF NOT EXISTS slot_identities (
  slot_id TEXT PRIMARY KEY,
  raw_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  slot_seq INTEGER NOT NULL,
  slot_code TEXT NOT NULL,
  email TEXT,
  display_name TEXT,
  active INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_slot_identities_provider_active
  ON slot_identities (provider, active, slot_seq);

CREATE INDEX IF NOT EXISTS idx_slot_identities_code
  ON slot_identities (slot_code);

CREATE INDEX IF NOT EXISTS idx_slot_identities_raw_id
  ON slot_identities (raw_id);

CREATE TABLE IF NOT EXISTS credential_lifecycles (
  lifecycle_id TEXT PRIMARY KEY,
  credential_key TEXT NOT NULL,
  provider TEXT NOT NULL,
  auth_method TEXT NOT NULL DEFAULT 'oauth',
  slot_id TEXT NOT NULL,
  slot_code TEXT,
  external_account_id TEXT,
  email TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  loaded_at TEXT NOT NULL,
  first_used_at TEXT,
  last_used_at TEXT,
  ended_at TEXT,
  end_reason TEXT,
  active_since TEXT,
  active_ms BIGINT NOT NULL DEFAULT 0,
  last_state TEXT,
  refresh_count BIGINT NOT NULL DEFAULT 0,
  refresh_fail_count BIGINT NOT NULL DEFAULT 0,
  last_refreshed_at TEXT,
  requests BIGINT NOT NULL DEFAULT 0,
  success_requests BIGINT NOT NULL DEFAULT 0,
  error_requests BIGINT NOT NULL DEFAULT 0,
  status_429_count BIGINT NOT NULL DEFAULT 0,
  status_401_count BIGINT NOT NULL DEFAULT 0,
  status_403_count BIGINT NOT NULL DEFAULT 0,
  status_5xx_count BIGINT NOT NULL DEFAULT 0,
  status_529_count BIGINT NOT NULL DEFAULT 0,
  attempt_errors BIGINT NOT NULL DEFAULT 0,
  input_tokens BIGINT NOT NULL DEFAULT 0,
  output_tokens BIGINT NOT NULL DEFAULT 0,
  cache_read_tokens BIGINT NOT NULL DEFAULT 0,
  cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
  total_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  actual_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  duration_ms_sum BIGINT NOT NULL DEFAULT 0,
  ttft_ms_sum BIGINT NOT NULL DEFAULT 0,
  ttft_count BIGINT NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cred_lc_slot_status
  ON credential_lifecycles (slot_id, status, loaded_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_lc_key_loaded
  ON credential_lifecycles (credential_key, loaded_at DESC);

CREATE INDEX IF NOT EXISTS idx_cred_lc_provider_status
  ON credential_lifecycles (provider, status);
