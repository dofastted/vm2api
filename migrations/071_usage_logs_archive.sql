-- 071_usage_logs_archive.sql
-- Cold 30-day compacted request-log archive (`usage_logs_archive`) plus orthogonal scope
-- membership (`usage_logs_archive_scopes`) so each configured scope (default: per user)
-- retains ~100 representative rows across 30 days without polluting hot billing/rollup tables.

CREATE TABLE IF NOT EXISTS usage_logs_archive (
  id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL,
  sample_priority SMALLINT NOT NULL DEFAULT 3,
  sample_reason TEXT NOT NULL DEFAULT 'normal',
  log_mode TEXT,
  method TEXT,
  path TEXT,
  protocol TEXT,
  via TEXT,
  model TEXT,
  requested_model TEXT,
  upstream_model TEXT,
  model_mismatch INTEGER,
  stream INTEGER,
  has_tools INTEGER,
  status INTEGER,
  upstream_status INTEGER,
  upstream_type TEXT,
  final_state TEXT,
  stop_reason TEXT,
  intercept TEXT,
  jev_state TEXT,
  attempt_count INTEGER,
  error_code TEXT,
  error_message TEXT,
  error_details TEXT,
  duration_ms BIGINT,
  first_byte_ms BIGINT,
  first_token_ms BIGINT,
  generation_ms BIGINT,
  api_key_kind TEXT,
  api_key_id TEXT,
  user_id TEXT,
  group_id BIGINT,
  vm_id TEXT,
  vm_owner_user_id TEXT,
  account_id TEXT,
  final_account_id TEXT,
  usage_account_id TEXT,
  input_tokens BIGINT,
  output_tokens BIGINT,
  cache_read_tokens BIGINT,
  cache_creation_tokens BIGINT,
  cache_creation_5m_tokens BIGINT,
  cache_creation_1h_tokens BIGINT,
  web_search_requests INTEGER,
  total_cost DOUBLE PRECISION,
  actual_cost DOUBLE PRECISION,
  image_cost DOUBLE PRECISION,
  pricing_model TEXT,
  rate_multiplier DOUBLE PRECISION,
  service_tier TEXT,
  speed TEXT,
  long_context INTEGER,
  reasoning_effort TEXT,
  actual_reasoning_effort TEXT,
  session_id TEXT,
  outbound_session_id TEXT,
  scheduler_session_id TEXT,
  inbound_device_id TEXT,
  ip_address TEXT
);

CREATE INDEX IF NOT EXISTS idx_usage_archive_created_id
  ON usage_logs_archive (created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_usage_archive_user_created
  ON usage_logs_archive (user_id, created_at DESC) WHERE user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_archive_key_created
  ON usage_logs_archive (api_key_id, created_at DESC) WHERE api_key_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_archive_vm_created
  ON usage_logs_archive (vm_id, created_at DESC) WHERE vm_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS usage_logs_archive_scopes (
  scope_kind TEXT NOT NULL,
  scope_key TEXT NOT NULL,
  request_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  sample_priority SMALLINT NOT NULL DEFAULT 3,
  PRIMARY KEY (scope_kind, scope_key, request_id)
);

CREATE INDEX IF NOT EXISTS idx_usage_archive_scopes_trim
  ON usage_logs_archive_scopes (scope_kind, scope_key, created_at DESC, request_id DESC);
CREATE INDEX IF NOT EXISTS idx_usage_archive_scopes_req
  ON usage_logs_archive_scopes (request_id);
CREATE INDEX IF NOT EXISTS idx_usage_archive_scopes_created
  ON usage_logs_archive_scopes (created_at);

ALTER TABLE account_lifetime_usage_archive ADD COLUMN IF NOT EXISTS total_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE account_lifetime_usage_archive ADD COLUMN IF NOT EXISTS billed_requests BIGINT NOT NULL DEFAULT 0;
ALTER TABLE account_lifetime_usage_archive ADD COLUMN IF NOT EXISTS first_used_at TEXT;
ALTER TABLE account_lifetime_usage_archive ADD COLUMN IF NOT EXISTS last_used_at TEXT;
