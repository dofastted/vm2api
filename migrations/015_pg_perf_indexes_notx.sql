-- 015_pg_perf_indexes_notx.sql
-- Restore session_id partial index for (outbound_session_id = $1 OR session_id = $1) BitmapOr,
-- add request_attempts(started_at) index for retention pruning & windowStats,
-- and drop 3 strictly redundant left-prefix indexes from 002_dashboard_aggregation.sql.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_usage_logs_session_created
  ON usage_logs (session_id, created_at)
  WHERE session_id IS NOT NULL;

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_attempts_started_at
  ON request_attempts (started_at);

DROP INDEX CONCURRENTLY IF EXISTS idx_udh_users_bucket;

DROP INDEX CONCURRENTLY IF EXISTS idx_udd_users_bucket;

DROP INDEX CONCURRENTLY IF EXISTS idx_udh_models_bucket;
