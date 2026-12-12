import test from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { handleCodexProtocol } from '../../src/lib/protocol/handle-codex.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import assert from 'node:assert/strict'
import { recordCodexOverloadAttempt } from '../../src/lib/protocol/codex-overload-attempt.mjs'
import { createNotifyMonitor, normalizeNotifyConfig } from '../../src/lib/admin/notify.mjs'
import {
  collectOperationalSnapshot,
  detectOperationalSignals,
  queryAccountOverloadBursts,
} from '../../src/lib/admin/notify/snapshot.mjs'
import { createNoiseEngine } from '../../src/lib/admin/notify/noise-engine.mjs'
import { RequestAttemptsRepo } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

const cfg = normalizeNotifyConfig({ enabled: true, events: { account_upstream_error_burst: true } })
const base = {
  slotLabel: 'Blue Slot',
  requestId: 'request-a',
  attemptNo: 1,
  startedAt: 0,
  ownerId: 'tenant-a',
  usageAccountId: 'openai:email:' + ['test', 'example.invalid'].join('@'),
  slotId: 'slot-a',
  model: 'gpt-test',
}
const overload = { ok: false, status: 503, upstreamSent: '1', body: { error: { code: 'server_is_overloaded' } } }
const signals = (rows) => detectOperationalSignals({ account_overload_bursts: rows }, cfg)

test('requires an upstream receipt and an overload code; one result for an HTTP 200 failed stream', () => {
  const entries = []
  const repo = { record: (row) => entries.push(row) }
  for (const patch of [
    { upstreamSent: null },
    { upstreamSent: '0' },
    { upstreamSent: 'unknown' },
    { status: 499 },
    { transportError: true },
    { ok: true },
    { body: { error: { code: 'insufficient_quota' } }, status: 429 },
    { body: { error: { code: 'node_busy' } } },
    { body: { error: { message: '503 overloaded' } } },
  ]) {
    recordCodexOverloadAttempt(repo, { ...overload, ...patch }, base)
  }
  recordCodexOverloadAttempt(
    repo,
    {
      ...overload,
      ok: false,
      status: 200,
      committed: true,
      body: { response: { error: { code: 'server_is_overloaded' } } },
    },
    base,
  )
  assert.equal(entries.length, 1)
  assert.equal(entries[0].terminalState, 'incomplete')
  assert.equal(entries[0].upstreamStatus, 200)
  assert.doesNotMatch(JSON.stringify(entries), /example\.invalid/)
  assert.doesNotThrow(() =>
    recordCodexOverloadAttempt(
      {
        record() {
          throw Error('offline')
        },
      },
      overload,
      base,
    ),
  )
})

test('cancelled attempts are excluded even with a non-499 overload receipt', () => {
  const rows = []
  recordCodexOverloadAttempt({ record: (row) => rows.push(row) }, { ...overload, terminalState: 'cancelled' }, base)
  assert.deepEqual(rows, [])
})

test('token-derived identities cannot create account overload incidents', () => {
  const rows = []
  recordCodexOverloadAttempt({ record: (row) => rows.push(row) }, overload, {
    ...base,
    usageAccountId: 'openai:tok:ephemeral',
  })
  assert.deepEqual(rows, [])
})

test('unsafe aliases never enter notification metadata', () => {
  for (const alias of [
    ['account', 'example.invalid'].join('@'),
    'sk-test-secret',
    'Bearer fake',
    'https://example.invalid',
    'bad\nlabel',
  ]) {
    const rows = []
    recordCodexOverloadAttempt({ record: (r) => rows.push(r) }, overload, {
      ...base,
      slotId: 'public-slot',
      slotLabel: alias,
    })
    assert.equal(rows[0].errorDetails.slot_label, 'public-slot')
  }
})

test('one incident per account is grouped across accounts and no recovery is sent for lack of traffic', async (t) => {
  let attemptCount = 5
  const events = []
  const config = normalizeNotifyConfig({
    enabled: true,
    events: {
      ...Object.fromEntries(Object.keys(cfg.events).map((k) => [k, false])),
      account_upstream_error_burst: true,
    },
  })
  const snapshot = () => ({ accounts: [], available: 10, total: 10, at: new Date().toISOString() })
  const monitor = createNotifyMonitor({
    config,
    snapshot,
    operationalSnapshot: ({ baseSnapshot }) => ({
      ...baseSnapshot,
      platforms: {},
      account_overload_bursts: attemptCount
        ? ['a', 'b'].map((a) => ({
            account_id: a.repeat(64),
            slot_label: 'Slot ' + a,
            attempts: attemptCount,
            requests: 2,
            slots: 1,
            last_at: '2026-01-01T00:00:00Z',
          }))
        : [],
    }),
    send: async (message) => {
      events.push(message)
      return [{ channel: 'test', ok: true }]
    },
  })
  t.after(() => monitor.stop())
  await monitor.runOnce()
  attemptCount = 15
  await monitor.runOnce()
  attemptCount = 0
  await monitor.runOnce()
  assert.equal(events.length, 1)
  assert.match(events[0].text, /Slot a/)
  assert.match(events[0].text, /Slot b/)
  assert.match(events[0].text, /涉及 2 个请求/)
})

