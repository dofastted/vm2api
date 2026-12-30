-- Persisted statistical-result-only quota cycle summaries per (slot, credential, window_kind).
-- Decoupled from raw usage_logs retention so 5H / 7D previous-vs-current cycle comparisons
-- and capacity estimates stay accurate after usage_logs pruning, strictly isolated per credential.
-- Numbers 069-071 are reserved for the tiered log retention branch (#5471).

CREATE TABLE IF NOT EXISTS credential_window_summaries (
  slot_id TEXT NOT NULL,
  credential_key TEXT NOT NULL,
  window_kind TEXT NOT NULL,
  window_start TEXT NOT NULL,
  window_end TEXT NOT NULL,
  provider TEXT NOT NULL DEFAULT 'anthropic',
  owner_user_id TEXT,
  lifecycle_id TEXT,
  status TEXT NOT NULL DEFAULT 'open',
  used_ratio DOUBLE PRECISION NOT NULL DEFAULT 0,
  requests BIGINT NOT NULL DEFAULT 0,
  success_requests BIGINT NOT NULL DEFAULT 0,
  error_requests BIGINT NOT NULL DEFAULT 0,
  input_tokens BIGINT NOT NULL DEFAULT 0,
  output_tokens BIGINT NOT NULL DEFAULT 0,
  cache_read_tokens BIGINT NOT NULL DEFAULT 0,
  cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
  total_tokens BIGINT NOT NULL DEFAULT 0,
  input_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  output_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  cache_read_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  cache_creation_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  total_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  unpriced BIGINT NOT NULL DEFAULT 0,
  estimated_total_usd DOUBLE PRECISION,
  coverage_complete BOOLEAN NOT NULL DEFAULT FALSE,
  closed_at TEXT,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (slot_id, credential_key, window_kind, window_start)
);

CREATE INDEX IF NOT EXISTS idx_cred_win_sum_lookup
  ON credential_window_summaries (slot_id, credential_key, window_kind, window_end DESC);

CREATE INDEX IF NOT EXISTS idx_cred_win_sum_owner
  ON credential_window_summaries (owner_user_id, slot_id)
  WHERE owner_user_id IS NOT NULL;
