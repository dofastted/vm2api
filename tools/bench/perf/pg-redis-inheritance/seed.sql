-- Deterministic smoke-scale benchmark seed for vm2api PG/Redis inheritance audit §5.
-- Fixed seed: 1219 (PostgreSQL setseed expects [-1, 1] -> 0.1219).
-- Fixed time anchor: 2026-12-19T12:00:00.000Z.
-- Usage:
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f tools/bench/perf/pg-redis-inheritance/seed.sql

BEGIN;

SELECT setseed(0.1219);

TRUNCATE TABLE
  refusal_evidence_logs,
  request_log_debug,
  request_attempts,
  usage_logs,
  api_key_pool_bindings,
  scheduler_pools,
  api_keys,
  refusal_device_blocks,
  refusal_session_blocks,
  refusal_guards,
  policy_device_cooldowns,
  risk_dynamic_rules,
  panel_sessions
CASCADE;

DELETE FROM users WHERE id LIKE 'perf-user-%';

-- 1. 500 synthetic panel users (plus 1 admin user created via panel login/bootstrap or SQL).
INSERT INTO users (
  id, email, username, password_hash, role, balance, concurrency,
  status, notes, created_at, updated_at, vm_create_quota
)
SELECT
  'perf-user-' || lpad(g::text, 4, '0'),
  'perf-user-' || lpad(g::text, 4, '0') || '@perf.local',
  'perf_user_' || lpad(g::text, 4, '0'),
  'scrypt$perf_placeholder_hash_not_for_login',
  CASE WHEN g = 1 THEN 'admin' ELSE 'user' END,
  100.0,
  10,
  'active',
  '',
  '2026-11-19T00:00:00.000Z',
  '2026-12-19T00:00:00.000Z',
  5
FROM generate_series(1, 500) AS g
ON CONFLICT (id) DO NOTHING;

-- 2. 50 scheduler pools.
INSERT INTO scheduler_pools (
  id, slug, name, description, enabled, provider_scope,
  created_at, updated_at
)
SELECT
  'perf-pool-' || lpad(g::text, 3, '0'),
  'perf-pool-' || lpad(g::text, 3, '0'),
  'Perf Pool ' || g,
  'Deterministic benchmark pool',
  1,
  'mixed',
  '2026-11-19T00:00:00.000Z',
  '2026-12-19T00:00:00.000Z'
FROM generate_series(1, 50) AS g;

-- 3. 5,000 API keys (500 owned by perf-user-0001 / admin, 4,500 distributed across other users;
--    plus 200 unowned platform keys visible to master key).
INSERT INTO api_keys (
  id, name, key, status, max_concurrency, created_at, updated_at,
  key_hash, key_prefix, key_suffix, user_id, default_pool_id, pool_binding_mode
)
SELECT
  'perf-key-' || lpad(g::text, 5, '0'),
  'Perf Key ' || g,
  'sk-perf-seed-' || lpad(g::text, 5, '0'),
  CASE WHEN g % 20 = 0 THEN 'disabled' ELSE 'active' END,
  10,
  '2026-11-20T00:00:00.000Z',
  '2026-12-19T00:00:00.000Z',
  md5('perf-key-hash-' || g::text),
  'sk-perf',
  lpad((g % 10000)::text, 4, '0'),
  CASE
    WHEN g <= 200 THEN NULL
    WHEN g <= 700 THEN 'perf-user-0001'
    ELSE 'perf-user-' || lpad(((g % 499) + 2)::text, 4, '0')
  END,
  'perf-pool-' || lpad(((g % 50) + 1)::text, 3, '0'),
  'legacy_scope'
FROM generate_series(1, 5000) AS g;

INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at)
SELECT
  'perf-key-' || lpad(g::text, 5, '0'),
  'perf-pool-' || lpad(((g % 50) + 1)::text, 3, '0'),
  1,
  '2026-11-20T00:00:00.000Z'
FROM generate_series(1, 5000) AS g;