test('rule is opt-in and clamps its rolling window and threshold', () => {
  assert.equal(normalizeNotifyConfig().events.account_upstream_error_burst, false)
  assert.equal(cfg.thresholds.account_error_window_min, 5)
  assert.equal(cfg.thresholds.account_error_threshold, 5)
  const invalid = normalizeNotifyConfig({ thresholds: { account_error_window_min: 1000, account_error_threshold: 0 } })
  assert.equal(invalid.thresholds.account_error_window_min, 60)
  assert.equal(invalid.thresholds.account_error_threshold, 1)
})

test('PG: idempotent attempts, tenant and rebind isolation, rolling-window boundaries and one notification', {
  skip: !getTestPgUrl(),
}, async () => {
  const env = await openTestDatabase({ prefix: 'account_burst' })
  try {
    const repo = new RequestAttemptsRepo(env.db, { forceSyncWrite: true })
    const now = Date.now(),
      query = () =>
        queryAccountOverloadBursts({
          db: env.db,
          sinceIso: new Date(now - 300000).toISOString(),
          untilIso: new Date(now).toISOString(),
          threshold: 5,
        })
    function add(i, scope = {}, age = 10) {
      const at = new Date(now - age).toISOString()
      recordCodexOverloadAttempt({ record: (row) => repo.record({ ...row, completedAt: at }) }, overload, {
        ...base,
        attemptNo: i,
        startedAt: now - 600000,
        ...scope,
      })
    }
    add(1)
    add(1)
    add(2)
    add(3)
    add(4, { slotId: 'slot-b' })
    add(6, { requestId: 'old' }, 300000)
    add(7, { requestId: 'future' }, -1)
    add(8, { requestId: 'other-tenant', ownerId: 'tenant-b' })
    add(9, { requestId: 'replacement', usageAccountId: 'openai:replacement' })
    assert.deepEqual(await query(), [])
    add(1, { requestId: 'request-b', slotId: 'slot-b' })
    const rows = await query()
    assert.equal(rows.length, 1)
    assert.equal(rows[0].slot_label, 'Blue Slot')
    assert.equal(Number(rows[0].attempts), 5)
    assert.equal(Number(rows[0].requests), 2)
    assert.equal(Number(rows[0].slots), 2)
    assert.equal(detectOperationalSignals({ account_overload_bursts: rows }, normalizeNotifyConfig()).length, 0)
    const collected = await collectOperationalSnapshot({
      db: env.db,
      cfg,
      now,
      vms: [{ id: 'slot-a', name: 'Reassigned Slot', platform: 'openai' }],
    })
    assert.equal(collected.account_overload_bursts[0].slot_label, 'Blue Slot')
    assert.doesNotMatch(JSON.stringify(signals(collected.account_overload_bursts)), /Reassigned Slot/)
    const burst = signals(rows),
      noise = createNoiseEngine()
    assert.equal(burst.length, 1)
    assert.match(burst[0].details[0], /5 次上游过载，涉及 2 个请求/)
    assert.doesNotMatch(JSON.stringify(burst), /example\.invalid|tenant-a|request-a/)
    assert.equal(noise.evaluate(burst, { cfg, now }).sendBatches.length, 1)
    assert.equal(
      noise.evaluate([], { cfg, now: now + 60000, unavailableEventTypes: ['account_upstream_error_burst'] }).recoveries
        .length,
      0,
    )
    assert.equal(noise.evaluate(burst, { cfg, now: now + 120000 }).sendBatches.length, 0)
    assert.deepEqual(noise.evaluate([], { cfg, now: now + 360000 }).recoveries, [])
    assert.equal(noise.evaluate(burst, { cfg, now: now + 420000 }).sendBatches.length, 1)
  } finally {
    await env.close()
  }
})

