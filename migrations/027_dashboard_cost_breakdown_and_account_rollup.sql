-- 026_dashboard_cost_breakdown_and_account_rollup.sql
-- Blue-green additive migration (Phase 5):
--   1. Add cost breakdown columns (input_cost, output_cost, cache_read_cost, cache_creation_cost)
--      to usage_dashboard_hourly and usage_dashboard_daily using single-action ADD COLUMN with constant DEFAULT 0.
--   2. Create usage_dashboard_hourly_accounts and its lookup index for incremental per-account billing rollup.
-- Historical backfill is executed asynchronously in UTC-day chunks by dashboard-aggregator.mjs
-- (gated by settings.dashboard_rollup_schema_version < 2) — never SQL UPDATE in migration.

ALTER TABLE usage_dashboard_hourly ADD COLUMN IF NOT EXISTS input_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_hourly ADD COLUMN IF NOT EXISTS output_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_hourly ADD COLUMN IF NOT EXISTS cache_read_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_hourly ADD COLUMN IF NOT EXISTS cache_creation_cost DOUBLE PRECISION NOT NULL DEFAULT 0;

ALTER TABLE usage_dashboard_daily ADD COLUMN IF NOT EXISTS input_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_daily ADD COLUMN IF NOT EXISTS output_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_daily ADD COLUMN IF NOT EXISTS cache_read_cost DOUBLE PRECISION NOT NULL DEFAULT 0;
ALTER TABLE usage_dashboard_daily ADD COLUMN IF NOT EXISTS cache_creation_cost DOUBLE PRECISION NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS usage_dashboard_hourly_accounts (
  bucket_start TIMESTAMPTZ NOT NULL,
  account_id TEXT NOT NULL,
  vm_id TEXT NOT NULL DEFAULT '',
  lifetime_account_id TEXT NOT NULL DEFAULT '',
  is_fable SMALLINT NOT NULL DEFAULT 0,
  has_negative SMALLINT NOT NULL DEFAULT 0,
  total_requests BIGINT NOT NULL DEFAULT 0,
  sla_success BIGINT NOT NULL DEFAULT 0,
  sla_errors BIGINT NOT NULL DEFAULT 0,
  unpriced BIGINT NOT NULL DEFAULT 0,
  input_tokens BIGINT NOT NULL DEFAULT 0,
  output_tokens BIGINT NOT NULL DEFAULT 0,
  cache_read_tokens BIGINT NOT NULL DEFAULT 0,
  cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
  prompt_tokens BIGINT NOT NULL DEFAULT 0,
  input_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  output_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  cache_read_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  cache_creation_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  total_cost DOUBLE PRECISION NOT NULL DEFAULT 0,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (bucket_start, account_id, vm_id, lifetime_account_id, is_fable)
);

CREATE INDEX IF NOT EXISTS idx_usage_dash_hr_acct_lookup
  ON usage_dashboard_hourly_accounts (account_id, vm_id, bucket_start DESC);