-- 4. 100,000 usage_logs rows (~30 days ending at 2026-12-19T12:00:00.000Z),
--    with 80% hot models/accounts, 5% errors (~2% risk-eligible), and some same-ms rows.
INSERT INTO usage_logs (
  id, request_id, created_at, log_mode, method, path, protocol,
  model, requested_model, stream, status, upstream_status, duration_ms,
  api_key_kind, api_key_id, user_id, vm_id, account_id, final_account_id,
  attempt_count, via, final_state, stop_reason, error_code, error_message,
  inbound_device_id, session_id, input_tokens, output_tokens, total_cost, actual_cost
)
SELECT
  'perf-ul-' || lpad(g::text, 6, '0'),
  'perf-req-' || lpad(g::text, 6, '0'),
  to_char(
    (TIMESTAMPTZ '2026-12-19T12:00:00.000Z'
      - make_interval(secs => ((g - 1) / 3) * 25.92)) AT TIME ZONE 'UTC',
    'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'
  ),
  'normal',
  'POST',
  '/v1/messages',
  'anthropic',
  CASE
    WHEN g % 10 < 8 THEN 'claude-sonnet-4-6'
    WHEN g % 10 = 8 THEN 'claude-opus-4-6'
    ELSE 'gpt-5.4'
  END,
  CASE
    WHEN g % 10 < 8 THEN 'claude-sonnet-4-6'
    WHEN g % 10 = 8 THEN 'claude-opus-4-6'
    ELSE 'gpt-5.4'
  END,
  1,
  CASE WHEN g % 20 = 0 THEN 400 ELSE 200 END,
  CASE WHEN g % 20 = 0 THEN 400 ELSE 200 END,
  120 + (g % 800),
  'managed',
  'perf-key-' || lpad(((g % 5000) + 1)::text, 5, '0'),
  CASE
    WHEN g % 5000 < 200 THEN NULL
    WHEN g % 5000 < 700 THEN 'perf-user-0001'
    ELSE 'perf-user-' || lpad((((g % 5000) % 499) + 2)::text, 4, '0')
  END,
  'vm-sim-' || lpad(((g % 20) + 1)::text, 2, '0'),
  'acct-' || lpad(((g % 50) + 1)::text, 3, '0'),
  'acct-' || lpad(((g % 50) + 1)::text, 3, '0'),
  1,
  CASE
    WHEN g % 100 = 0 THEN 'hard-regex'
    WHEN g % 100 = 20 THEN 'refusal-guard'
    ELSE 'vm-worker'
  END,
  CASE
    WHEN g % 100 = 0 THEN 'policy_blocked'
    WHEN g % 100 = 20 THEN 'refusal_guard'
    WHEN g % 20 = 0 THEN 'upstream_error'
    ELSE 'ok'
  END,
  CASE WHEN g % 100 = 20 THEN 'refusal' ELSE 'end_turn' END,
  CASE
    WHEN g % 100 = 0 THEN 'policy_blocked'
    WHEN g % 100 = 20 THEN 'refusal_guard'
    ELSE NULL
  END,
  CASE
    WHEN g % 100 = 0 THEN '请求被协议拦截: hard_regex (rule_perf_' || ((g % 10) + 1) || ')'
    WHEN g % 100 = 20 THEN 'Refusal guard blocked request'
    ELSE NULL
  END,
  'dev-perf-' || lpad(((g % 300) + 1)::text, 4, '0'),
  'sess-perf-' || lpad(((g % 500) + 1)::text, 4, '0'),
  500 + (g % 2000),
  200 + (g % 800),
  0.005,
  0.005
FROM generate_series(1, 100000) AS g;

-- 5. ~1% request_log_debug (1,000 rows, intentionally omitting req-perf-missing-debug-1).
INSERT INTO request_log_debug (request_id, ts, record_json)
SELECT
  'perf-req-' || lpad((g * 100)::text, 6, '0'),
  '2026-12-19T11:00:00.000Z',
  json_build_object(
    'request_id', 'perf-req-' || lpad((g * 100)::text, 6, '0'),
    'status', 200,
    'model', 'claude-sonnet-4-6'
  )::text
