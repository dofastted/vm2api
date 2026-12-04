-- 083_usage_logs_scheduler_session_index — Index conversation history across account switches.
-- Mirrors PostgreSQL migration 024_usage_logs_scheduler_session_index_notx.sql.

CREATE INDEX IF NOT EXISTS idx_usage_logs_scheduler_session_created
  ON usage_logs (scheduler_session_id, created_at)
  WHERE scheduler_session_id IS NOT NULL;
