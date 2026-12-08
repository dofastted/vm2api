-- 026_vms_proxy_id_index_notx.sql
-- Index vms(proxy_id) for proxy binding lookups and cascade queries at 5000+ slots.
-- Built CONCURRENTLY (like 015/024) so existing vms writes are not blocked during rollout.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_vms_proxy_id
  ON vms (proxy_id)
  WHERE proxy_id IS NOT NULL;
