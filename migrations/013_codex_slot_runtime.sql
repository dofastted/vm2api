-- 013_codex_slot_runtime.sql
-- Dedicated high-frequency runtime/quota/health state table for Codex VMs.
-- Decouples Codex hot-path quota/window/park/refresh-health writes from static
-- `vms/<id>.json` files and avoids polluting the Claude-only `accounts` table.
-- OAuth access/refresh/id tokens are NEVER stored here (remain local in
-- `vms/<id>/codex-credentials.json` under kin-codex-kernel CAS ownership).

CREATE TABLE IF NOT EXISTS codex_slot_runtime (
  vm_id TEXT PRIMARY KEY,
  chatgpt_account_id TEXT,
  email TEXT,
  plan_type TEXT,
  chatgpt_plan_type TEXT,
  subscription_active_until TEXT,
  extra_json TEXT NOT NULL DEFAULT '{}',
  credits_json TEXT,
  reset_credits_json TEXT,
  window_history_json TEXT,
  used_5h_pct DOUBLE PRECISION,
  used_7d_pct DOUBLE PRECISION,
  reset_5h_at TEXT,
  reset_7d_at TEXT,
  limited_until_ms BIGINT,
  temp_unschedulable_until_ms BIGINT,
  temp_unschedulable_reason TEXT,
  refresh_error TEXT,
  refresh_error_at TEXT,
  usage_updated_at TEXT,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_codex_slot_runtime_limited
  ON codex_slot_runtime (limited_until_ms)
  WHERE limited_until_ms IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_codex_slot_runtime_temp_unsched
  ON codex_slot_runtime (temp_unschedulable_until_ms)
  WHERE temp_unschedulable_until_ms IS NOT NULL;