test('PG: Rust retries and Node attempts share the owner-scoped key, never raw log identities', {
  skip: !getTestPgUrl(),
}, async () => {
  const env = await openTestDatabase({ prefix: 'overload_parity' })
  try {
    const repo = new RequestAttemptsRepo(env.db, { forceSyncWrite: true })
    recordCodexOverloadAttempt(repo, overload, { ...base, usageAccountId: 'openai:acct-test' })
    // Same fixture as the Rust gateway test. Regular Rust logs retain the diagnostic account_id.
    const key = '8f6b8815dd3ba0cc7affa4296913a539bd43ac7a6ef4e230c7a5d907931e5044'
    const at = new Date().toISOString()
    await env.pgPool.query(
      `INSERT INTO request_attempts
         (request_id, attempt_no, vm_id, account_id, started_at, completed_at, error_scope, error_details_json)
       VALUES ('rust', 1, 'slot-b', 'acct-test', $1, $1, 'codex_upstream_overload', $2),
              ('rust', 2, 'slot-b', 'acct-test', $1, $1, 'codex_upstream_overload', $2),
              ('other', 1, 'slot-b', 'acct-test', $1, $1, 'codex_upstream_overload', $3),
              ('other', 2, 'slot-b', 'acct-test', $1, $1, 'upstream', 'not JSON')`,
      [
        at,
        JSON.stringify({ overload_account: key, upstream_body: 'diagnostic-only' }),
        JSON.stringify({ overload_account: 'b'.repeat(64) }),
      ],
    )
    const rows = await queryAccountOverloadBursts({
      db: env.db,
      sinceIso: new Date(Date.now() - 300000).toISOString(),
      untilIso: at,
      threshold: 3,
    })
    assert.equal(rows.length, 1)
    assert.equal(rows[0].account_id, key)
    assert.equal(Number(rows[0].attempts), 3)
    assert.equal(Number(rows[0].requests), 2)
    assert.equal(Number(rows[0].slots), 2)
    assert.equal(rows[0].slot_label, 'Blue Slot')
    assert.doesNotMatch(JSON.stringify(rows), /acct-test|diagnostic-only/)
  } finally {
    await env.close()
  }
})

test('Codex overload notifications attribute every failed attempt to the original account even when failover succeeds', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-account-overload-'))
  try {
    const nodes = ['vm-gpt-a', 'vm-gpt-b']
    for (const id of nodes) {
      fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
      fs.writeFileSync(
        path.join(root, 'vms', id + '.json'),
        JSON.stringify({
          id,
          name: id,
          platform: 'openai',
          family: 'codex',
          status: 'running',
          has_token: true,
          schedulable: true,
        }),
      )
      fs.writeFileSync(
        path.join(root, 'vms', id, 'codex-credentials.json'),
        JSON.stringify({ accounts: [{ id, chatgpt_account_id: id, access_token: 'test', refresh_token: 'test' }] }),
      )
    }
    const rows = []
    const args = {
      req: { headers: { 'user-agent': 'curl/8.0' }, apiKeyKind: 'user' },
      res: { headersSent: false, write() {}, end() {}, _kinRequestId: 'one-downstream-request' },
      protocol: 'openai.responses',
      ctx: { path: '/v1/responses', body: { model: 'gpt-5.5', input: 'hi', stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, body) => ({ status, body }),
      writeSSEHeaders() {},
      schedulerRuntime: createMockSchedulerRuntime({
        nodes: nodes.map((id) => ({ node_type: 'codex_vm', node_id: id })),
      }),
      projectRoot: root,
      attemptsRepo: { record: (row) => rows.push(row) },
      routing: {
        notify: cfg,
        failover: { max_same_account_retries: 4, same_account_retry_delay_ms: 0, max_total_attempts: 6 },
      },
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, onEvent }) => {
          if (exec.vm.id === 'vm-gpt-a')
            return { ok: false, status: 503, upstreamSent: '1', body: { error: { code: 'server_is_overloaded' } } }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
    }
    assert.equal((await handleCodexProtocol(args)).status, 200)
    assert.equal(args.logBag.final_state, 'verified')
    assert.equal(args.logBag.vm_id, 'vm-gpt-b')
    assert.deepEqual(
      rows.map((r) => r.attemptNo),
      [1, 2, 3, 4, 5],
    )
    assert.ok(
      rows.every(
        (r) => r.requestId === 'one-downstream-request' && r.vmId === 'vm-gpt-a' && r.accountId === rows[0].accountId,
      ),
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
