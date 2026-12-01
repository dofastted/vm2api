-- 014_vm_daily_session_creations.sql
-- Persistent per-account daily new session creation ledger for daily session creation gate.
-- Mirrors SQLite migration 075_vm_daily_session_creations.sql.

CREATE TABLE IF NOT EXISTS vm_daily_session_creations (
  platform TEXT NOT NULL,
  account_key TEXT NOT NULL,
  day_key TEXT NOT NULL,
  session_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  created_at BIGINT NOT NULL,
  PRIMARY KEY (platform, account_key, day_key, session_id)
);

CREATE INDEX IF NOT EXISTS idx_vm_daily_session_creations_created
  ON vm_daily_session_creations (platform, created_at);
