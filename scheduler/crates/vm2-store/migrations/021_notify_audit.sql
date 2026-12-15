-- 021_notify_audit.sql
-- Notification delivery audit log and active incident state for anti-noise
-- deduplication, cooldown/escalation persistence across restarts, and delivery
-- efficiency visualization.
-- Mirrors SQLite migration 080_notify_audit.sql.

CREATE TABLE IF NOT EXISTS notify_deliveries (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  category TEXT NOT NULL,
  event_type TEXT NOT NULL,
  severity TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT 'all',
  fingerprint TEXT NOT NULL,
  decision TEXT NOT NULL,
  channel TEXT NOT NULL,
  merged_count INTEGER NOT NULL DEFAULT 1,
  reason TEXT,
  title TEXT,
  payload_preview TEXT,
  latency_ms INTEGER,
  error_message TEXT
);

CREATE INDEX IF NOT EXISTS idx_notify_deliv_created
  ON notify_deliveries (created_at DESC);

CREATE INDEX IF NOT EXISTS idx_notify_deliv_decision
  ON notify_deliveries (decision, created_at DESC);

CREATE TABLE IF NOT EXISTS notify_incident_state (
  fingerprint TEXT PRIMARY KEY,
  event_type TEXT NOT NULL,
  severity TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT 'all',
  state TEXT NOT NULL,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  last_sent_at TEXT,
  last_sent_value DOUBLE PRECISION,
  sent_count INTEGER NOT NULL DEFAULT 0,
  resolved_at TEXT,
  meta_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_notify_incident_state
  ON notify_incident_state (state, last_seen_at DESC);
