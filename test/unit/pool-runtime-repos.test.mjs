import assert from 'node:assert/strict'
import test from 'node:test'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { RequestAttemptsRepo, rowToAttempt } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

async function withRuntimeDb(t, fn) {
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const tdb = await openTestDatabase({ prefix: 'kin_pool_rt' })
  try {
    return await fn(tdb)
  } finally {
    await tdb.close()
  }
}

test('account runtime state persists account and model cooldowns', async (t) => {
  await withRuntimeDb(t, ({ db }) => {
    const repo = new AccountRuntimeRepo(db)
    repo.upsert({
      account_id: 'account-1',
      vm_id: 'vm-01',
      status: 'ready',
      priority: 3,
      weight: 5,
      worker_heartbeat_at: Date.now(),
      worker_status: { ok: true },
    })
    const until = Date.now() + 60_000
    repo.markCooldown('account-1', {
      vmId: 'vm-01',
      model: 'claude-test',
      until,
      reason: 'model_rate_limit',
    })
    const state = repo.get('account-1')
    assert.equal(state.priority, 3)
    assert.equal(state.weight, 5)
    assert.equal(state.model_states['claude-test'].reason, 'model_rate_limit')
    assert.equal(state.model_states['claude-test'].cooldown_until, until)
  })
})

test('account cooldown mirrors structured rate-limit columns', async (t) => {
  await withRuntimeDb(t, ({ db }) => {
    const repo = new AccountRuntimeRepo(db)
    const until = Date.now() + 300_000
    repo.markCooldown('account-rl', {
      vmId: 'vm-01',
      until,
      reason: 'account_quota_exhausted',
    })
    let state = repo.get('account-rl')
    assert.equal(state.rate_limit_reset_at, until)
    assert.ok(state.rate_limited_at <= Date.now())
    assert.equal(state.overload_until, null)

    repo.markCooldown('account-rl', { vmId: 'vm-01', until: until + 1000, reason: 'provider_overloaded' })
    state = repo.get('account-rl')
    assert.equal(state.overload_until, null)
    assert.equal(state.cooldown_until, until + 1000)
    assert.equal(state.cooldown_reason, 'provider_overloaded')
    assert.equal(state.rate_limit_reset_at, until)
  })
})

test('updateWindow persists session window without touching cooldowns', async (t) => {
  await withRuntimeDb(t, ({ db }) => {
    const repo = new AccountRuntimeRepo(db)
    const end = Date.now() + 3600_000
    repo.updateWindow('account-w', {
      vmId: 'vm-02',
      sessionWindowStart: end - 5 * 3600_000,
      sessionWindowEnd: end,
      sessionWindowStatus: 'allowed_warning',
    })
    const state = repo.get('account-w')
    assert.equal(state.session_window_end, end)
    assert.equal(state.session_window_start, end - 5 * 3600_000)
    assert.equal(state.session_window_status, 'allowed_warning')
    assert.equal(state.cooldown_until, null)
    repo.updateWindow('account-w', { sessionWindowStatus: 'rejected' })
    assert.equal(repo.get('account-w').session_window_end, end)
    assert.equal(repo.get('account-w').session_window_status, 'rejected')
  })
})

test('clearAuthCooldown drops 401 leftover and keeps quota cools', async (t) => {
  await withRuntimeDb(t, ({ db }) => {
    const repo = new AccountRuntimeRepo(db)
    const until = Date.now() + 600_000
    repo.markCooldown('auth-1', {
      vmId: 'vm-11',
      until,
      reason: 'authentication_failed_after_refresh',
    })
    repo.markCooldown('quota-1', {
      vmId: 'vm-12',
      until,
      reason: 'account_quota_exhausted',
    })
    assert.equal(repo.clearAuthCooldown('auth-1', { vmId: 'vm-11' }), true)
    assert.equal(repo.get('auth-1').cooldown_reason, null)
    assert.equal(repo.get('auth-1').cooldown_until, null)
    assert.equal(repo.clearAuthCooldown('quota-1', { vmId: 'vm-12' }), false)
    assert.equal(repo.get('quota-1').cooldown_reason, 'account_quota_exhausted')
    repo.markCooldown('revoked-1', {
      vmId: 'vm-100',
      until: Number.MAX_SAFE_INTEGER,
      reason: 'oauth_revoked',
      status: 'disabled',
    })
    assert.equal(repo.clearAuthCooldown('revoked-1', { vmId: 'vm-100' }), false)
    assert.equal(repo.get('revoked-1').cooldown_reason, 'oauth_revoked')
    assert.equal(repo.clearGrantRevokeCooldown('revoked-1', { vmId: 'vm-100' }), true)
    assert.equal(repo.get('revoked-1').cooldown_reason, null)
    assert.equal(repo.get('revoked-1').status, 'ready')
    repo.markCooldown('setup-1', {
      vmId: 'vm-05',
      until: Number.MAX_SAFE_INTEGER,
      reason: 'oauth_no_refresh',
      status: 'disabled',
    })
    assert.equal(repo.clearGrantRevokeCooldown('setup-1', { vmId: 'vm-05' }), true)
    assert.equal(repo.get('setup-1').cooldown_reason, null)
    assert.equal(repo.get('setup-1').status, 'ready')
  })
})

