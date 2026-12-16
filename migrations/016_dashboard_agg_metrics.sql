-- 016_dashboard_agg_metrics.sql
-- Add 5m/1h cache creation token, TTFT, and model duration columns to PostgreSQL
-- dashboard pre-aggregation tables so sealed buckets match usage_logs metrics.

ALTER TABLE usage_dashboard_hourly
  ADD COLUMN IF NOT EXISTS cache_creation_5m_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS cache_creation_1h_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS total_ttft_ms BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS ttft_count BIGINT NOT NULL DEFAULT 0;

ALTER TABLE usage_dashboard_daily
  ADD COLUMN IF NOT EXISTS cache_creation_5m_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS cache_creation_1h_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS total_ttft_ms BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS ttft_count BIGINT NOT NULL DEFAULT 0;

ALTER TABLE usage_dashboard_hourly_models
  ADD COLUMN IF NOT EXISTS cache_creation_5m_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS cache_creation_1h_tokens BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS total_ttft_ms BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS ttft_count BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS total_duration_ms BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN IF NOT EXISTS duration_count BIGINT NOT NULL DEFAULT 0;

-- Reset non-empty watermark once on upgrade so the next aggregation pass backfills new columns.
UPDATE usage_dashboard_aggregation_watermark
SET last_aggregated_at = '', last_aggregated_id = '', updated_at = NOW()
WHERE id = 1 AND last_aggregated_at <> '';
