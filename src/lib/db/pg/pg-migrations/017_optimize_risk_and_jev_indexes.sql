-- 015_optimize_risk_and_jev_indexes.sql
-- Idempotent PG18 partial index & fillfactor optimizations for risk audit tables,
-- usage_logs risk polling, and high-frequency jev_usage_totals HOT updates.
--
-- 1. Drop unused idx_refusal_guards_model (0 scans; pure write amplification).
-- 2. Add partial expires_at indexes on refusal_device_blocks and refusal_guards
--    to accelerate active/expired TTL scans without indexing permanent NULL rows.
-- 3. Replace narrow idx_usage_logs_upstream_400 (WHERE upstream_status = 400)
--    with superset idx_usage_logs_upstream_risk (WHERE upstream_status IN (400, 401, 403, 422))
--    to cover the risk page's 30s upstream_risk_errors polling while also
--    implying legacy upstream_status = 400 predicates without duplicate write amplification.
-- 4. Set jev_usage_totals fillfactor = 70 to reserve page headroom for HOT updates
--    on the hot `period = 'all'` row and curb MVCC dead-tuple bloat.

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

ALTER TABLE jev_usage_totals SET (fillfactor = 70);
