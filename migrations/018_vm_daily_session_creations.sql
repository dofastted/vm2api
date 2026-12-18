-- 018_vm_daily_session_creations.sql
-- Persistent per-account daily new session creation ledger and shared in-flight
-- reservation lease table for daily session creation gate.
-- Mirrors SQLite migration 077_vm_daily_session_creations.sql.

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

CREATE INDEX IF NOT EXISTS idx_vm_daily_session_creations_session
  ON vm_daily_session_creations (platform, account_key, session_id);

CREATE TABLE IF NOT EXISTS vm_daily_session_reservations (
  lease_token TEXT PRIMARY KEY,
  platform TEXT NOT NULL,
  account_key TEXT NOT NULL,
  session_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  reserved_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_vm_daily_session_reservations_account
  ON vm_daily_session_reservations (platform, account_key, expires_at);
