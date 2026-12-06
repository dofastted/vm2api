-- 025_usage_logs_actual_reasoning_effort.sql
-- Mirrors SQLite migration 084_usage_logs_actual_reasoning_effort.sql.

ALTER TABLE usage_logs ADD COLUMN IF NOT EXISTS actual_reasoning_effort TEXT;
