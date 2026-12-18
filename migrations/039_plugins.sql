-- 039_plugins.sql
-- Additive-only PG18 migration for built-in panel plugins (starting with `openai-degraded`).

CREATE TABLE IF NOT EXISTS plugins (
  id TEXT PRIMARY KEY,
  enabled BOOLEAN NOT NULL DEFAULT FALSE,
  config_json TEXT NOT NULL DEFAULT '{}',
  last_run_at TEXT,
  last_run_summary_json TEXT,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS plugin_slot_states (
  plugin_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'unknown' CHECK (status IN ('unknown', 'normal', 'degraded')),
  consecutive_degraded INTEGER NOT NULL DEFAULT 0,
  last_probe_at TEXT,
  last_probe_result TEXT,
  last_probe_detail TEXT,
  last_error TEXT,
  last_error_at TEXT,
  last_model TEXT,
  last_action TEXT,
  tried_proxies_json TEXT NOT NULL DEFAULT '[]',
  switches_json TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL,
  PRIMARY KEY (plugin_id, vm_id)
);

CREATE INDEX IF NOT EXISTS idx_plugin_slot_states_vm_id
  ON plugin_slot_states (vm_id);

CREATE TABLE IF NOT EXISTS plugin_runs (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL,
  trigger_kind TEXT NOT NULL DEFAULT 'scheduled',
  vm_id TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT NOT NULL,
  total INTEGER NOT NULL DEFAULT 0,
  normal_count INTEGER NOT NULL DEFAULT 0,
  degraded_count INTEGER NOT NULL DEFAULT 0,
  error_count INTEGER NOT NULL DEFAULT 0,
  switched_count INTEGER NOT NULL DEFAULT 0,
  summary_json TEXT NOT NULL DEFAULT '{}'
);

CREATE INDEX IF NOT EXISTS idx_plugin_runs_plugin_started
  ON plugin_runs (plugin_id, started_at DESC);
