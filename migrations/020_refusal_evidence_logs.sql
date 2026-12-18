-- 020_refusal_evidence_logs.sql
-- Persistent evidence snapshots for requests referenced by refusal_guards,
-- refusal_device_blocks, or refusal_session_blocks so retention pruning of
-- usage_logs / request_log_debug / request_attempts does not erase the
-- original request evidence while a ban or refusal record is still active.
-- Mirrors SQLite migration 079_refusal_evidence_logs.sql.

CREATE TABLE IF NOT EXISTS refusal_evidence_logs (
  request_id TEXT PRIMARY KEY,
  summary_json TEXT,
  debug_json TEXT,
  attempts_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_refusal_evidence_updated
  ON refusal_evidence_logs (updated_at DESC);
