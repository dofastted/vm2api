import test from 'node:test'
import assert from 'node:assert/strict'
import {
  classifyRequestError,
  collectErrors,
  enrichLogRow,
  excludeErrorClassSql,
  resolveMutedErrorClasses,
} from '../../src/lib/admin/error-class.mjs'

test('classifyRequestError maps known codes and statuses', () => {
  assert.equal(classifyRequestError({ status: 200 }), null)
  assert.equal(classifyRequestError({ status: 503, error_code: 'server_overloaded' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 429, error_code: 'upstream_rate_limit' }).error_class, 'rate_limit')
  assert.equal(classifyRequestError({ status: 400, error_code: 'invalid_json' }).error_class, 'request')
  assert.equal(classifyRequestError({ status: 400, error_code: 'api_key_model_not_allowed' }).error_class, 'request')
  assert.equal(
    classifyRequestError({ status: 400, error_message: 'thinking signature invalid' }).error_class,
    'signature',
  )
  assert.equal(classifyRequestError({ status: 401, error_code: 'invalid_api_key' }).error_class, 'auth')
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'auth_failed',
      error_message: 'missing or invalid credentials',
    }).error_class,
    'auth',
  )
  assert.equal(
    classifyRequestError({
      status: 401,
      error_message: 'Invalid credentials',
    }).error_class,
    'auth',
  )
  assert.equal(classifyRequestError({ status: 403, error_code: 'api_key_expired' }).error_class, 'auth')
  assert.equal(classifyRequestError({ status: 403, error_code: 'distill_blocked' }).error_class, 'distill')
  assert.equal(classifyRequestError({ status: 400, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 403, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 500, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 503, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 401, error_code: 'upstream_auth_error' }).error_class, 'credential')
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'upstream_auth_error',
      error_message: 'OAuth access token has been revoked',
      vm_id: 'vm-05',
    }).error_class,
    'credential',
  )
  assert.equal(classifyRequestError({ status: 504, error_code: 'upstream_timeout' }).error_class, 'timeout')
  assert.equal(classifyRequestError({ status: 503, error_code: 'slot_busy' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 503, error_code: 'wrap_connection_error' }).error_class, 'other')
  assert.equal(classifyRequestError({ status: 503 }).error_class, 'unavailable')
  assert.equal(classifyRequestError({ status: 529 }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 503, error_code: 'kernel_unavailable' }).error_class, 'other')
  assert.equal(classifyRequestError({ status: 529, error_code: 'pool_overload_cooldown' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 429, error_code: 'pool_rate_limited' }).error_class, 'rate_limit')
  assert.equal(classifyRequestError({ status: 403, error_message: 'Just a moment Cloudflare' }).error_class, 'proxy')
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'Invalid `signature` in thinking block',
    }).error_class,
    'signature',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message:
        'API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy',
    }).error_class,
    'refusal',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'HTTP 400: Third-party apps now draw from your extra usage, not your plan limits.',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'refusal_guard',
      error_message:
        'Third-party apps now draw from your extra usage, not your plan limits. Add more at claude.ai/settings/usage and keep going.',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'third_party_client',
      error_message: 'Anthropic 将此请求识别为第三方客户端',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 503,
      error_code: 'upstream_error',
      error_message: 'no third-party apps allowed on this subscription',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'max_tokens: 1 is too small',
    }).error_class,
    'request',
  )
  for (const row of [
    {
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'tools.0.advisor_20260301.input_schema: Extra inputs are not permitted',
    },
    {
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message:
        "tools.0: Input tag 'advisor_20260301' found using 'type' does not match any of the expected tags: 'bash_20250124'",
    },
    {
      status: 400,
      error_code: 'gateway_protocol_error',
      error_message: 'synthetic protocol mismatch',
    },
  ]) {
    const cls = classifyRequestError(row)
    assert.equal(cls.error_class, 'gateway_protocol', row.error_message)
    assert.equal(cls.error_owner, 'platform', row.error_message)
  }
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'upstream_auth_error',
      vm_id: 'slot',
      error_message: 'Usage Policy quoted inside an auth failure',
    }).error_class,
    'credential',
  )
  assert.equal(
    classifyRequestError({
      status: 503,
      error_code: 'upstream_error',
      error_message: '服务器负载过高稍后重试',
    }).error_class,
    'overloaded',
  )
  assert.equal(classifyRequestError({ status: 200, error_code: 'client_cancelled' }), null)
  assert.equal(classifyRequestError({ status: 499, error_code: 'client_cancelled' }), null)
  assert.equal(classifyRequestError({ status: 502, error_code: 'ECONNRESET' }).error_class, 'timeout')
  assert.equal(classifyRequestError({ status: 200, error_code: 'stream_incomplete' }), null)
  assert.equal(classifyRequestError({ status: 200, error_message: 'stream first-byte timeout' }), null)
})

test('session admission failures are platform errors, not provider timeouts or rate limits', () => {
  for (const code of [
    'session_busy',
    'session_in_flight',
    'session_queue_full',
    'session_queue_timeout',
    'session_node_busy',
  ]) {
    for (const status of [429, 529]) {
      const cls = classifyRequestError({ status, error_code: code, error_message: 'session_queue_timeout' })
      assert.equal(cls.error_class, 'other', `${code}@${status}`)
      assert.equal(cls.error_owner, 'platform', `${code}@${status}`)
      assert.equal(cls.error_code, code)
    }
  }
  const detail = classifyRequestError({
    status: 429,
    error_code: 'http_429',
    error_details: { sub_category: 'session_queue_timeout' },
  })
  assert.equal(detail.error_class, 'other')
  assert.equal(detail.error_owner, 'platform')
})

