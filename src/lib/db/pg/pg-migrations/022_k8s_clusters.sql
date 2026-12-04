-- 022_k8s_clusters.sql
-- Kubernetes cluster registry, CRAG slot & Gemini shard workloads, per-account
-- Gemini shard bindings, D4 seat fencing state, and D5 single-active
-- control-plane lease + in-flight occupancy ledger.
-- Mirrors SQLite migration 081_k8s_clusters.sql.

CREATE TABLE IF NOT EXISTS k8s_clusters (
  id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('in_cluster', 'external_gate')),
  namespace TEXT NOT NULL DEFAULT 'vm2api',
  service_domain TEXT NOT NULL DEFAULT 'cluster.local',
  gate_address TEXT,
  gate_port INTEGER,
  gate_cert_sha256 TEXT,
  gate_admin_token TEXT,
  gate_dispatch_token TEXT,
  in_cluster_api_url TEXT,
  in_cluster_sa_token_path TEXT,
  in_cluster_ca_path TEXT,
  node_selector_json TEXT NOT NULL DEFAULT '{}',
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'draining', 'revoked')),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS k8s_workloads (
  id TEXT PRIMARY KEY,
  cluster_id TEXT NOT NULL REFERENCES k8s_clusters(id) ON DELETE RESTRICT,
  kind TEXT NOT NULL CHECK (kind IN ('crag_slot', 'gemini_shard')),
  logical_id TEXT NOT NULL,
  namespace TEXT NOT NULL,
  workload_name TEXT NOT NULL,
  service_name TEXT NOT NULL,
  port INTEGER NOT NULL,
  internal_token TEXT NOT NULL,
  desired_state TEXT NOT NULL DEFAULT 'running' CHECK (desired_state IN ('running', 'draining', 'stopped')),
  seat_state TEXT NOT NULL DEFAULT 'active' CHECK (seat_state IN ('active', 'recovery_paused', 'manual_paused', 'unschedulable')),
  seat_pause_reason TEXT,
  active_pod_uid TEXT,
  active_node_name TEXT,
  endpoint_host TEXT,
  license_valid INTEGER NOT NULL DEFAULT 0,
  machine_id_hash TEXT,
  enabled INTEGER NOT NULL DEFAULT 1,
  config_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (cluster_id, kind, logical_id)
);

CREATE INDEX IF NOT EXISTS idx_k8s_workloads_cluster_kind
  ON k8s_workloads (cluster_id, kind);

CREATE TABLE IF NOT EXISTS k8s_gemini_accounts (
  id TEXT PRIMARY KEY,
  cluster_id TEXT NOT NULL REFERENCES k8s_clusters(id) ON DELETE RESTRICT,
  shard_id TEXT NOT NULL,
  account_id TEXT NOT NULL,
  label TEXT NOT NULL DEFAULT '',
  proxy_id TEXT,
  proxy_sha256 TEXT,
  seat_state TEXT NOT NULL DEFAULT 'active' CHECK (seat_state IN ('active', 'recovery_paused', 'manual_paused', 'unschedulable')),
  seat_pause_reason TEXT,
  license_valid INTEGER NOT NULL DEFAULT 1,
  enabled INTEGER NOT NULL DEFAULT 1,
  active_pod_uid TEXT,
  models_json TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (cluster_id, shard_id, account_id)
);

CREATE INDEX IF NOT EXISTS idx_k8s_gemini_accounts_cluster_shard
  ON k8s_gemini_accounts (cluster_id, shard_id);

CREATE TABLE IF NOT EXISTS control_plane_leases (
  lease_name TEXT PRIMARY KEY,
  holder_id TEXT NOT NULL,
  fencing_epoch INTEGER NOT NULL DEFAULT 1,
  acquired_at TEXT NOT NULL,
  renewed_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  isolated_previous_holder TEXT,
  reconciled_at TEXT
);

CREATE TABLE IF NOT EXISTS control_plane_inflight_ledger (
  request_id TEXT PRIMARY KEY,
  holder_id TEXT NOT NULL,
  fencing_epoch INTEGER NOT NULL,
  target_type TEXT NOT NULL,
  target_key TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('accepted', 'committed', 'reconciled', 'completed', 'aborted')),
  metered INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cp_inflight_state
  ON control_plane_inflight_ledger (state, target_key);
