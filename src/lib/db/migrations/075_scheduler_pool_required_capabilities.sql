-- 075_scheduler_pool_required_capabilities — Persist pool-level required_runtime_capabilities
-- consumed by Rust kin-scheduler Stage 0 admission (mirrors PostgreSQL migration 014).

ALTER TABLE scheduler_pools
  ADD COLUMN required_runtime_capabilities_json TEXT NOT NULL DEFAULT '[]';
