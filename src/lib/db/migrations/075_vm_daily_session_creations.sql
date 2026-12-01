-- 075_vm_daily_session_creations — Persistent per-account daily new session creation ledger.
-- Mirrors PostgreSQL migration 014_vm_daily_session_creations.sql.

CREATE TABLE IF NOT EXISTS vm_daily_session_creations (
  platform TEXT NOT NULL,
  account_key TEXT NOT NULL,
  day_key TEXT NOT NULL,
  session_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (platform, account_key, day_key, session_id)
);

CREATE INDEX IF NOT EXISTS idx_vm_daily_session_creations_created
  ON vm_daily_session_creations (platform, created_at);