test('provider timeout and rate-limit classifications remain unchanged', () => {
  for (const [row, expectedClass] of [
    [{ status: 504, error_code: 'upstream_timeout', error_message: 'upstream timeout' }, 'timeout'],
    [{ status: 429, error_code: 'upstream_rate_limit' }, 'rate_limit'],
    [{ status: 504 }, 'timeout'],
    [{ status: 429 }, 'rate_limit'],
    [{ status: 529, error_code: 'provider_overloaded' }, 'overloaded'],
  ]) {
    const cls = classifyRequestError(row)
    assert.equal(cls.error_class, expectedClass)
    assert.equal(cls.error_owner, 'provider')
  }
})

test('error collection keeps session and key concurrency failures out of provider buckets', () => {
  const bag = collectErrors([
    { status: 529, error_code: 'session_busy', error_message: 'session_queue_timeout' },
    { status: 429, error_code: 'session_queue_timeout' },
    { status: 429, error_code: 'api_key_concurrency_limit', error_message: 'API key concurrency limit (2)' },
  ])
  assert.equal(bag.total, 3)
  assert.deepEqual(
    bag.by_class.map(({ id, owner, count }) => ({ id, owner, count })),
    [
      { id: 'other', owner: 'platform', count: 2 },
      { id: 'quota', owner: 'platform', count: 1 },
    ],
  )
})

test('collectErrors groups by class and code', () => {
  const bag = collectErrors([
    {
      ts: '2026-08-20T01:00:00Z',
      request_id: 'a',
      status: 503,
      error_code: 'server_overloaded',
      error_message: '负载过高',
    },
    {
      ts: '2026-08-20T01:01:00Z',
      request_id: 'b',
      status: 503,
      error_code: 'server_overloaded',
      error_message: '负载过高',
    },
    { ts: '2026-08-20T01:02:00Z', request_id: 'c', status: 429, error_code: 'upstream_rate_limit' },
    { ts: '2026-08-20T01:03:00Z', request_id: 'd', status: 200 },
  ])
  assert.equal(bag.total, 3)
  assert.equal(bag.by_class[0].id, 'overloaded')
  assert.equal(bag.by_class[0].count, 2)
  assert.equal(bag.by_code[0].error_code, 'server_overloaded')
  assert.equal(bag.recent.length, 3)
  assert.equal(enrichLogRow({ status: 503, error_code: 'server_overloaded' }).error_label, '过载排队')
})

test('resolveMutedErrorClasses defaults to auth and accepts an empty list', () => {
  assert.deepEqual(resolveMutedErrorClasses(null), ['auth'])
  assert.deepEqual(resolveMutedErrorClasses(undefined), ['auth'])
  assert.deepEqual(resolveMutedErrorClasses([]), [])
  assert.deepEqual(resolveMutedErrorClasses(['auth', 'nope']), ['auth'])
})

test('excludeErrorClassSql hides ingress auth without dropping oauth credential 401s', () => {
  const sql = excludeErrorClassSql('auth')
  assert.match(sql, /invalid_api_key/)
  assert.match(sql, /NOT \(/)
  assert.match(sql, /IFNULL\(error_code/)
  assert.match(sql, /upstream_auth_error/)
})

test('default auth mute keeps policy 403s that already name a non-auth class', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(':memory:')
  db.exec('CREATE TABLE logs (status INTEGER, error_code TEXT, vm_id TEXT)')
  const insert = db.prepare('INSERT INTO logs VALUES (?, ?, ?)')
  for (const row of [
    [401, 'invalid_api_key', null],
    [403, null, null],
    [403, 'claude_code_only', null],
    [403, 'key_group_mismatch', null],
    [403, 'distill_blocked', null],
    [401, 'upstream_auth_error', null],
  ]) {
    insert.run(...row)
  }
  const kept = db
    .prepare(`SELECT error_code FROM logs WHERE ${excludeErrorClassSql('auth')}`)
    .all()
    .map((r) => r.error_code)
  assert.deepEqual(kept.sort(), ['claude_code_only', 'distill_blocked', 'key_group_mismatch', 'upstream_auth_error'])
})

test('Requirement 4: 503 sub-categories and client 429 overload rewrites classify accurately', () => {
  for (const [code, expectedClass] of [
    ['continuation_storage_error', 'other'],
    ['tool_grant_storage_error', 'other'],
    ['storage_unavailable', 'other'],
    ['worker_process_exit', 'other'],
    ['scheduler_unavailable', 'other'],
    ['provider_overloaded', 'overloaded'],
    ['runtime_queue_full', 'overloaded'],
    ['runtime_queue_timeout', 'overloaded'],
    ['upstream_server_error', 'upstream'],
    ['no_available_account', 'unavailable'],
  ]) {
    assert.equal(classifyRequestError({ status: 429, error_code: code }).error_class, expectedClass, code)
    assert.equal(classifyRequestError({ status: 503, error_code: code }).error_class, expectedClass, `${code}@503`)
  }
  assert.equal(classifyRequestError({ status: 429, error_message: '负载过高稍后重试' }).error_class, 'overloaded')
  assert.equal(
    classifyRequestError({
      status: 429,
      error_code: 'http_429',
      error_details: { sub_category: 'continuation_storage_error' },
    }).error_class,
    'other',
  )
})
