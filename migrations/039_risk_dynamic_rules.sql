-- 039_risk_dynamic_rules.sql
-- Additive-only PG18 migration for four-stage refusal auto-backfill dynamic rules
-- and multi-granularity chunk signatures on refusal_guards.

CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
  rule_id TEXT PRIMARY KEY,
  category TEXT NOT NULL,
  source_kind TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'shadow',
  phrases_json TEXT NOT NULL,
  confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
  distinct_principals INTEGER NOT NULL DEFAULT 1,
  principal_hashes_json TEXT NOT NULL DEFAULT '[]',
  source_request_id TEXT,
  upstream_error_preview TEXT,
  sample_preview TEXT,
  hit_count BIGINT NOT NULL DEFAULT 0,
  shadow_hit_count BIGINT NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  promoted_at TEXT,
  expires_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_risk_dynamic_rules_status_expires
  ON risk_dynamic_rules (status, expires_at);

ALTER TABLE refusal_guards
  ADD COLUMN IF NOT EXISTS chunk_signatures TEXT;
