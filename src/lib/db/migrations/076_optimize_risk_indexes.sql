-- 076_optimize_risk_indexes — Align SQLite risk/usage_logs partial indexes with
-- PostgreSQL migration 015_optimize_risk_and_jev_indexes.sql (SQLite does not
-- support table fillfactor storage parameters).

DROP INDEX IF EXISTS idx_refusal_guards_model;

CREATE INDEX IF NOT EXISTS idx_refusal_device_blocks_expires
  ON refusal_device_blocks (expires_at)
  WHERE expires_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_refusal_guards_expires
  ON refusal_guards (expires_at)
  WHERE expires_at IS NOT NULL;

DROP INDEX IF EXISTS idx_usage_logs_upstream_400;

CREATE INDEX IF NOT EXISTS idx_usage_logs_upstream_risk
  ON usage_logs (created_at DESC, id DESC)
  WHERE upstream_status IN (400, 401, 403, 422);
