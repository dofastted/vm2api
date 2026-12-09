-- 029_scheduler_pool_idle_first_window - Persist optional per-pool cache_first
-- unbound idle-first window override (NULL inherits global pool.unbound_idle_first_window_seconds).

ALTER TABLE scheduler_pools
  ADD COLUMN IF NOT EXISTS unbound_idle_first_window_seconds INTEGER;