test('request attempt ledger records final state and commit boundary', async (t) => {
  await withRuntimeDb(t, ({ db }) => {
    const repo = new RequestAttemptsRepo(db, { forceSyncWrite: true })
    repo.begin({
      requestId: 'req-1',
      attemptNo: 1,
      vmId: 'vm-01',
      accountId: 'account-1',
      model: 'claude-test',
      selectionReason: 'balanced',
      waitMs: 4,
    })
    repo.complete('req-1', 1, {
      upstreamStatus: 429,
      errorScope: 'account',
      action: 'continue-and-cooldown',
      cooldownUntil: Date.now() + 60_000,
      terminalState: 'rejected',
      latencyMs: 12,
    })
    repo.begin({
      requestId: 'req-1',
      attemptNo: 2,
      vmId: 'vm-02',
      accountId: 'account-2',
      model: 'claude-test',
      selectionReason: 'failover',
    })
    repo.complete('req-1', 2, {
      upstreamStatus: 200,
      downstreamCommitted: true,
      terminalState: 'verified',
      usage: { input_tokens: 2, output_tokens: 3 },
      ttftMs: 20,
      latencyMs: 40,
    })
    const attempts = repo.list('req-1')
    assert.equal(attempts.length, 2)
    assert.equal(attempts[0].action, 'continue-and-cooldown')
    assert.equal(attempts[1].terminal_state, 'verified')
    assert.equal(attempts[1].downstream_committed, true)
    assert.deepEqual(attempts[1].usage, { input_tokens: 2, output_tokens: 3 })
  })
})

test('rowToAttempt normalizes PG18 BIGINT/string columns and string booleans', () => {
  const mapped = rowToAttempt({
    id: '9001',
    request_id: 'req_1',
    attempt_no: '2',
    vm_id: 'vm-a',
    account_id: 'acc-a',
    model: 'claude-sonnet-4-6',
    selection_reason: 'sticky',
    started_at: '2026-12-08T00:00:00.000Z',
    completed_at: '2026-12-08T00:00:01.000Z',
    upstream_status: '429',
    error_scope: 'account',
    error_code: 'rate_limit',
    upstream_type: null,
    error_details_json: '{"upstream_type":"rate_limit_error"}',
    action: 'retry',
    cooldown_until: '1765152060000',
    downstream_committed: '0',
    terminal_state: 'retryable_error',
    usage_json: '{"input_tokens":12}',
    provider_attempt_id: '3',
    wait_ms: '15',
    queue_wait_ms: '7',
    scheduling_ms: '4',
    ttft_ms: '220',
    latency_ms: '480',
  })
  assert.equal(mapped.id, 9001)
  assert.equal(mapped.attempt_no, 2)
  assert.equal(mapped.upstream_status, 429)
  assert.equal(mapped.cooldown_until, 1765152060000)
  assert.equal(mapped.downstream_committed, false)
  assert.equal(mapped.wait_ms, 15)
  assert.equal(mapped.queue_wait_ms, 7)
  assert.equal(mapped.scheduling_ms, 4)
  assert.equal(mapped.ttft_ms, 220)
  assert.equal(mapped.latency_ms, 480)
})

test('RequestAttemptsRepo clamps fractional/negative timing ints and upserts conflict-safely in record() across PG18 sync and async paths', async (t) => {
  await withRuntimeDb(t, async ({ db, pgPool }) => {
    const repo = new RequestAttemptsRepo(db, { pgPool, forceSyncWrite: true })
    const started = repo.begin({
      requestId: 'pg_req_1',
      attemptNo: '1',
      vmId: 'vm-pg',
      accountId: 'acc-pg',
      model: 'claude-sonnet-4-6',
      selectionReason: 'primary',
      selectionNotes: ['note-a'],
      waitMs: 14.9,
      queueWaitMs: -2,
      schedulingMs: 5.2,
    })
    assert.equal(started.attempt_no, 1)
    assert.equal(started.wait_ms, 15)
    assert.equal(started.queue_wait_ms, 0)
    assert.equal(started.scheduling_ms, 5)

    const recorded = repo.record({
      requestId: 'pg_req_1',
      attemptNo: 1,
      completedAt: '2026-12-08T02:00:01.000Z',
      upstreamStatus: 200,
      cooldownUntil: 1765159200000,
      downstreamCommitted: true,
      terminalState: 'ok',
      ttftMs: 88.6,
      latencyMs: 245.1,
    })
    assert.equal(recorded.upstream_status, 200)
    assert.equal(recorded.ttft_ms, 89)
    assert.equal(recorded.latency_ms, 245)
    assert.equal(recorded.vm_id, 'vm-pg')

    const asyncAttempts = await repo.listAsync('pg_req_1')
    assert.equal(asyncAttempts.length, 1)
    assert.equal(typeof asyncAttempts[0].id, 'number')
    assert.equal(asyncAttempts[0].wait_ms, 15)
    assert.equal(asyncAttempts[0].queue_wait_ms, 0)
    assert.equal(asyncAttempts[0].scheduling_ms, 5)
    assert.equal(asyncAttempts[0].ttft_ms, 89)
    assert.equal(asyncAttempts[0].latency_ms, 245)
    assert.equal(asyncAttempts[0].cooldown_until, 1765159200000)
    assert.equal(asyncAttempts[0].downstream_committed, true)

    const { rows: noteRows } = await pgPool.query(
      'SELECT selection_notes_json FROM request_attempts WHERE request_id = $1 AND attempt_no = 1',
      ['pg_req_1'],
    )
    assert.equal(noteRows[0].selection_notes_json, '["note-a"]')
  })
})
