-- 024_usage_logs_scheduler_session_index_notx.sql
-- Index conversation history across account switches: the active-sessions one-off probe
-- looks up earlier rows by scheduler_session_id. Built CONCURRENTLY (like 015) so a large
-- usage_logs is not write-locked while the index builds.
-- Mirrors SQLite migration 083_usage_logs_scheduler_session_index.sql.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_usage_logs_scheduler_session_created
  ON usage_logs (scheduler_session_id, created_at)
  WHERE scheduler_session_id IS NOT NULL;