FROM generate_series(1, 1000) AS g;

-- 6. ~0.5% refusal_evidence_logs (500 rows + deterministic missing-debug target).
INSERT INTO refusal_evidence_logs (
  request_id, summary_json, debug_json, attempts_json, created_at, updated_at
)
SELECT
  'perf-req-' || lpad((g * 20)::text, 6, '0'),
  json_build_object(
    'id', 'perf-ul-' || lpad((g * 20)::text, 6, '0'),
    'request_id', 'perf-req-' || lpad((g * 20)::text, 6, '0'),
    'created_at', '2026-12-19T11:30:00.000Z',
    'status', 400,
    'via', 'refusal-guard',
    'api_key_id', 'perf-key-00201',
    'user_id', 'perf-user-0001'
  )::text,
  json_build_object(
    'request_id', 'perf-req-' || lpad((g * 20)::text, 6, '0'),
    'status', 400,
    'via', 'refusal-guard',
    'preview', 'Synthetic refusal evidence preview #' || g
  )::text,
  '[{"attempt_no":1,"status":400}]',
  '2026-12-19T11:30:00.000Z',
  '2026-12-19T11:30:00.000Z'
FROM generate_series(1, 500) AS g
ON CONFLICT (request_id) DO NOTHING;

-- Deterministic missing-debug request: absent from request_log_debug, present in refusal_evidence_logs.
INSERT INTO refusal_evidence_logs (
  request_id, summary_json, debug_json, attempts_json, created_at, updated_at
) VALUES (
  'req-perf-missing-debug-1',
  '{"id":"ul-perf-missing-debug-1","request_id":"req-perf-missing-debug-1","created_at":"2026-12-19T11:55:00.000Z","status":400,"upstream_status":400,"via":"refusal-guard","final_state":"refusal_guard","api_key_id":"perf-key-00201","user_id":"perf-user-0001"}',
  '{"request_id":"req-perf-missing-debug-1","created_at":"2026-12-19T11:55:00.000Z","status":400,"via":"refusal-guard","api_key_id":"perf-key-00201","preview":"Missing debug row recovered from refusal_evidence_logs"}',
  '[{"request_id":"req-perf-missing-debug-1","attempt_no":1,"status":400}]',
  '2026-12-19T11:55:00.000Z',
  '2026-12-19T11:55:00.000Z'
);

-- 7. Risk ban / guard rows for aggregated-logs enrichment (and pin req-perf-missing-debug-1
--    so startup orphan pruning retains its refusal_evidence_logs row).
INSERT INTO refusal_device_blocks (
  device_id, first_seen_at, last_seen_at, hit_count,
  source_request_id, reason, subject_kind, identity_value, violations
)
SELECT
  'dev-perf-' || lpad(g::text, 4, '0'),
  '2026-12-19T01:00:00.000Z',
  '2026-12-19T11:50:00.000Z',
  3,
  CASE WHEN g = 1 THEN 'req-perf-missing-debug-1' ELSE 'perf-req-' || lpad((g * 100)::text, 6, '0') END,
  'synthetic perf ban',
  'device',
  'dev-perf-' || lpad(g::text, 4, '0'),
  2
FROM generate_series(1, 50) AS g;

-- 8. Disable scheduled full-DB backup dumps during benchmarks so backup-scheduler
--    does not inject vm2api_dump_cur / information_schema traffic into pg_stat_statements.
INSERT INTO settings (key, value, updated_at)
VALUES (
  'backup_schedule',
  '{"enabled":false,"interval_hours":24,"retention":7}',
  '2026-12-19T12:00:00.000Z'
)
ON CONFLICT (key) DO UPDATE
SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at;

COMMIT;

ANALYZE;
