-- 037_client_policy_and_device_cooldowns.sql
-- Additive-only PG18 migration (user decision A2):
-- preserves jev_usage_totals(period) primary key and 017 fillfactor = 70.

CREATE TABLE IF NOT EXISTS policy_device_cooldowns (
  device_id TEXT PRIMARY KEY,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  cooldown_expires_at TEXT NOT NULL,
  hit_count BIGINT NOT NULL DEFAULT 0,
  strike_count BIGINT NOT NULL DEFAULT 0,
  distinct_fingerprints TEXT NOT NULL DEFAULT '[]',
  last_category TEXT,
  last_reason TEXT
);

CREATE INDEX IF NOT EXISTS idx_policy_device_cooldowns_cooldown_expires
  ON policy_device_cooldowns (cooldown_expires_at);

CREATE INDEX IF NOT EXISTS idx_policy_device_cooldowns_last_seen
  ON policy_device_cooldowns (last_seen_at);

ALTER TABLE jev_usage_events
  ADD COLUMN IF NOT EXISTS phase TEXT NOT NULL DEFAULT 'primary'
  CHECK (phase IN ('primary', 'shadow'));

ALTER TABLE vm_pools
  ADD COLUMN IF NOT EXISTS claude_client_policy TEXT
  CHECK (claude_client_policy IS NULL OR claude_client_policy IN ('off', 'claude_code', 'claude_code_or_omp'));

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS claude_client_policy TEXT
  CHECK (claude_client_policy IS NULL OR claude_client_policy IN ('off', 'claude_code', 'claude_code_or_omp'));
