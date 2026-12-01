-- 014_scheduler_pool_required_capabilities — Persist pool-level required_runtime_capabilities
-- consumed by Rust kin-scheduler Stage 0 admission (mirrors SQLite migration 075).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS required_runtime_capabilities_json TEXT NOT NULL DEFAULT '[]';
