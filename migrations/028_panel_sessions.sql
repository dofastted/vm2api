-- Phase 7 Plan A: Durable fallback table for panel sessions (primary store: redis-state).
-- Strictly additive blue-green migration; numbered 027 to avoid colliding with 026 (PR #3306).

CREATE TABLE IF NOT EXISTS panel_sessions (
  token_hash TEXT PRIMARY KEY,
  username TEXT NOT NULL,
  role TEXT NOT NULL,
  user_id TEXT,
  buyer_json TEXT,
  expires_at TIMESTAMPTZ NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_panel_sessions_username
  ON panel_sessions (username);

CREATE INDEX IF NOT EXISTS idx_panel_sessions_expires_at
  ON panel_sessions (expires_at);
