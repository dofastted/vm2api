-- Frozen SQLITE_LAST_TAG self-contained DDL + default seed snapshot (generated from src/lib/db/migrations/)
-- Used by scripts/seed-mock-sqlite.mjs and offline migration regression tests after Phase 3 removes SQLite runtime.

CREATE TABLE account_allocations (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id TEXT NOT NULL,
  at TEXT NOT NULL,
  source TEXT,
  util_5h REAL,
  util_7d REAL,
  status_5h TEXT,
  status_7d TEXT,
  claim TEXT,
  tokens_in INTEGER,
  tokens_out INTEGER
);
CREATE TABLE account_groups (
  account_id TEXT NOT NULL,
  group_id INTEGER NOT NULL,
  priority INTEGER NOT NULL DEFAULT 50,
  created_at TEXT,
  PRIMARY KEY (account_id, group_id)
);
CREATE TABLE account_lifetime_usage_archive (
  account_id TEXT PRIMARY KEY,
  total_cost REAL NOT NULL,
  total_tokens INTEGER NOT NULL
);
CREATE TABLE account_runtime (
  account_id TEXT PRIMARY KEY,
  vm_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'unknown',
  model_states_json TEXT,
  credential_generation INTEGER NOT NULL DEFAULT 0,
  refresh_status TEXT,
  worker_heartbeat_at INTEGER,
  worker_status_json TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE "account_runtime_states_legacy" (
  account_id TEXT PRIMARY KEY,
  vm_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'unknown',
  priority INTEGER NOT NULL DEFAULT 0,
  weight INTEGER NOT NULL DEFAULT 1,
  cooldown_until INTEGER,
  cooldown_reason TEXT,
  model_states_json TEXT,
  last_used_at INTEGER,
  credential_generation INTEGER NOT NULL DEFAULT 0,
  refresh_status TEXT,
  worker_heartbeat_at INTEGER,
  worker_status_json TEXT,
  updated_at TEXT NOT NULL
, rate_limited_at INTEGER, rate_limit_reset_at INTEGER, overload_until INTEGER, session_window_start INTEGER, session_window_end INTEGER, session_window_status TEXT);
CREATE TABLE accounts (
  id TEXT PRIMARY KEY,
  vm_id TEXT,
  email TEXT,
  concurrency INTEGER DEFAULT 2,
  requests INTEGER DEFAULT 0,
  tokens_in INTEGER DEFAULT 0,
  tokens_out INTEGER DEFAULT 0,
  updated_at TEXT
, cache_read_tokens INTEGER DEFAULT 0, cache_creation_tokens INTEGER DEFAULT 0, concurrency_override INTEGER NOT NULL DEFAULT 0, max_rpm INTEGER NOT NULL DEFAULT 0, rpm_override INTEGER NOT NULL DEFAULT 0, name TEXT NOT NULL DEFAULT '', platform TEXT NOT NULL DEFAULT 'claude', type TEXT NOT NULL DEFAULT 'oauth', credentials TEXT NOT NULL DEFAULT '{}', extra TEXT NOT NULL DEFAULT '{}', proxy_id TEXT, load_factor INTEGER, priority INTEGER NOT NULL DEFAULT 50, rate_multiplier REAL NOT NULL DEFAULT 1.0, status TEXT NOT NULL DEFAULT 'active', error_message TEXT, last_used_at TEXT, expires_at TEXT, schedulable INTEGER NOT NULL DEFAULT 1, rate_limited_at TEXT, rate_limit_reset_at TEXT, overload_until TEXT, temp_unschedulable_until TEXT, temp_unschedulable_reason TEXT, session_window_start TEXT, session_window_end TEXT, session_window_status TEXT, created_at TEXT, deleted_at TEXT);
CREATE TABLE accounts_legacy(
  account_id TEXT,
  vm_id TEXT,
  email TEXT,
  max_concurrency INT,
  requests INT,
  tokens_in INT,
  tokens_out INT,
  unified_json TEXT,
  last_blocked_json TEXT,
  last_cli_rate_limit_json TEXT,
  updated_at TEXT,
  cache_read_tokens INT,
  cache_creation_tokens INT,
  concurrency_override INT,
  max_rpm INT,
  rpm_override INT
);
CREATE TABLE api_endpoint_keys (
  id TEXT PRIMARY KEY,
  endpoint_id TEXT NOT NULL,
  api_key TEXT NOT NULL,
  proxy_url TEXT,
  disabled INTEGER NOT NULL DEFAULT 0,
  cooldown_until TEXT,
  created_at TEXT
, proxy_id TEXT NOT NULL DEFAULT '');
CREATE TABLE api_endpoint_models (
  id TEXT PRIMARY KEY,
  endpoint_id TEXT NOT NULL,
  sort INTEGER NOT NULL DEFAULT 0,
  upstream_name TEXT NOT NULL,
  alias TEXT NOT NULL,
  image INTEGER NOT NULL DEFAULT 0,
  thinking_levels_json TEXT
);
CREATE TABLE api_endpoints (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  disabled INTEGER NOT NULL DEFAULT 0,
  prefix TEXT,
  base_url TEXT NOT NULL,
  headers_json TEXT,
  disable_cooling INTEGER NOT NULL DEFAULT 0,
  priority INTEGER NOT NULL DEFAULT 0,
  created_at TEXT,
  updated_at TEXT
, kind TEXT NOT NULL DEFAULT 'custom', protocol TEXT NOT NULL DEFAULT 'anthropic', risk_review_enabled INTEGER NOT NULL DEFAULT 0 CHECK (risk_review_enabled IN (0, 1)), body_policy TEXT NOT NULL DEFAULT 'persona' CHECK (body_policy IN ('persona', 'caller')), owner_user_id TEXT);
CREATE TABLE api_key_pool_bindings (
  api_key_id TEXT NOT NULL,
  pool_id TEXT NOT NULL REFERENCES scheduler_pools (id) ON DELETE RESTRICT,
  is_default INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  PRIMARY KEY (api_key_id, pool_id)
);
CREATE TABLE api_keys (
  id TEXT PRIMARY KEY,
  name TEXT,
  key TEXT UNIQUE NOT NULL,
  status TEXT DEFAULT 'active',
  max_concurrency INTEGER DEFAULT 2,
  quota_requests INTEGER DEFAULT 0,
  quota_requests_used INTEGER DEFAULT 0,
  rpm INTEGER DEFAULT 0,
  expires_at TEXT,
  created_at TEXT,
  updated_at TEXT,
  last_used_at TEXT,
  requests INTEGER DEFAULT 0,
  tokens_in INTEGER DEFAULT 0,
  tokens_out INTEGER DEFAULT 0
, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, cache_read_tokens INTEGER DEFAULT 0, cache_creation_tokens INTEGER DEFAULT 0, category TEXT NOT NULL DEFAULT 'oauth', key_secret TEXT, user_id TEXT, group_id INTEGER, quota REAL NOT NULL DEFAULT 0, quota_used REAL NOT NULL DEFAULT 0, rate_limit_5h REAL NOT NULL DEFAULT 0, rate_limit_1d REAL NOT NULL DEFAULT 0, rate_limit_7d REAL NOT NULL DEFAULT 0, usage_5h REAL NOT NULL DEFAULT 0, usage_1d REAL NOT NULL DEFAULT 0, usage_7d REAL NOT NULL DEFAULT 0, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, ip_whitelist TEXT, ip_blacklist TEXT, deleted_at TEXT, group_type TEXT NOT NULL DEFAULT 'all', allowed_vms TEXT NOT NULL DEFAULT '[]', vm_pool_id TEXT, api_endpoint_id TEXT, allowed_models TEXT NOT NULL DEFAULT '[]', permission_tier TEXT NOT NULL DEFAULT 'platform', owner_id TEXT, allowed_endpoints TEXT NOT NULL DEFAULT '[]', allowed_gemini_envs TEXT NOT NULL DEFAULT '[]', default_pool_id TEXT, pool_binding_mode TEXT NOT NULL DEFAULT 'legacy_scope');
CREATE TABLE backup_records (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  kind TEXT,
  status TEXT NOT NULL,
  file_path TEXT,
  file_name TEXT,
  size_bytes INTEGER,
  sha256 TEXT,
  db_bytes INTEGER,
  includes_json TEXT,
  error TEXT,
  note TEXT
);
CREATE TABLE cluster_node_direct_links (
  node_id TEXT PRIMARY KEY REFERENCES cluster_nodes(id) ON DELETE CASCADE,
  address TEXT NOT NULL,
  port INTEGER NOT NULL,
  token TEXT NOT NULL,
  cert_sha256 TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE cluster_nodes (
  id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  host TEXT NOT NULL,
  port INTEGER NOT NULL DEFAULT 22,
  username TEXT NOT NULL,
  auth_type TEXT NOT NULL CHECK (auth_type IN ('key', 'password')),
  password TEXT,
  private_key TEXT,
  passphrase TEXT,
  host_key_alg TEXT NOT NULL,
  host_key_sha256 TEXT NOT NULL,
  jump_node_id TEXT REFERENCES cluster_nodes(id) ON DELETE RESTRICT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
, platform TEXT NOT NULL DEFAULT 'linux');
CREATE TABLE codex_slot_runtime (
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
  used_5h_pct REAL,
  used_7d_pct REAL,
  reset_5h_at TEXT,
  reset_7d_at TEXT,
  limited_until_ms INTEGER,
  temp_unschedulable_until_ms INTEGER,
  temp_unschedulable_reason TEXT,
  refresh_error TEXT,
  refresh_error_at TEXT,
  usage_updated_at TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE "crag_shop_orders" (
  order_id TEXT PRIMARY KEY NOT NULL,
  owner TEXT NOT NULL CHECK (length(owner) > 0),
  request_id TEXT NOT NULL CHECK (length(request_id) BETWEEN 1 AND 128),
  sku TEXT NOT NULL,
  payment_method TEXT NOT NULL CHECK (payment_method IN ('wxpay', 'alipay')),
  reserved_at INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'reserved' CHECK (status IN ('reserved', 'pending', 'paid', 'fulfilled')),
  created_at INTEGER,
  term TEXT CHECK (term IN ('1m', '3m', '1y', 'custom', 'monthly')),
  amount_minor INTEGER CHECK (amount_minor > 0),
  slot_limit ANY CHECK (slot_limit = 'unlimited' OR (typeof(slot_limit) = 'integer' AND slot_limit BETWEEN 1 AND 2147483647)),
  purchase_json TEXT,
  expected_amount_minor INTEGER CHECK (expected_amount_minor BETWEEN 1 AND 9007199254740991),
  months INTEGER CHECK (months BETWEEN 1 AND 2147483647),
  subtotal_minor INTEGER CHECK (subtotal_minor BETWEEN 0 AND 9007199254740991),
  discount_minor INTEGER CHECK (discount_minor BETWEEN 0 AND 9007199254740991),
  remaining INTEGER CHECK (remaining BETWEEN 0 AND 9007199254740991),
  renewable INTEGER CHECK (renewable IN (0, 1)), activation_vm_id TEXT, activation_fingerprint TEXT
  CHECK ((activation_vm_id IS NULL AND activation_fingerprint IS NULL) OR
         (activation_vm_id IS NOT NULL AND activation_fingerprint IS NOT NULL AND
          length(activation_fingerprint) = 64 AND sku <> 'renewal')), activation_phase TEXT NOT NULL DEFAULT 'waiting'
  CHECK (activation_phase IN ('waiting', 'redeemed', 'active')), activation_next_at INTEGER, activation_deadline INTEGER, activation_attempts INTEGER NOT NULL DEFAULT 0, dispatch_state TEXT NOT NULL DEFAULT 'submitted'
  CHECK (dispatch_state IN ('unsent', 'submitted', 'cancelled') AND
    (dispatch_state = 'submitted' OR status = 'reserved')), closed_at INTEGER
  CHECK (closed_at IS NULL OR closed_at > 0), redemption_sha256 TEXT
  CHECK (redemption_sha256 IS NULL OR
    (length(redemption_sha256) = 64 AND redemption_sha256 NOT GLOB '*[^0-9a-f]*')), device_host TEXT
  CHECK (device_host IS NULL OR
    (length(device_host) = 64 AND device_host NOT GLOB '*[^0-9a-f]*')), activation_error_code TEXT
  CHECK (activation_error_code IS NULL OR
    (length(activation_error_code) BETWEEN 2 AND 64 AND
     activation_error_code GLOB '[a-z]*' AND
     activation_error_code NOT GLOB '*[^a-z0-9_]*')), activation_error_recovery TEXT
  CHECK (activation_error_recovery IS NULL OR
    activation_error_recovery IN ('not_activated', 'host_id_collision', 'failed')), activation_request_id TEXT
  CHECK (activation_request_id IS NULL OR
    (length(activation_request_id) = 36 AND
     length(replace(activation_request_id, '-', '')) = 32 AND
     substr(activation_request_id, 9, 1) = '-' AND
     substr(activation_request_id, 14, 2) = '-4' AND
     substr(activation_request_id, 19, 1) = '-' AND
     substr(activation_request_id, 20, 1) GLOB '[89ABab]' AND
     substr(activation_request_id, 24, 1) = '-' AND
     replace(activation_request_id, '-', '') NOT GLOB '*[^0-9A-Fa-f]*')),
  UNIQUE (owner, request_id),
  CHECK ((status = 'reserved' AND created_at IS NULL AND term IS NULL AND amount_minor IS NULL AND slot_limit IS NULL) OR
         (status <> 'reserved' AND created_at IS NOT NULL AND term IS NOT NULL AND amount_minor IS NOT NULL AND slot_limit IS NOT NULL))
) STRICT;
CREATE TABLE credential_lifecycle_events (
  event_id TEXT PRIMARY KEY,
  idempotency_key TEXT UNIQUE,
  lifecycle_id TEXT,
  credential_key TEXT,
  provider TEXT NOT NULL,
  slot_id TEXT NOT NULL,
  slot_code TEXT,
  email TEXT,
  owner_user_id TEXT,
  event_type TEXT NOT NULL,
  reason TEXT,
  detail TEXT,
  actor TEXT NOT NULL DEFAULT 'system',
  meta_json TEXT,
  created_at TEXT NOT NULL
);
CREATE TABLE credential_lifecycles (
  lifecycle_id TEXT PRIMARY KEY,
  credential_key TEXT NOT NULL,
  provider TEXT NOT NULL,
  auth_method TEXT NOT NULL DEFAULT 'oauth',
  slot_id TEXT NOT NULL,
  slot_code TEXT,
  external_account_id TEXT,
  email TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  loaded_at TEXT NOT NULL,
  first_used_at TEXT,
  last_used_at TEXT,
  ended_at TEXT,
  end_reason TEXT,
  active_since TEXT,
  active_ms INTEGER NOT NULL DEFAULT 0,
  last_state TEXT,
  refresh_count INTEGER NOT NULL DEFAULT 0,
  refresh_fail_count INTEGER NOT NULL DEFAULT 0,
  last_refreshed_at TEXT,
  requests INTEGER NOT NULL DEFAULT 0,
  success_requests INTEGER NOT NULL DEFAULT 0,
  error_requests INTEGER NOT NULL DEFAULT 0,
  status_429_count INTEGER NOT NULL DEFAULT 0,
  status_401_count INTEGER NOT NULL DEFAULT 0,
  status_403_count INTEGER NOT NULL DEFAULT 0,
  status_5xx_count INTEGER NOT NULL DEFAULT 0,
  status_529_count INTEGER NOT NULL DEFAULT 0,
  attempt_errors INTEGER NOT NULL DEFAULT 0,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
  total_cost REAL NOT NULL DEFAULT 0,
  actual_cost REAL NOT NULL DEFAULT 0,
  duration_ms_sum INTEGER NOT NULL DEFAULT 0,
  ttft_ms_sum INTEGER NOT NULL DEFAULT 0,
  ttft_count INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
, owner_user_id TEXT, load_source TEXT, end_detail TEXT, actor TEXT);
CREATE TABLE evidence_files (
  evidence_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  request_id TEXT NOT NULL,
  account_id TEXT,
  vm_id TEXT,
  session_key TEXT,
  status INTEGER,
  error_code TEXT,
  error_class TEXT,
  path TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  bytes INTEGER NOT NULL DEFAULT 0,
  raw_bytes INTEGER NOT NULL DEFAULT 0,
  hold INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  pinned_until TEXT,
  pinned_at TEXT,
  pin_reason TEXT,
  unpinned_at TEXT,
  unpinned_by TEXT
);
CREATE TABLE gemini_environment_owners (
  env_id TEXT PRIMARY KEY,
  owner_user_id TEXT NOT NULL,
  created_at TEXT
);
CREATE TABLE groups (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  description TEXT,
  rate_multiplier REAL NOT NULL DEFAULT 1.0,
  is_exclusive INTEGER NOT NULL DEFAULT 0,
  platform TEXT NOT NULL DEFAULT 'claude',
  rpm_limit INTEGER NOT NULL DEFAULT 0,
  sort_order INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'active',
  created_at TEXT,
  updated_at TEXT,
  deleted_at TEXT
);
CREATE TABLE jev_usage_events (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  request_id TEXT NOT NULL DEFAULT '',
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  key_fingerprint TEXT NOT NULL,
  http_status INTEGER,
  outcome TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  input_tokens INTEGER,
  output_tokens INTEGER,
  estimated_cost_nano_usd INTEGER,
  input_nano_usd_per_token INTEGER,
  output_nano_usd_per_token INTEGER,
  pricing_basis TEXT NOT NULL
);
CREATE TABLE jev_usage_meta (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  started_at TEXT NOT NULL
);
CREATE TABLE jev_usage_totals (
  period TEXT PRIMARY KEY,
  requests INTEGER NOT NULL DEFAULT 0,
  successful INTEGER NOT NULL DEFAULT 0,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  unknown_usage_requests INTEGER NOT NULL DEFAULT 0,
  estimated_cost_nano_usd INTEGER NOT NULL DEFAULT 0,
  unknown_cost_requests INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE notify_deliveries (
  id TEXT PRIMARY KEY,
  created_at TEXT NOT NULL,
  category TEXT NOT NULL,
  event_type TEXT NOT NULL,
  severity TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT 'all',
  fingerprint TEXT NOT NULL,
  decision TEXT NOT NULL,
  channel TEXT NOT NULL,
  merged_count INTEGER NOT NULL DEFAULT 1,
  reason TEXT,
  title TEXT,
  payload_preview TEXT,
  latency_ms INTEGER,
  error_message TEXT
);
CREATE TABLE notify_incident_state (
  fingerprint TEXT PRIMARY KEY,
  event_type TEXT NOT NULL,
  severity TEXT NOT NULL,
  platform TEXT NOT NULL DEFAULT 'all',
  state TEXT NOT NULL,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  last_sent_at TEXT,
  last_sent_value DOUBLE PRECISION,
  sent_count INTEGER NOT NULL DEFAULT 0,
  resolved_at TEXT,
  meta_json TEXT
);
CREATE TABLE "panel_users_legacy" (
  id TEXT PRIMARY KEY,
  username TEXT NOT NULL COLLATE NOCASE,
  password_hash TEXT NOT NULL,
  role TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  created_at TEXT,
  updated_at TEXT,
  last_login_at TEXT
);
CREATE TABLE proxies (
  id TEXT PRIMARY KEY,
  protocol TEXT DEFAULT 'socks5',
  host TEXT,
  port INTEGER,
  username TEXT,
  password TEXT,
  raw TEXT,
  status TEXT DEFAULT 'unknown',
  enabled INTEGER DEFAULT 1,
  bound_vm_id TEXT,
  consecutive_failures INTEGER DEFAULT 0,
  latency_ms INTEGER,
  last_probe_at TEXT,
  last_error TEXT,
  created_at TEXT
, name TEXT NOT NULL DEFAULT '', updated_at TEXT, deleted_at TEXT, owner_user_id TEXT, geo_ip TEXT, geo_country TEXT, geo_country_code TEXT, geo_region TEXT, geo_city TEXT, geo_isp TEXT, geo_timezone TEXT, geo_checked_at TEXT, geo_error TEXT, label TEXT, geo_v6_ip TEXT, geo_v6_country TEXT, geo_v6_country_code TEXT, geo_v6_region TEXT, geo_v6_city TEXT, geo_v6_isp TEXT, geo_v6_timezone TEXT, geo_v6_checked_at TEXT, geo_v6_error TEXT, domain_forward INTEGER NOT NULL DEFAULT 0, dns_disable_svcb_https INTEGER NOT NULL DEFAULT 0);
CREATE TABLE redeem_codes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  code TEXT NOT NULL UNIQUE,
  type TEXT NOT NULL DEFAULT 'balance',
  value REAL NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'unused',
  used_by TEXT,
  used_at TEXT,
  notes TEXT,
  expires_at TEXT,
  created_at TEXT
);
CREATE TABLE refusal_device_blocks (
  device_id TEXT PRIMARY KEY,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  hit_count INTEGER NOT NULL DEFAULT 0,
  source_request_id TEXT,
  fingerprint TEXT,
  reason TEXT
, subject_kind TEXT NOT NULL DEFAULT 'device', identity_value TEXT, session_id TEXT, violations INTEGER NOT NULL DEFAULT 1, expires_at TEXT);
CREATE TABLE refusal_evidence_logs (
  request_id TEXT PRIMARY KEY,
  summary_json TEXT,
  debug_json TEXT,
  attempts_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
, evidence_json TEXT);
CREATE TABLE refusal_guards (
  fingerprint TEXT PRIMARY KEY,
  model TEXT NOT NULL DEFAULT '',
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  hit_count INTEGER NOT NULL DEFAULT 0,
  source_request_id TEXT,
  error_message TEXT,
  preview TEXT
, expires_at TEXT, signature TEXT);
CREATE TABLE refusal_session_blocks (
  session_id TEXT PRIMARY KEY,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  hit_count INTEGER NOT NULL DEFAULT 0,
  source_request_id TEXT,
  account_id TEXT,
  model TEXT,
  preview TEXT,
  reason TEXT
);
CREATE TABLE request_attempts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  request_id TEXT NOT NULL,
  attempt_no INTEGER NOT NULL,
  vm_id TEXT,
  account_id TEXT,
  model TEXT,
  selection_reason TEXT,
  started_at TEXT NOT NULL,
  completed_at TEXT,
  upstream_status INTEGER,
  error_scope TEXT,
  action TEXT,
  cooldown_until INTEGER,
  downstream_committed INTEGER NOT NULL DEFAULT 0,
  terminal_state TEXT,
  usage_json TEXT,
  wait_ms INTEGER,
  ttft_ms INTEGER,
  latency_ms INTEGER
, queue_wait_ms INTEGER CHECK(queue_wait_ms >= 0), scheduling_ms INTEGER CHECK(scheduling_ms >= 0), error_code TEXT, upstream_type TEXT, error_details_json TEXT, hop_request_id TEXT, provider_run_id TEXT, provider_turn_id TEXT, provider_attempt_id INTEGER, provider_request_id TEXT, selection_notes_json TEXT);
CREATE TABLE request_log_debug (
  request_id TEXT PRIMARY KEY,
  ts TEXT NOT NULL,
  record_json TEXT NOT NULL
);
CREATE TABLE risk_device_aliases (
  alias_key TEXT PRIMARY KEY,
  device_key TEXT NOT NULL REFERENCES refusal_device_blocks(device_id) ON DELETE CASCADE
);
CREATE TABLE scheduler_node_penalties (
  node_type TEXT NOT NULL,
  node_id TEXT NOT NULL,
  model_scope TEXT NOT NULL DEFAULT '*',
  reason TEXT NOT NULL,
  cooldown_until_ms BIGINT NOT NULL,
  ladder_step INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (node_type, node_id, model_scope)
);
CREATE TABLE scheduler_pool_members (
  pool_id TEXT NOT NULL REFERENCES scheduler_pools (id) ON DELETE CASCADE,
  node_type TEXT NOT NULL,
  node_id TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  member_role TEXT NOT NULL DEFAULT 'active',
  weight_tier_override INTEGER,
  sub_weight_override INTEGER,
  member_order INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (pool_id, node_type, node_id)
);
CREATE TABLE scheduler_pools (
  id TEXT PRIMARY KEY,
  slug TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  enabled INTEGER NOT NULL DEFAULT 1,
  exclusive_members INTEGER NOT NULL DEFAULT 0,
  provider_scope TEXT NOT NULL DEFAULT 'mixed',
  plan_tags_json TEXT NOT NULL DEFAULT '[]',
  pool_role TEXT NOT NULL DEFAULT 'standard',
  sort_order INTEGER NOT NULL DEFAULT 0,
  fallback_pool_id TEXT,
  allow_cross_prompt_fallback INTEGER NOT NULL DEFAULT 0,
  intra_tier_strategy TEXT NOT NULL DEFAULT 'least_inflight_swrr',
  session_queue_max INTEGER NOT NULL DEFAULT 16,
  session_queue_timeout_ms INTEGER NOT NULL DEFAULT 60000,
  queue_wait_ms INTEGER NOT NULL DEFAULT 15000,
  queue_max INTEGER NOT NULL DEFAULT 50,
  machine_sticky_enabled INTEGER NOT NULL DEFAULT 1,
  machine_ttl_seconds INTEGER NOT NULL DEFAULT 604800,
  session_sticky_enabled INTEGER NOT NULL DEFAULT 1,
  session_ttl_seconds INTEGER NOT NULL DEFAULT 86400,
  session_busy_wait_ms INTEGER NOT NULL DEFAULT 0,
  session_overflow_policy TEXT NOT NULL DEFAULT 'spill_immediately',
  system_prompt_mode TEXT NOT NULL DEFAULT 'passthrough',
  system_prompt_preset TEXT NOT NULL DEFAULT 'official_full',
  system_prompt_text TEXT NOT NULL DEFAULT '',
  client_system_policy TEXT NOT NULL DEFAULT 'prepend_pool',
  jev_profile TEXT NOT NULL DEFAULT 'inherit_global',
  config_version BIGINT NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
, required_runtime_capabilities_json TEXT NOT NULL DEFAULT '[]');
CREATE TABLE scheduler_sticky_bindings (
  scope_kind TEXT NOT NULL,
  pool_id TEXT NOT NULL,
  model_family TEXT NOT NULL,
  identity_id TEXT NOT NULL,
  node_type TEXT NOT NULL,
  node_id TEXT NOT NULL,
  machine_id TEXT,
  stood_in INTEGER NOT NULL DEFAULT 0,
  bound_at_ms BIGINT NOT NULL,
  last_seen_ms BIGINT NOT NULL,
  expires_at_ms BIGINT NOT NULL,
  hits BIGINT NOT NULL DEFAULT 0,
  generation BIGINT NOT NULL DEFAULT 1,
  PRIMARY KEY (scope_kind, pool_id, model_family, identity_id)
);
CREATE TABLE schema_migrations (
    version TEXT PRIMARY KEY,
    name TEXT,
    checksum TEXT,
    applied_at TEXT
  );
CREATE TABLE settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT
);
CREATE TABLE slot_identities (
  slot_id TEXT PRIMARY KEY,
  raw_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  slot_seq INTEGER NOT NULL,
  slot_code TEXT NOT NULL,
  email TEXT,
  display_name TEXT,
  active INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE sticky_sessions (
  key TEXT PRIMARY KEY,
  account_id TEXT,
  vm_id TEXT,
  session_id TEXT,
  bound_at INTEGER,
  expires_at INTEGER,
  hits INTEGER DEFAULT 0
, device_id TEXT, generation INTEGER NOT NULL DEFAULT 0, slot_index INTEGER);
CREATE TABLE "usage_logs" (
  id TEXT PRIMARY KEY,
  request_id TEXT,
  created_at TEXT NOT NULL,
  log_mode TEXT,
  method TEXT,
  path TEXT,
  protocol TEXT,
  model TEXT,
  stream INTEGER,
  status INTEGER,
  duration_ms INTEGER,
  api_key_kind TEXT,
  api_key_id TEXT,
  vm_id TEXT,
  account_id TEXT,
  workspace TEXT,
  input_tokens INTEGER,
  output_tokens INTEGER,
  error_code TEXT,
  error_message TEXT,
  user_agent TEXT,
  ip_address TEXT,
  has_tools INTEGER
, via TEXT, cache_read_tokens INTEGER, cache_creation_tokens INTEGER, attempt_count INTEGER, final_state TEXT, final_account_id TEXT, cache_creation_5m_tokens INTEGER, cache_creation_1h_tokens INTEGER, requested_model TEXT, upstream_model TEXT, model_mismatch INTEGER, first_token_ms INTEGER, stop_reason TEXT, input_cost REAL, output_cost REAL, cache_read_cost REAL, cache_creation_cost REAL, total_cost REAL, pricing_model TEXT, api_key_presented TEXT, user_id TEXT, group_id INTEGER, actual_cost REAL, rate_multiplier REAL, service_tier TEXT, speed TEXT, long_context INTEGER, session_id TEXT, reasoning_effort TEXT, outbound_session_id TEXT, intercept TEXT, vm_owner_user_id TEXT, web_search_requests INTEGER NOT NULL DEFAULT 0, web_search_cost REAL, price_source TEXT, price_version TEXT, inbound_device_id TEXT, image_model TEXT, image_usage TEXT, image_input_tokens INTEGER NOT NULL DEFAULT 0, image_output_tokens INTEGER NOT NULL DEFAULT 0, image_cost REAL, first_byte_ms INTEGER, generation_ms INTEGER, jev_state TEXT, upstream_service_tier TEXT, usage_account_id TEXT, upstream_status INTEGER, upstream_400_message TEXT, upstream_type TEXT, error_details TEXT, advisor_usage TEXT, advisor_cost REAL, scheduler_session_id TEXT);
CREATE TABLE users (
  id TEXT PRIMARY KEY,
  email TEXT NOT NULL,
  username TEXT NOT NULL COLLATE NOCASE,
  password_hash TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'user',
  balance REAL NOT NULL DEFAULT 0,
  concurrency INTEGER NOT NULL DEFAULT 5,
  status TEXT NOT NULL DEFAULT 'active',
  notes TEXT NOT NULL DEFAULT '',
  last_login_at TEXT,
  last_active_at TEXT,
  created_at TEXT,
  updated_at TEXT,
  deleted_at TEXT
, vm_create_quota INTEGER NOT NULL DEFAULT 0);
CREATE TABLE vm_daily_session_creations (
  platform TEXT NOT NULL,
  account_key TEXT NOT NULL,
  day_key TEXT NOT NULL,
  session_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (platform, account_key, day_key, session_id)
);
CREATE TABLE vm_daily_session_reservations (
  lease_token TEXT PRIMARY KEY,
  platform TEXT NOT NULL,
  account_key TEXT NOT NULL,
  session_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  reserved_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE TABLE vm_pool_members (
  pool_id TEXT NOT NULL,
  vm_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (pool_id, vm_id),
  FOREIGN KEY (pool_id) REFERENCES vm_pools(id) ON DELETE CASCADE
);
CREATE TABLE vm_pools (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL COLLATE NOCASE,
  enabled INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE vms (
  id TEXT PRIMARY KEY,
  name TEXT,
  status TEXT,
  schedulable INTEGER DEFAULT 1,
  email TEXT,
  account_uuid TEXT,
  org_uuid TEXT,
  access_token TEXT,
  refresh_token TEXT,
  session_key TEXT,
  oauth_expires_at TEXT,
  oauth_source TEXT,
  proxy_id TEXT,
  claude_code_version TEXT,
  timezone TEXT,
  locale TEXT,
  vm_json TEXT NOT NULL,
  encrypted INTEGER DEFAULT 0,
  file_mtime_ms INTEGER,
  synced_at TEXT,
  created_at TEXT,
  updated_at TEXT
, owner_user_id TEXT, origin TEXT NOT NULL DEFAULT 'platform');
CREATE INDEX crag_shop_orders_activation_due ON crag_shop_orders(activation_next_at, order_id)
  WHERE activation_vm_id IS NOT NULL AND activation_next_at IS NOT NULL;
CREATE INDEX crag_shop_orders_owner_recent ON crag_shop_orders(owner, reserved_at DESC, order_id DESC);
CREATE INDEX idx_account_groups_group ON account_groups(group_id);
CREATE INDEX idx_account_groups_priority ON account_groups(priority);
CREATE INDEX idx_account_runtime_cooldown ON "account_runtime_states_legacy"(cooldown_until);
CREATE INDEX idx_account_runtime_vm ON "account_runtime_states_legacy"(vm_id);
CREATE INDEX idx_account_runtime_vm_new ON account_runtime(vm_id);
CREATE INDEX idx_accounts_deleted_at ON accounts(deleted_at);
CREATE INDEX idx_accounts_priority ON accounts(priority);
CREATE INDEX idx_accounts_schedulable ON accounts(schedulable);
CREATE INDEX idx_accounts_status ON accounts(status);
CREATE INDEX idx_accounts_type ON accounts(type);
CREATE INDEX idx_alloc_account_at ON account_allocations(account_id, at DESC);
CREATE INDEX idx_api_endpoint_keys_ep ON api_endpoint_keys(endpoint_id);
CREATE INDEX idx_api_endpoint_models_ep ON api_endpoint_models(endpoint_id);
CREATE INDEX idx_api_endpoints_owner ON api_endpoints(owner_user_id);
CREATE INDEX idx_api_keys_deleted_at ON api_keys(deleted_at);
CREATE INDEX idx_api_keys_expires ON api_keys(expires_at);
CREATE INDEX idx_api_keys_group ON api_keys(group_id);
CREATE UNIQUE INDEX idx_api_keys_key_hash ON api_keys(key_hash) WHERE key_hash IS NOT NULL;
CREATE INDEX idx_api_keys_owner_id ON api_keys(owner_id);
CREATE INDEX idx_api_keys_permission_tier ON api_keys(permission_tier);
CREATE INDEX idx_api_keys_status ON api_keys(status);
CREATE INDEX idx_api_keys_user ON api_keys(user_id);
CREATE UNIQUE INDEX idx_cluster_nodes_endpoint
  ON cluster_nodes (host, port, username);
CREATE INDEX idx_codex_slot_runtime_limited
  ON codex_slot_runtime (limited_until_ms)
  WHERE limited_until_ms IS NOT NULL;
CREATE INDEX idx_codex_slot_runtime_temp_unsched
  ON codex_slot_runtime (temp_unschedulable_until_ms)
  WHERE temp_unschedulable_until_ms IS NOT NULL;
CREATE INDEX idx_cred_ev_created
  ON credential_lifecycle_events (created_at DESC);
CREATE INDEX idx_cred_ev_lifecycle
  ON credential_lifecycle_events (lifecycle_id, created_at DESC);
CREATE INDEX idx_cred_ev_owner_created
  ON credential_lifecycle_events (owner_user_id, created_at DESC);
CREATE INDEX idx_cred_ev_slot
  ON credential_lifecycle_events (slot_id, created_at DESC);
CREATE INDEX idx_cred_ev_type_created
  ON credential_lifecycle_events (event_type, created_at DESC);
CREATE INDEX idx_cred_lc_email
  ON credential_lifecycles (email);
CREATE INDEX idx_cred_lc_key_loaded
  ON credential_lifecycles (credential_key, loaded_at DESC);
CREATE INDEX idx_cred_lc_loaded_at
  ON credential_lifecycles (loaded_at DESC);
CREATE INDEX idx_cred_lc_owner_loaded
  ON credential_lifecycles (owner_user_id, loaded_at DESC);
CREATE INDEX idx_cred_lc_provider_status
  ON credential_lifecycles (provider, status);
CREATE INDEX idx_cred_lc_slot_status
  ON credential_lifecycles (slot_id, status, loaded_at DESC);
CREATE INDEX idx_cred_lc_status_ended
  ON credential_lifecycles (status, ended_at DESC);
CREATE INDEX idx_evidence_files_account_created
  ON evidence_files (account_id, created_at);
CREATE INDEX idx_evidence_files_pinned_until
  ON evidence_files (pinned_until);
CREATE INDEX idx_evidence_files_request
  ON evidence_files (request_id);
CREATE INDEX idx_evidence_files_session_kind
  ON evidence_files (session_key, kind);
CREATE INDEX idx_evidence_files_vm_created
  ON evidence_files (vm_id, created_at);
CREATE INDEX idx_gemini_env_owners_user ON gemini_environment_owners(owner_user_id);
CREATE INDEX idx_groups_deleted_at ON groups(deleted_at);
CREATE UNIQUE INDEX idx_groups_name_active
  ON groups(name) WHERE deleted_at IS NULL;
CREATE INDEX idx_groups_status ON groups(status);
CREATE INDEX idx_jev_usage_key_recent ON jev_usage_events(key_fingerprint, created_at DESC, id DESC);
CREATE INDEX idx_jev_usage_recent ON jev_usage_events(created_at DESC, id DESC);
CREATE INDEX idx_key_pool_bindings_pool ON api_key_pool_bindings (pool_id);
CREATE INDEX idx_notify_deliv_created
  ON notify_deliveries (created_at DESC);
CREATE INDEX idx_notify_deliv_decision
  ON notify_deliveries (decision, created_at DESC);
CREATE INDEX idx_notify_incident_state
  ON notify_incident_state (state, last_seen_at DESC);
CREATE UNIQUE INDEX idx_panel_users_username ON "panel_users_legacy"(username);
CREATE INDEX idx_proxies_deleted_at ON proxies(deleted_at);
CREATE INDEX idx_proxies_owner ON proxies(owner_user_id);
CREATE INDEX idx_proxies_status ON proxies(status);
CREATE INDEX idx_redeem_codes_status ON redeem_codes(status);
CREATE INDEX idx_redeem_codes_used_by ON redeem_codes(used_by);
CREATE INDEX idx_refusal_device_blocks_expires
  ON refusal_device_blocks (expires_at)
  WHERE expires_at IS NOT NULL;
CREATE INDEX idx_refusal_device_last_seen ON refusal_device_blocks(last_seen_at);
CREATE INDEX idx_refusal_evidence_updated
  ON refusal_evidence_logs (updated_at DESC);
CREATE INDEX idx_refusal_guards_expires
  ON refusal_guards (expires_at)
  WHERE expires_at IS NOT NULL;
CREATE INDEX idx_refusal_guards_last_seen ON refusal_guards(last_seen_at);
CREATE INDEX idx_refusal_session_last_seen ON refusal_session_blocks(last_seen_at);
CREATE INDEX idx_reqdbg_ts ON request_log_debug(ts DESC);
CREATE INDEX idx_reqlog_account ON "usage_logs"(account_id, created_at DESC);
CREATE INDEX idx_reqlog_cost_ts ON "usage_logs"(created_at DESC);
CREATE INDEX idx_reqlog_key ON "usage_logs"(api_key_id, created_at DESC);
CREATE UNIQUE INDEX idx_reqlog_reqid ON "usage_logs"(request_id);
CREATE INDEX idx_reqlog_requested_model ON "usage_logs"(requested_model);
CREATE INDEX idx_reqlog_status ON "usage_logs"(status, created_at DESC);
CREATE INDEX idx_reqlog_ts ON "usage_logs"(created_at DESC);
CREATE INDEX idx_reqlog_vm ON "usage_logs"(vm_id, created_at DESC);
CREATE INDEX idx_request_attempt_account ON request_attempts(account_id, started_at DESC);
CREATE INDEX idx_request_attempt_request ON request_attempts(request_id, attempt_no);
CREATE UNIQUE INDEX idx_request_attempt_unique ON request_attempts(request_id, attempt_no);
CREATE INDEX idx_risk_device_aliases_device ON risk_device_aliases(device_key);
CREATE INDEX idx_sched_pool_members_node ON scheduler_pool_members (node_type, node_id);
CREATE UNIQUE INDEX idx_sched_pools_name ON scheduler_pools (LOWER(name));
CREATE UNIQUE INDEX idx_sched_pools_slug ON scheduler_pools (LOWER(slug));
CREATE INDEX idx_sched_sticky_expires ON scheduler_sticky_bindings (expires_at_ms);
CREATE INDEX idx_sched_sticky_node ON scheduler_sticky_bindings (node_type, node_id);
CREATE INDEX idx_slot_identities_code
  ON slot_identities (slot_code);
CREATE INDEX idx_slot_identities_provider_active
  ON slot_identities (provider, active, slot_seq);
CREATE INDEX idx_slot_identities_raw_id
  ON slot_identities (raw_id);
CREATE INDEX idx_sticky_device ON sticky_sessions(device_id);
CREATE INDEX idx_sticky_expires ON sticky_sessions(expires_at);
CREATE INDEX idx_usage_logs_group_created ON usage_logs(group_id, created_at);
CREATE INDEX idx_usage_logs_inbound_device ON usage_logs(inbound_device_id, created_at);
CREATE INDEX idx_usage_logs_outbound_session_created ON usage_logs(outbound_session_id, created_at);
CREATE INDEX idx_usage_logs_request_id ON usage_logs(request_id);
CREATE INDEX idx_usage_logs_scheduler_session_created
  ON usage_logs (scheduler_session_id, created_at)
  WHERE scheduler_session_id IS NOT NULL;
CREATE INDEX idx_usage_logs_session_created ON usage_logs(session_id, created_at);
CREATE INDEX idx_usage_logs_upstream_risk
  ON usage_logs (created_at DESC, id DESC)
  WHERE upstream_status IN (400, 401, 403, 422);
CREATE INDEX idx_usage_logs_user_created ON usage_logs(user_id, created_at);
CREATE INDEX idx_usage_logs_vm_owner ON usage_logs(vm_owner_user_id, created_at);
CREATE INDEX idx_users_deleted_at ON users(deleted_at);
CREATE UNIQUE INDEX idx_users_email_active
  ON users(email) WHERE deleted_at IS NULL;
CREATE INDEX idx_users_status ON users(status);
CREATE UNIQUE INDEX idx_users_username_active
  ON users(username) WHERE deleted_at IS NULL;
CREATE INDEX idx_vm_daily_session_creations_created
  ON vm_daily_session_creations (platform, created_at);
CREATE INDEX idx_vm_daily_session_creations_session
  ON vm_daily_session_creations (platform, account_key, session_id);
CREATE INDEX idx_vm_daily_session_reservations_account
  ON vm_daily_session_reservations (platform, account_key, expires_at);
CREATE UNIQUE INDEX idx_vm_pool_members_vm ON vm_pool_members(vm_id);
CREATE UNIQUE INDEX idx_vm_pools_name ON vm_pools(name);
CREATE INDEX idx_vms_account ON vms(account_uuid);
CREATE INDEX idx_vms_origin ON vms(origin);
CREATE INDEX idx_vms_owner ON vms(owner_user_id);

INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('001', '001_init.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('002', '002_request_log_crs.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('003', '003_pool_runtime.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('004', '004_api_key_hash.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('005', '005_protocol_usage_alignment.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('006', '006_official_billing.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('007', '007_panel_users.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('008', '008_account_concurrency_override.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('009', '009_api_category.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('010', '010_api_endpoint_kind.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('011', '011_account_rpm.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('012', '012_api_key_secret.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('013', '013_request_log_presented_key.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('014', '014_users_groups.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('015', '015_api_keys_sub2api.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('016', '016_accounts_merge_runtime.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('017', '017_usage_logs.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('018', '018_proxies_sub2api.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('019', '019_resource_owner.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('020', '020_refusal_guards.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('021', '021_proxy_geo.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('022', '022_refusal_guard_expiry.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('023', '023_sticky_device_id.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('024', '024_unit_circuit_sticky_generation.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('025', '025_usage_logs_pricing_tier.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('026', '026_cluster_nodes.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('027', '027_usage_logs_session_effort.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('028', '028_proxy_label.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('029', '029_usage_logs_outbound_session.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('030', '030_refusal_near.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('031', '031_usage_logs_intercept.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('032', '032_api_key_group_type.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('033', '033_proxy_geo_v6.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('034', '034_vm_pools.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('035', '035_proxy_domain_forward.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('036', '036_usage_logs_vm_owner.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('037', '037_usage_logs_billing_normalize.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('038', '038_api_endpoint_proxy.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('039', '039_cluster_node_direct_links.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('040', '040_cluster_node_platform.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('041', '041_usage_logs_inbound_device.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('042', '042_usage_logs_image_generation.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('043', '043_usage_logs_stream_timing.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('044', '044_usage_logs_jev_state.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('045', '045_jev_usage.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('046', '046_request_attempt_scheduler_timing.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('047', '047_usage_logs_upstream_service_tier.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('048', '048_api_endpoint_risk_review.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('049', '049_api_key_endpoint.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('054', '054_api_keys_allowed_models.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('055', '055_account_lifetime_usage.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('056', '056_crag_shop_orders.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('057', '057_crag_shop_commerce.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('058', '058_crag_shop_activation.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('059', '059_risk_audit_bans.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('060', '060_crag_shop_order_dispatch.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('061', '061_refusal_session_blocks.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('062', '062_crag_shop_order_closed.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('063', '063_api_endpoint_body_policy.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('064', '064_proxy_dns_disable_svcb_https.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('065', '065_crag_shop_redemption.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('066', '066_crag_shop_device_host.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('067', '067_crag_shop_activation_error.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('068', '068_multi_tier_key_permissions.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('069', '069_log_error_details_and_hop_correlation.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('070', '070_usage_logs_advisor_billing.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('071', '071_scheduler_center.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('072', '072_scheduler_pool_prompt_default.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('073', '073_api_endpoint_body_policy_default.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('074', '074_codex_slot_runtime.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('075', '075_scheduler_pool_required_capabilities.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('076', '076_optimize_risk_indexes.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('077', '077_vm_daily_session_creations.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('078', '078_slot_identities_and_credential_lifecycles.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('079', '079_refusal_evidence_logs.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('080', '080_notify_audit.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('081', '081_usage_logs_scheduler_session.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('082', '082_evidence_files.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('083', '083_usage_logs_scheduler_session_index.sql', '2026-01-01T00:00:00.000Z');
INSERT OR IGNORE INTO schema_migrations (version, name, applied_at) VALUES ('084', '084_credential_lifecycle_events_and_meta.sql', '2026-01-01T00:00:00.000Z');

INSERT OR IGNORE INTO "groups" ("id", "name", "description", "rate_multiplier", "is_exclusive", "platform", "rpm_limit", "sort_order", "status", "created_at", "updated_at", "deleted_at") VALUES (1, 'coding', 'Coding pool (default)', 1, 0, 'claude', 0, 0, 'active', '2026-12-06T20:06:46.746Z', '2026-12-06T20:06:46.746Z', NULL);
INSERT OR IGNORE INTO "groups" ("id", "name", "description", "rate_multiplier", "is_exclusive", "platform", "rpm_limit", "sort_order", "status", "created_at", "updated_at", "deleted_at") VALUES (2, 'other', 'Other traffic', 1, 0, 'claude', 0, 1, 'active', '2026-12-06T20:06:46.746Z', '2026-12-06T20:06:46.746Z', NULL);
INSERT OR IGNORE INTO "jev_usage_meta" ("id", "started_at") VALUES (1, '2026-12-06T20:06:46.834Z');
