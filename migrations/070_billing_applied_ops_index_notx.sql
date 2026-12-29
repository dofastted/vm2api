-- 070_billing_applied_ops_index_notx.sql
-- Non-blocking index on billing_applied_ops(applied_at) so retention cleanup can prune
-- expired idempotency ledger rows without scanning the full table or blocking billing writes.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_billing_applied_ops_applied_at
  ON billing_applied_ops (applied_at);
