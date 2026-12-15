-- Only opted-in, attributed upstream overloads belong in the rolling-window scan.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_attempt_codex_overload_end
  ON request_attempts (completed_at)
  WHERE error_scope = 'codex_upstream_overload';
