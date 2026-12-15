CREATE TABLE IF NOT EXISTS scheduler_credential_health_states (
  node_type TEXT NOT NULL,
  node_id TEXT NOT NULL,
  axis TEXT NOT NULL,
  scope_kind TEXT NOT NULL DEFAULT 'account',
  scope_id TEXT NOT NULL DEFAULT '',
  channel TEXT NOT NULL,
  code TEXT NOT NULL,
  source TEXT NOT NULL,
  observed_at_ms BIGINT NOT NULL,
  until_ms BIGINT NOT NULL DEFAULT 0,
  confirm_deadline_ms BIGINT NOT NULL DEFAULT 0,
  history_json TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL,
  PRIMARY KEY (node_type, node_id, axis, scope_kind, scope_id)
);

CREATE INDEX IF NOT EXISTS idx_sched_cred_health_node
  ON scheduler_credential_health_states (node_type, node_id);
