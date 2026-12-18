-- 041_billing_split_and_penalty_indexes_notx.sql
-- Partial index for the aligned-window billing rollup: `split_keys` reads the unpruned sealed
-- hourly-account tuples with has_negative = 1 (a handful of rows) instead of scanning the whole
-- usage_dashboard_hourly_accounts table on every /api/panel/vms and /api/panel/gemini build.
-- Plus scheduler_node_penalties(cooldown_until_ms) for the active-penalty read and the expiry purge
-- (`cooldown_until_ms > $1` / `<= $1`), which otherwise scan every row.
-- Built CONCURRENTLY (like 026/038) so rollup and penalty writes are not blocked during rollout.

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_usage_dash_hr_acct_negative
  ON usage_dashboard_hourly_accounts (bucket_start)
  WHERE has_negative = 1;

CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_sched_penalties_cooldown_until
  ON scheduler_node_penalties (cooldown_until_ms);
