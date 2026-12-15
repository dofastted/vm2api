-- 022_usage_logs_scheduler_session.sql
-- Mirrors SQLite migration 081_usage_logs_scheduler_session.sql.

ALTER TABLE usage_logs ADD COLUMN IF NOT EXISTS scheduler_session_id TEXT;
ALTER TABLE request_attempts ADD COLUMN IF NOT EXISTS selection_notes_json TEXT;
