import test, { after, before } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { MessageChannel } from 'node:worker_threads'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'
import { openDatabase } from '../../src/lib/db/database.mjs'
import { readAll, startPgReadPool, stopSqlitePool, usagePoolEnabled } from '../../src/lib/db/sqlite-pool.mjs'
import {
  DashboardCache,
  EntityCache,
  LiveLogCache,
  MultiTierCacheClient,
  getCacheRuntime,
} from '../../src/lib/cache/index.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'

let seq = 0
let sharedTestDb = null

before(async () => {
  if (getTestPgUrl()) {
    sharedTestDb = await openTestDatabase({ prefix: 'ulview' })
  }
})

after(async () => {
  await sharedTestDb?.close()
  sharedTestDb = null
})

function freshDb() {
  if (!sharedTestDb) {
    throw new Error('VM2API_TEST_PG_URL is required (SQLite runtime was removed in v2.0.0)')
  }
  const { db } = sharedTestDb
  db.exec(`
    TRUNCATE TABLE
      usage_logs,
      request_attempts,
      request_log_debug,
      refusal_evidence_logs,
      slot_identities,
      gemini_environment_owners,
      accounts,
      vms,
      api_keys,
      users
    RESTART IDENTITY CASCADE;
    INSERT INTO users (id, email, username, password_hash) VALUES ('u1', 'a@x', 'alice', 'x'), ('u2', 'b@x', 'bob', 'x');
    INSERT INTO api_keys (id, name, key, user_id) VALUES ('k1', 'alice-key', 'sk-1', 'u1'), ('k2', 'bob-key', 'sk-2', 'u2');
    INSERT INTO vms (id, name, vm_json) VALUES ('vm-a', 'Slot A', '{}'), ('vm-b', 'Slot B', '{}');
    INSERT INTO accounts (id, vm_id, email, name) VALUES ('acc-a', 'vm-a', 'a@pool', 'A'), ('acc-b', 'vm-b', NULL, 'Bee');
  `)
  return db
}

/** Insert rows newest-last; created_at defaults to a strictly increasing clock. */
function seed(db, rows) {
  const repo = new UsageLogsRepo(db)
  const out = []
  db.exec('BEGIN')
  for (const r of rows) {
    seq++
    const rec = {
      id: `log_${String(seq).padStart(8, '0')}`,
      request_id: `req-${seq}`,
      created_at: new Date(Date.UTC(2026, 0, 1) + seq * 1000).toISOString(),
      log_mode: 'normal',
      method: 'POST',
      path: '/v1/messages',
      protocol: 'anthropic.messages',
      model: 'claude-sonnet-4',
      status: 200,
      vm_id: 'vm-a',
      ...r,
    }
    repo.insertSummary(rec)
    out.push(rec)
  }
  db.exec('COMMIT')
  return out
}

function pageAll(view, filters) {
  const seen = []
  let cursor = null
  for (let i = 0; i < 50; i++) {
    const page = view.listBatch({
      ...filters,
      cursor_created_at: cursor?.createdAt,
      cursor_id: cursor?.id,
    })
    seen.push(...page.logs)
    if (!page.hasMore) return { seen, pages: i + 1 }
    assert.ok(page.nextCursor, 'hasMore without cursor')
    cursor = page.nextCursor
  }
  throw new Error('paging did not terminate')
}

test('keyset paging returns every row once, newest first', () => {
  const db = freshDb()
  const rows = seed(
    db,
    Array.from({ length: 5 }, () => ({})),
  )
  const view = new UsageLogsView(db)
  const first = view.listBatch({ limit: 2 })
  assert.deepEqual(
    first.logs.map((r) => r.id),
    [rows[4].id, rows[3].id],
  )
  assert.equal(first.hasMore, true)
  const { seen, pages } = pageAll(view, { limit: 2 })
  assert.equal(pages, 3)
  assert.deepEqual(
    seen.map((r) => r.id),
    rows.map((r) => r.id).reverse(),
  )
})

test('JS-filtered paging hands back the scan cursor instead of ending early', () => {
  const db = freshDb()
  const old = seed(db, [
    { status: 504, error_code: 'upstream_timeout' },
    { status: 504, error_code: 'upstream_timeout' },
    { status: 504, error_code: 'upstream_timeout' },
  ])
  // 2100 newer errors of another class: more than one call's scan budget.
  seed(
    db,
    Array.from({ length: 2100 }, () => ({ status: 500, error_code: 'upstream_error' })),
  )
  const view = new UsageLogsView(db)
  const first = view.listBatch({ error_class: 'timeout', limit: 50 })
  assert.equal(first.logs.length, 0)
  assert.equal(first.hasMore, true)
  assert.ok(first.nextCursor)
  const { seen } = pageAll(view, { error_class: 'timeout', limit: 50 })
  assert.deepEqual(
    seen.map((r) => r.id),
    old.map((r) => r.id).reverse(),
  )
  assert.ok(seen.every((r) => r.errorClass === 'timeout'))
})

test('user owner scope keeps only own key / own user rows and ignores other tenants', () => {
  const db = freshDb()
  seed(db, [
    { user_id: 'u1', api_key_id: 'k1' },
    { user_id: null, api_key_id: 'k1' },
    { user_id: 'u2', api_key_id: 'k2' },
  ])
  const view = new UsageLogsView(db)
  const mine = view.listBatch({ owner_user_id: 'u1' }).logs
  assert.equal(mine.length, 2)
  assert.ok(mine.every((r) => r.keyId === 'k1'))
  assert.equal(view.summary({ owner_user_id: 'u1' }).totalRequests, 2)
  const opts = view.filterOptions({ owner_user_id: 'u1' })
  assert.deepEqual(opts.users, [{ id: 'u1', name: 'alice' }])
  assert.deepEqual(opts.keys, [{ id: 'k1', name: 'alice-key', userId: 'u1' }])
  assert.equal(view.listBatch({ user_id: 'u2' }).logs.length, 1)
})

test('muting follows RequestLogStore: settings default, explicit list, include_muted, error_class override', () => {
  const db = freshDb()
  seed(db, [
    { status: 401, error_code: 'invalid_api_key', vm_id: null },
    { status: 429, error_code: 'quota_5h_safety' },
    { status: 200 },
  ])
  const classes = (view, f = {}) =>
    view
      .listBatch(f)
      .logs.map((r) => r.errorClass ?? 'ok')
      .sort()
  const byDefault = new UsageLogsView(db)
  assert.deepEqual(classes(byDefault), ['ok', 'quota'])
  const settings = new UsageLogsView(db, { mutedErrorClasses: ['auth', 'quota'] })
  assert.deepEqual(classes(settings), ['ok'])
  assert.equal(settings.summary({}).totalRequests, 1)
  assert.deepEqual(classes(settings, { include_muted: true }), ['auth', 'ok', 'quota'])
  assert.deepEqual(classes(settings, { error_class: 'auth' }), ['auth'])
  assert.deepEqual(classes(settings, { exclude_error_class: 'quota' }), ['auth', 'ok'])
})

test('summary cache hit rate counts Claude writes and Codex disjoint input on both summary paths', () => {
  const db = freshDb()
  seed(db, [
    { input_tokens: 20, cache_read_tokens: 80_000, cache_creation_tokens: 20_000 },
    { via: 'codex-kernel', model: 'gpt-5.4', input_tokens: 20, cache_read_tokens: 80 },
  ])
  const want = 80_080 / 100_120
  const sqlPath = new UsageLogsView(db).summary({})
  const scanPath = new UsageLogsView(db, { mutedErrorClasses: ['auth', 'quota'] }).summary({})
  for (const summary of [sqlPath, scanPath]) {
    assert.equal(summary.totalRequests, 2)
    assert.ok(Math.abs(summary.cacheHitRate - want) < 1e-9, String(summary.cacheHitRate))
  }
})

test('provider chains for a page come from one request_attempts query, ordered by attempt', () => {
  const db = freshDb()
  const [a, b, c] = seed(db, [
    { account_id: 'acc-a' },
    { final_account_id: 'acc-b', vm_id: 'vm-b', duration_ms: 2000 },
    {},
  ])
  const before = (row, ms) => new Date(Date.parse(row.created_at) - ms).toISOString()
  const ins = db.prepare(
    'INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, selection_reason, downstream_committed) VALUES (?, ?, ?, ?, ?, ?, ?)',
  )
  ins.run(a.request_id, 2, 'vm-b', 'acc-b', before(a, 200), 'failover', 1)
  ins.run(a.request_id, 1, 'vm-a', 'acc-a', before(a, 500), 'sticky', 0)
  ins.run(b.request_id, 1, 'vm-b', 'acc-b', before(b, 1500), 'roundrobin', 1)
  // Client-chosen x-request-id reused by later / earlier requests: their attempts
  // fall outside the row's own lifetime and must not be attached.
  ins.run(b.request_id, 2, 'vm-a', 'acc-a', before(b, 60_000), 'sticky', 1)
  ins.run(c.request_id, 1, 'vm-b', 'acc-b', before(c, -3600_000), 'sticky', 1)

  const attemptQueries = []
  const spy = {
    prepare(sql) {
      if (/request_attempts/.test(sql)) attemptQueries.push(sql)
      return db.prepare(sql)
    },
  }
  const logs = new UsageLogsView(spy).listBatch({}).logs
  assert.equal(attemptQueries.length, 1)
  const rowA = logs.find((r) => r.requestId === a.request_id)
  assert.deepEqual(
    rowA.providerChain.map((c) => [
      c.attemptNumber,
      c.vmName,
      c.providerName,
      c.selectionReason,
      c.downstreamCommitted,
    ]),
    [
      [1, 'Slot A', 'a@pool', 'sticky', false],
      [2, 'Slot B', 'Bee', 'failover', true],
    ],
  )
  assert.equal(rowA.providerName, 'a@pool')
  const rowB = logs.find((r) => r.requestId === b.request_id)
  assert.equal(rowB.providerName, 'Bee')
  assert.equal(rowB.vmName, 'Slot B')
  assert.deepEqual(
    rowB.providerChain.map((c) => c.attemptNumber),
    [1],
  )
  assert.deepEqual(logs.find((r) => r.requestId === c.request_id).providerChain, [])
})

test('filters: model/requested_model, status, attempts, session, debug, time, q', () => {
  const db = freshDb()
  const rows = seed(db, [
    { model: 'claude-opus-4', requested_model: 'opus-alias', session_id: 's-1', outbound_session_id: 'out-1' },
    { status: 500, error_code: 'upstream_error', attempt_count: 3, session_id: 's-2', outbound_session_id: 'out-2' },
    { status: 204, log_mode: 'debug', path: '/v1/chat/completions' },
    { status: 200, error_message: 'needle here', attempt_count: 1 },
  ])
  const view = new UsageLogsView(db)
  const ids = (f) =>
    view
      .listBatch(f)
      .logs.map((r) => r.id)
      .sort()
  assert.deepEqual(ids({ model: 'opus-alias' }), [rows[0].id])
  assert.deepEqual(ids({ status_code: '500' }), [rows[1].id])
  assert.deepEqual(ids({ exclude_status_200: true }), [rows[1].id])
  assert.deepEqual(ids({ exclude_status_200: true, status_code: '204' }), [rows[2].id])
  assert.deepEqual(ids({ min_attempt_count: '2' }), [rows[1].id])
  // Either the caller's id or the id the gateway sent upstream finds the row.
  assert.deepEqual(ids({ session_id: 's-2' }), [rows[1].id])
  assert.deepEqual(ids({ session_id: 'out-2' }), [rows[1].id])
  const [first] = view.listBatch({ session_id: 'out-1' }).logs
  assert.equal(first.sessionId, 'out-1')
  assert.equal(first.clientSessionId, 's-1')
  assert.deepEqual(ids({ debug_only: true }), [rows[2].id])
  assert.deepEqual(ids({ endpoint: '/v1/chat/completions' }), [rows[2].id])
  assert.deepEqual(ids({ q: 'needle' }), [rows[3].id])
  assert.deepEqual(ids({ start_time: rows[1].created_at, end_time: rows[3].created_at }), [rows[1].id, rows[2].id])
})

test('row badges: via only when non-default, context1m from long_context, fast/priority', () => {
  const db = freshDb()
  const [plain, special] = seed(db, [
    { via: 'go-worker-pool', stream: true },
    {
      via: 'api-kernel',
      long_context: 1,
      speed: 'fast',
      service_tier: 'priority',
      requested_model: 'a',
      upstream_model: 'b',
      model_mismatch: 1,
      workspace: 'client',
    },
  ])
  const logs = new UsageLogsView(db).listBatch({}).logs
  const keys = (id) =>
    logs
      .find((r) => r.id === id)
      .specialSettings.map((s) => s.key)
      .sort()
  assert.deepEqual(keys(plain.id), ['stream'])
  assert.deepEqual(keys(special.id), ['context1m', 'fast', 'mismatch', 'priority', 'via'])
  assert.equal(logs.find((r) => r.id === special.id).context1mApplied, true)
  assert.equal(logs.find((r) => r.id === plain.id).context1mApplied, null)
})

test('legacy Gemini tier-suffix rows stored with model_mismatch=1 are normalized to match in view and filter', () => {
  const db = freshDb()
  const [tierBare, tierDowngrade, crossModel] = seed(db, [
    {
      model: 'gemini-4-neon-high',
      requested_model: 'gemini-4-neon-high',
      upstream_model: 'gemini-4-neon',
      model_mismatch: 1,
    },
    {
      model: 'gemini-4-neon-high',
      requested_model: 'gemini-4-neon-high',
      upstream_model: 'gemini-4-neon-low',
      model_mismatch: 1,
    },
    {
      model: 'gemini-4-hydrogen-high',
      requested_model: 'gemini-4-hydrogen-high',
      upstream_model: 'gemini-4-neon',
      model_mismatch: 1,
    },
  ])
  const view = new UsageLogsView(db)
  const all = view.listBatch({}).logs
  const byId = (id) => all.find((r) => r.id === id)
  assert.equal(byId(tierBare.id).modelMismatch, 0)
  assert.equal(
    byId(tierBare.id).specialSettings.some((s) => s.key === 'mismatch'),
    false,
  )
  assert.equal(byId(tierDowngrade.id).modelMismatch, 1)
  assert.equal(
    byId(tierDowngrade.id).specialSettings.some((s) => s.key === 'mismatch'),
    true,
  )
  assert.equal(byId(crossModel.id).modelMismatch, 1)

  const filteredIds = view.listBatch({ model_mismatch: true }).logs.map((r) => r.id)
  assert.equal(filteredIds.includes(tierBare.id), false)
  assert.equal(filteredIds.includes(tierDowngrade.id), true)
  assert.equal(filteredIds.includes(crossModel.id), true)
})

test('request settings show sent Priority or Ultrafast and the upstream echo separately', () => {
  const db = freshDb()
  const [ultrafast, priority, unechoed] = seed(db, [
    { protocol: 'openai.responses', service_tier: 'ultrafast', upstream_service_tier: 'default' },
    { protocol: 'openai.responses', service_tier: 'priority', upstream_service_tier: 'priority' },
    { protocol: 'openai.responses', service_tier: 'priority' },
  ])
  const logs = new UsageLogsView(db).listBatch({}).logs
  const row = (id) => logs.find((r) => r.id === id)
  const echo = (id) => row(id).specialSettings.find((s) => s.key === 'upstream_service_tier')
  assert.equal(row(ultrafast.id).specialSettings.find((s) => s.key === 'ultrafast')?.label, 'Ultrafast')
  assert.equal(row(ultrafast.id).upstreamServiceTier, 'default')
  assert.equal(echo(ultrafast.id)?.label, '上游档位回显')
  assert.equal(echo(ultrafast.id)?.value, 'default')
  assert.equal(echo(priority.id)?.value, 'priority')
  assert.equal(echo(unechoed.id), undefined)
})

test('overview splits today/yesterday-same-time in the requested zone', () => {
  const db = freshDb()
  const now = Date.parse('2026-03-10T04:00:00Z') // 12:00 in Shanghai
  seed(db, [
    { created_at: '2026-03-09T02:00:00.000Z', total_cost: 1 }, // yesterday 10:00 local
    { created_at: '2026-03-09T06:00:00.000Z', total_cost: 2 }, // yesterday 14:00 local, after same-time
    {
      created_at: '2026-03-09T17:00:00.000Z',
      total_cost: 4,
      status: 500,
      error_code: 'upstream_error',
      input_tokens: 10,
      output_tokens: 4,
      cache_read_tokens: 6,
      cache_creation_tokens: 2,
      cache_creation_5m_tokens: 2,
    },
    {
      created_at: '2026-03-10T03:59:30.000Z',
      total_cost: 8,
      session_id: 's-live',
      outbound_session_id: 'out-live',
      input_tokens: 1,
      output_tokens: 1,
      cache_creation_tokens: 3,
      cache_creation_1h_tokens: 3,
    },
  ])
  const view = new UsageLogsView(db)
  const sh = view.overview({ tz: 'Asia/Shanghai', now })
  assert.equal(sh.todayRequests, 2)
  assert.equal(sh.todayCost, 12)
  assert.equal(sh.todayErrors, 1)
  assert.equal(sh.todayInputTokens, 11)
  assert.equal(sh.todayOutputTokens, 5)
  assert.equal(sh.todayCacheReadTokens, 6)
  assert.equal(sh.todayCacheCreationTokens, 5)
  assert.equal(sh.todayCacheCreation5mTokens, 2)
  assert.equal(sh.todayCacheCreation1hTokens, 3)
  assert.equal(sh.todayTokens, 27)
  assert.equal(sh.todayCacheHitRate, 6 / 22)
  assert.equal(sh.yesterdayRequests, 1)
  assert.equal(sh.yesterdayCost, 1)
  assert.equal(sh.rpm, 1)
  assert.equal(sh.activeSessions, 1)
  // Unknown zone falls back to UTC: today starts 2026-03-10T00:00Z.
  const utc = view.overview({ tz: 'Not/AZone', now })
  assert.equal(utc.todayRequests, 1)
  assert.equal(utc.yesterdayRequests, 1)
})

test('active sessions group by caller session, owner-scoped, newest first; suggestions stay per outbound session', () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  // One client session that the gateway rebuilt into two upstream sessions (abc-1 / abc-1b).
  seed(db, [
    {
      created_at: iso(60_000),
      session_id: 'client-1',
      outbound_session_id: 'abc-1',
      api_key_id: 'k1',
      status: 500,
      error_code: 'upstream_error',
    },
    {
      created_at: iso(30_000),
      session_id: 'client-1',
      outbound_session_id: 'abc-1',
      api_key_id: 'k1',
      status: 200,
      input_tokens: 10,
    },
    { created_at: iso(25_000), session_id: 'client-1', outbound_session_id: 'abc-1b', api_key_id: 'k1' },
    { created_at: iso(20_000), session_id: 'client-2', outbound_session_id: 'abc-2', api_key_id: 'k2' },
    { created_at: iso(10 * 60_000), session_id: 'client-3', outbound_session_id: 'abc-3', api_key_id: 'k1' },
    { created_at: iso(5_000), session_id: 'client-legacy', api_key_id: 'k1' },
  ])
  const view = new UsageLogsView(db)
  const active = view.activeSessions({ owner_user_id: 'u1', now })
  assert.equal(active.total, 1)
  assert.deepEqual(
    active.sessions.map((s) => [s.sessionId, s.clientSessionId, s.requests]),
    [['client-1', 'client-1', 3]],
  )
  assert.equal(active.sessions[0].lastStatus, 200)
  assert.equal(active.sessions[0].keyName, 'alice-key')
  assert.equal(view.activeSessions({ now }).total, 2)
  assert.deepEqual(view.sessionSuggestions({ q: 'abc', owner_user_id: 'u1' }), ['abc-1b', 'abc-1', 'abc-3'])
  assert.deepEqual(view.sessionSuggestions({ q: 'abc-2' }), ['abc-2'])
  assert.deepEqual(view.sessionSuggestions({ q: 'client' }), [])
  assert.equal(view.overview({ now }).activeSessions, 2)
})

test('active sessions never resolve the last row from another tenant sharing the session id', () => {
  const db = freshDb()
  const now = Date.now()
  const at = new Date(now - 30_000).toISOString()
  // Same client-chosen session id and completion instant; bob's row sorts later by id.
  seed(db, [
    {
      created_at: at,
      session_id: 'shared',
      outbound_session_id: 'shared',
      api_key_id: 'k1',
      vm_id: 'vm-a',
      status: 200,
    },
    {
      created_at: at,
      session_id: 'shared',
      outbound_session_id: 'shared',
      api_key_id: 'k2',
      vm_id: 'vm-b',
      status: 500,
      error_code: 'upstream_error',
    },
  ])
  const [s] = new UsageLogsView(db).activeSessions({ owner_user_id: 'u1', now }).sessions
  assert.equal(s.keyName, 'alice-key')
  assert.equal(s.vmId, 'vm-a')
  assert.equal(s.lastStatus, 200)
})

test('tenant error collection hides other users and anonymous ingress failures', () => {
  const db = freshDb()
  seed(db, [
    {
      user_id: 'u2',
      api_key_id: 'k2',
      vm_id: null,
      ip: '198.51.100.7',
      status: 403,
      error_code: 'distill_blocked',
      error_message: '不允许蒸馏: secret prompt',
    },
    { vm_id: null, ip: '203.0.113.9', status: 401, error_code: 'invalid_api_key', api_key_presented: 'sk-bad' },
    { user_id: 'u1', api_key_id: 'k1', status: 500, error_code: 'upstream_error', error_message: 'boom' },
  ])
  const repo = new UsageLogsRepo(db)
  const mine = repo.windowStats({ owner_user_id: 'u1' }).error_collection
  assert.deepEqual(
    mine.recent.map((r) => r.error_code),
    ['upstream_error'],
  )
  assert.deepEqual(mine.ingress_hits, [])
  const all = repo.windowStats().error_collection
  assert.equal(all.recent.length, 3)
  assert.deepEqual(all.ingress_hits.map((h) => h.ip).sort(), ['198.51.100.7', '203.0.113.9'])
})

test('active sessions flag one-off (single request, no tools) apart without merging, newest first', () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  seed(db, [
    { created_at: iso(1_000), outbound_session_id: 'side-1', api_key_id: 'k1', has_tools: 0 },
    { created_at: iso(2_000), outbound_session_id: 'side-2', api_key_id: 'k1', has_tools: 0 },
    { created_at: iso(50_000), outbound_session_id: 'main-1', api_key_id: 'k1', has_tools: 1 },
    { created_at: iso(40_000), outbound_session_id: 'two-1', api_key_id: 'k1', has_tools: 0 },
    { created_at: iso(30_000), outbound_session_id: 'two-1', api_key_id: 'k1', has_tools: 0 },
  ])
  const active = new UsageLogsView(db).activeSessions({ now })
  assert.equal(active.total, 4)
  assert.equal(active.oneOffTotal, 2)
  // Recency only: the panel demotes one-offs itself, the statistics feed must not.
  assert.deepEqual(
    active.sessions.map((s) => [s.sessionId, s.oneOff]),
    [
      ['side-1', true],
      ['side-2', true],
      ['two-1', false],
      ['main-1', false],
    ],
  )
})

test('active sessions: a conversation with turns before the window is not one-off (#1390 follow-up)', async () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  const min = 60_000
  seed(db, [
    // 3-turn conversation keyed by the caller's session id: two tool turns 20 and 10
    // minutes ago, then a plain message 1 minute ago, the only turn inside the window.
    { created_at: iso(20 * min), session_id: 'conv-cs', outbound_session_id: 'out-a', has_tools: 1 },
    { created_at: iso(10 * min), session_id: 'conv-cs', outbound_session_id: 'out-b', has_tools: 1 },
    { created_at: iso(1 * min), session_id: 'conv-cs', outbound_session_id: 'out-c', has_tools: 0 },
    // Same shape keyed by the outbound id (no caller session id) ...
    { created_at: iso(12 * min), outbound_session_id: 'conv-out', has_tools: 1 },
    { created_at: iso(50_000), outbound_session_id: 'conv-out', has_tools: 0 },
    // ... and by the outbound id behind the third-party placeholder session id.
    { created_at: iso(15 * min), session_id: '第三方', outbound_session_id: 'conv-3p', has_tools: 0 },
    { created_at: iso(40_000), session_id: '第三方', outbound_session_id: 'conv-3p', has_tools: 0 },
    // A real side request: nothing under its key before the window.
    { created_at: iso(30_000), outbound_session_id: 'side-1', has_tools: 0 },
    // An older row that shares side-2's outbound id but belongs to another caller
    // session is not side-2's history.
    { created_at: iso(9 * min), session_id: 'other-conv', outbound_session_id: 'side-2', has_tools: 1 },
    { created_at: iso(20_000), outbound_session_id: 'side-2', has_tools: 0 },
  ])
  const view = new UsageLogsView(db)
  const active = view.activeSessions({ now })
  assert.equal(active.total, 5)
  assert.equal(active.oneOffTotal, 2)
  assert.deepEqual(
    active.sessions.map((s) => [s.sessionId, s.oneOff, s.requests]),
    [
      ['side-2', true, 1],
      ['side-1', true, 1],
      ['conv-3p', false, 1],
      ['conv-out', false, 1],
      ['conv-cs', false, 1],
    ],
  )

  // The statistics panel reads the first rows: the newest requests stay in, one-off or not.
  const top2 = view.activeSessions({ now, limit: 2 })
  assert.equal(top2.total, 5)
  assert.equal(top2.oneOffTotal, 2)
  assert.deepEqual(
    top2.sessions.map((s) => s.sessionId),
    ['side-2', 'side-1'],
  )

  // Same counts and order through the cached/live overlay path.
  const viaAsync = await view.activeSessionsAsync({ now, bypass: true })
  assert.equal(viaAsync.total, 5)
  assert.equal(viaAsync.oneOffTotal, 2)
  assert.deepEqual(
    viaAsync.sessions.map((s) => [s.sessionId, s.oneOff]),
    active.sessions.map((s) => [s.sessionId, s.oneOff]),
  )
})

test("active sessions: another tenant's history does not change this tenant's one-off flags", () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  const min = 60_000
  seed(db, [
    // u2 used both keys before the window; for u1 each is a first, tool-less request.
    { created_at: iso(20 * min), session_id: 'shared-cs', outbound_session_id: 'x1', has_tools: 1, user_id: 'u2' },
    { created_at: iso(20 * min), outbound_session_id: 'shared-out', has_tools: 1, user_id: 'u2' },
    { created_at: iso(60_000), session_id: 'shared-cs', outbound_session_id: 'x2', has_tools: 0, user_id: 'u1' },
    { created_at: iso(50_000), outbound_session_id: 'shared-out', has_tools: 0, user_id: 'u1' },
    // u1's own history still counts.
    { created_at: iso(20 * min), session_id: 'own-cs', outbound_session_id: 'x3', has_tools: 1, user_id: 'u1' },
    { created_at: iso(40_000), session_id: 'own-cs', outbound_session_id: 'x4', has_tools: 0, user_id: 'u1' },
  ])
  const view = new UsageLogsView(db)
  const mine = view.activeSessions({ now, owner_user_id: 'u1' })
  assert.deepEqual(
    mine.sessions.map((s) => [s.sessionId, s.oneOff]),
    [
      ['own-cs', false],
      ['shared-out', true],
      ['shared-cs', true],
    ],
  )
  assert.equal(mine.oneOffTotal, 2)
  // The global view sees every tenant's rows.
  assert.equal(view.activeSessions({ now }).oneOffTotal, 0)
})

test('active sessions: scheduler history survives an outbound id change before the window', async () => {
  for (const sessionId of [null, '', '第三方']) {
    const db = freshDb()
    const now = Date.now()
    const iso = (ago) => new Date(now - ago).toISOString()
    const conversation = { session_id: sessionId, scheduler_session_id: 'sched-history', api_key_id: 'k1' }
    seed(db, [
      { ...conversation, created_at: iso(20 * 60_000), outbound_session_id: 'out-a', has_tools: 1 },
      { ...conversation, created_at: iso(10 * 60_000), outbound_session_id: 'out-a', has_tools: 1 },
      { ...conversation, created_at: iso(60_000), outbound_session_id: 'out-b', has_tools: 0 },
    ])
    const view = new UsageLogsView(db)
    for (const owner_user_id of [null, 'u1']) {
      const active = view.activeSessions({ now, owner_user_id })
      assert.equal(active.total, 1)
      assert.equal(active.oneOffTotal, 0)
      assert.deepEqual(
        active.sessions.map((s) => [s.sessionId, s.oneOff, s.requests]),
        [['out-b', false, 1]],
      )
      const viaAsync = await view.activeSessionsAsync({ now, owner_user_id, bypass: true })
      assert.equal(viaAsync.oneOffTotal, 0)
      assert.equal(viaAsync.sessions[0].oneOff, false)
    }
  }
})

test('active sessions: a scheduler key with no history stays one-off', () => {
  const db = freshDb()
  const now = Date.now()
  seed(db, [
    {
      created_at: new Date(now - 20 * 60_000).toISOString(),
      scheduler_session_id: 'other-sched',
      outbound_session_id: 'old-out',
      has_tools: 1,
    },
    {
      created_at: new Date(now - 60_000).toISOString(),
      scheduler_session_id: 'new-sched',
      outbound_session_id: 'new-out',
      has_tools: 0,
    },
  ])
  const active = new UsageLogsView(db).activeSessions({ now })
  assert.equal(active.total, 1)
  assert.equal(active.oneOffTotal, 1)
  assert.deepEqual(
    active.sessions.map((s) => [s.sessionId, s.oneOff]),
    [['new-out', true]],
  )
})

test("active sessions: another tenant's scheduler history does not change this tenant's one-off flag", () => {
  const db = freshDb()
  const now = Date.now()
  const conversation = { scheduler_session_id: 'shared-sched', has_tools: 0 }
  seed(db, [
    {
      ...conversation,
      created_at: new Date(now - 20 * 60_000).toISOString(),
      outbound_session_id: 'other-out',
      user_id: 'u2',
      api_key_id: 'k2',
      has_tools: 1,
    },
    {
      ...conversation,
      created_at: new Date(now - 60_000).toISOString(),
      outbound_session_id: 'my-out',
      user_id: 'u1',
      api_key_id: 'k1',
    },
  ])
  const view = new UsageLogsView(db)
  const mine = view.activeSessions({ now, owner_user_id: 'u1' })
  assert.equal(mine.oneOffTotal, 1)
  assert.deepEqual(
    mine.sessions.map((s) => [s.sessionId, s.oneOff]),
    [['my-out', true]],
  )
  assert.equal(view.activeSessions({ now }).oneOffTotal, 0)
})

test('failed_only filter matches committed HTTP 200 failed terminals without altering exclude_status_200 (#1213)', () => {
  const db = freshDb()
  const rows = seed(db, [
    { status: 200, final_state: 'verified' },
    { status: 200, final_state: null },
    { status: 200, final_state: 'rejected', error_code: 'slot_busy' },
    { status: 200, final_state: 'incomplete' },
    { status: 200, final_state: 'failed', error_code: 'gemini_tool_call_required' },
    { status: 529, final_state: 'rejected', error_code: 'slot_busy' },
  ])
  const view = new UsageLogsView(db)
  const ids = (f) =>
    view
      .listBatch(f)
      .logs.map((r) => r.id)
      .sort()

  // exclude_status_200 stays pure HTTP status filtering.
  assert.deepEqual(ids({ exclude_status_200: true }), [rows[5].id])

  // failed_only includes non-2xx AND committed 200 rows whose final_state is not verified,
  // while leaving verified and legacy unrecorded-terminal 200 rows out.
  assert.deepEqual(ids({ failed_only: true }), [rows[2].id, rows[3].id, rows[4].id, rows[5].id].sort())

  // Combining status_code=200 + failed_only isolates committed 200 streaming failures.
  assert.deepEqual(ids({ status_code: '200', failed_only: true }), [rows[2].id, rows[3].id, rows[4].id].sort())
})

test('account_id and model filters use two-branch UNION ALL without duplicates across keyset pages', () => {
  const db = freshDb()
  const rows = seed(db, [
    { account_id: 'acc-a', final_account_id: 'acc-a', model: 'claude-opus-4', requested_model: 'claude-opus-4' },
    { account_id: 'acc-b', final_account_id: 'acc-a', model: 'claude-sonnet-4', requested_model: 'opus-alias' },
    { account_id: null, final_account_id: 'acc-a', model: 'opus-alias', requested_model: 'opus-alias' },
    { account_id: 'acc-a', final_account_id: null, model: 'claude-haiku-4', requested_model: 'haiku' },
    { account_id: 'acc-b', final_account_id: 'acc-b', model: 'claude-haiku-4', requested_model: 'haiku' },
  ])
  const sqls = []
  const spyDb = {
    prepare(sql) {
      sqls.push(String(sql))
      return db.prepare(sql)
    },
  }
  const view = new UsageLogsView(spyDb)
  const accAll = pageAll(view, { account_id: 'acc-a', limit: 2 })
  assert.deepEqual(
    accAll.seen.map((r) => r.id),
    [rows[3].id, rows[2].id, rows[1].id, rows[0].id],
  )
  assert.ok(
    sqls.some((s) => /\bUNION ALL\b/i.test(s) && /account_id = \?/.test(s) && /final_account_id = \?/.test(s)),
    'account_id filter must use two-branch UNION ALL top-N query',
  )

  sqls.length = 0
  const modelAll = pageAll(view, { model: 'opus-alias', limit: 1 })
  assert.deepEqual(
    modelAll.seen.map((r) => r.id),
    [rows[2].id, rows[1].id],
  )
  assert.ok(
    sqls.some((s) => /\bUNION ALL\b/i.test(s) && /model = \?/.test(s) && /requested_model = \?/.test(s)),
    'model filter must use two-branch UNION ALL top-N query',
  )
})

test('listBatchAsync deduplicates live entries against PG page before filtering and name lookup', async () => {
  const db = freshDb()
  const [persisted] = seed(db, [{ account_id: 'acc-a', user_id: 'u1', api_key_id: 'k1', status: 200 }])
  const liveLogs = {
    async listLiveAndRecent() {
      return [
        // Duplicate of persisted PG row with an extra user_id that should never be looked up or kept
        {
          request_id: persisted.request_id,
          created_at: persisted.created_at,
          user_id: 'u-duplicate-ghost',
          status: 200,
          in_flight: false,
        },
        // Genuinely new in-flight entry
        {
          request_id: 'req-live-only',
          created_at: new Date(Date.parse(persisted.created_at) + 5000).toISOString(),
          user_id: 'u2',
          api_key_id: 'k2',
          vm_id: 'vm-b',
          account_id: 'acc-b',
          in_flight: true,
          _live: { phase: 'streaming', started_at: Date.parse(persisted.created_at) + 5000, vm_id: 'vm-b' },
        },
      ]
    },
  }
  const lookedUpUsers = []
  const fakeCache = {
    liveLogs,
    entity: {
      async getEntityNames(_domain, ids, loader) {
        if (_domain === 'users') lookedUpUsers.push(...ids)
        return loader(ids)
      },
    },
  }
  const view = new UsageLogsView(db, { cache: fakeCache })
  const res = await view.listBatchAsync({ limit: 10 }, { cache: fakeCache })
  assert.deepEqual(
    res.logs.map((r) => r.requestId),
    ['req-live-only', persisted.request_id],
  )
  assert.equal(res.logs[0].inFlight, true)
  assert.equal(res.logs[1].inFlight, false)
  assert.equal(
    lookedUpUsers.includes('u-duplicate-ghost'),
    false,
    'PG-shadowed live entry must be dropped before name lookup',
  )
})

test('slot_identities hydrates canonical slot codes (g-01, vm-a-01, vm-c-01) across logs, chains, live rows, active sessions, filterOptions, and export', async () => {
  const db = freshDb()
  const now = Date.now()
  const gemActiveRaw = 'gemini-a1b2c3d4e5f60718293a4b5c'
  const gemActiveSlot = `gemini:${gemActiveRaw}`
  const gemOldRaw = 'gemini-000000000000000000000001'
  const gemOldSlot = `gemini:${gemOldRaw}`

  db.exec(`
    INSERT INTO slot_identities (slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at) VALUES
      ('vm-a', 'vm-a', 'anthropic', 1, 'vm-a-01', 'bob@anthropic.test', 'Prod Claude', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
      ('vm-b', 'vm-b', 'openai', 1, 'vm-c-01', 'carol@openai.test', 'Prod Codex', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
      ('${gemActiveSlot}', '${gemActiveRaw}', 'gemini', 1, 'g-01', 'alice@gmail.com', 'My Gemini', 1, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'),
      ('${gemOldSlot}', '${gemOldRaw}', 'gemini', 1, 'g-01', 'old-alice@gmail.com', 'Old Gemini', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
    INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at) VALUES ('${gemActiveRaw}', 'u1', '2026-01-01T00:00:00Z');
  `)

  const [gemRow, gemOldRow, codexRow] = seed(db, [
    {
      created_at: new Date(now - 20_000).toISOString(),
      vm_id: gemActiveSlot,
      account_id: gemActiveRaw,
      final_account_id: gemActiveRaw,
      session_id: 's-gem',
      outbound_session_id: 'out-gem',
      via: 'craggemini',
      model: 'gemini-2.5-pro',
      duration_ms: 1000,
    },
    {
      created_at: new Date(now - 30_000).toISOString(),
      vm_id: gemOldSlot,
      account_id: gemOldRaw,
      final_account_id: gemOldRaw,
      via: 'craggemini',
      model: 'gemini-2.5-pro',
    },
    {
      created_at: new Date(now - 10_000).toISOString(),
      vm_id: 'vm-b',
      account_id: 'vm-b',
      final_account_id: 'vm-b',
      via: 'codex-kernel',
      model: 'gpt-5.4',
    },
  ])

  const before = (row, ms) => new Date(Date.parse(row.created_at) - ms).toISOString()
  const insAtt = db.prepare(
    'INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, selection_reason, downstream_committed) VALUES (?, ?, ?, ?, ?, ?, ?)',
  )
  insAtt.run(gemRow.request_id, 1, gemActiveSlot, gemActiveRaw, before(gemRow, 500), 'rust-scheduler', 1)

  const view = new UsageLogsView(db)
  const logs = view.listBatch({}).logs
  const byReq = (reqId) => logs.find((r) => r.requestId === reqId)

  const g = byReq(gemRow.request_id)
  assert.equal(g.vmCode, 'g-01')
  assert.equal(g.vmName, 'g-01')
  assert.equal(g.vmEmail, 'alice@gmail.com')
  assert.equal(g.vmDisplayName, 'My Gemini')
  assert.equal(g.providerName, 'alice@gmail.com')
  assert.equal(g.providerChain.length, 1)
  assert.equal(g.providerChain[0].vmCode, 'g-01')
  assert.equal(g.providerChain[0].vmName, 'g-01')
  assert.equal(g.providerChain[0].providerName, 'alice@gmail.com')

  // Historical inactive Gemini row still resolves cleanly to g-01.
  const gOld = byReq(gemOldRow.request_id)
  assert.equal(gOld.vmCode, 'g-01')
  assert.equal(gOld.vmName, 'g-01')
  assert.equal(gOld.vmEmail, 'old-alice@gmail.com')

  // Codex row resolves to vm-c-01 and email instead of raw vm-b.
  const c = byReq(codexRow.request_id)
  assert.equal(c.vmCode, 'vm-c-01')
  assert.equal(c.vmName, 'vm-c-01')
  assert.equal(c.vmEmail, 'carol@openai.test')
  assert.equal(c.providerName, 'carol@openai.test')

  // Active sessions hydrate vmCode and vmEmail.
  const active = view.activeSessions({ now })
  const gemSess = active.sessions.find((s) => s.sessionId === 's-gem')
  assert.equal(gemSess.vmCode, 'g-01')
  assert.equal(gemSess.vmName, 'g-01')
  assert.equal(gemSess.vmEmail, 'alice@gmail.com')

  // Live in-flight Gemini entry hydrates vmCode & active_provider cleanly.
  const liveCache = {
    liveLogs: {
      async listLiveAndRecent() {
        return [
          {
            request_id: 'req-live-gem',
            created_at: new Date(now).toISOString(),
            vm_id: gemActiveSlot,
            account_id: gemActiveRaw,
            in_flight: true,
            _live: {
              phase: 'streaming',
              started_at: now - 100,
              vm_id: gemActiveSlot,
              account_id: gemActiveRaw,
              active_provider: gemActiveSlot,
            },
          },
        ]
      },
    },
  }
  const liveRes = await view.listBatchAsync({ limit: 10 }, { cache: liveCache, now })
  const liveGem = liveRes.logs.find((r) => r.requestId === 'req-live-gem')
  assert.equal(liveGem.vmCode, 'g-01')
  assert.equal(liveGem.vmName, 'g-01')
  assert.equal(liveGem.vmEmail, 'alice@gmail.com')
  assert.equal(liveGem._live.active_provider, 'g-01')

  // Admin filterOptions includes Anthropic, OpenAI, and Gemini in deterministic (provider, seq) order.
  const adminOpts = view.filterOptions({})
  assert.deepEqual(
    adminOpts.vms.map((v) => ({ id: v.id, code: v.code, email: v.email, provider: v.provider })),
    [
      { id: 'vm-a', code: 'vm-a-01', email: 'bob@anthropic.test', provider: 'anthropic' },
      { id: 'vm-b', code: 'vm-c-01', email: 'carol@openai.test', provider: 'openai' },
      { id: gemActiveSlot, code: 'g-01', email: 'alice@gmail.com', provider: 'gemini' },
    ],
  )
  const tenantOpts = view.filterOptions({ owner_user_id: 'u1' })
  assert.ok(tenantOpts.vms.some((v) => v.id === gemActiveSlot && v.code === 'g-01'))

  // Export hydrates vm_code and account_email.
  const exported = view.exportRows({}).items
  const expGem = exported.find((r) => r.request_id === gemRow.request_id)
  assert.equal(expGem.vm_code, 'g-01')
  assert.equal(expGem.account_email, 'alice@gmail.com')

  // UsageLogsRepo.vmOwnerOf resolves gemini_environment_owners for both prefixed and raw Gemini IDs.
  const repo = new UsageLogsRepo(db)
  assert.equal(repo.vmOwnerOf(gemActiveSlot), 'u1')
  assert.equal(repo.vmOwnerOf(gemActiveRaw), 'u1')
})

test('toolContinuations hydration queries only craggemini rows with tool_continuations in SQL', async (t) => {
  const db = freshDb()
  const savedPrepare = db.prepare
  t.after(() => {
    db.prepare = savedPrepare
  })

  const [claudeToolRow, gemPlainRow, gemFoldedRow] = seed(db, [
    {
      request_id: 'req-claude-tools',
      via: 'crag',
      has_tools: 1,
      model: 'claude-sonnet-4',
    },
    {
      request_id: 'req-gem-plain',
      via: 'craggemini',
      has_tools: 1,
      protocol: 'google.gemini',
      model: 'gemini-2.5-pro',
      vm_id: 'gemini:env-1',
    },
    {
      request_id: 'req-gem-folded',
      via: 'craggemini',
      has_tools: 1,
      protocol: 'google.gemini',
      model: 'gemini-2.5-pro',
      vm_id: 'gemini:env-1',
    },
  ])

  const contPayload = JSON.stringify({
    hop_meta: {
      tool_continuations: [
        {
          request_id: 'req-drain-1',
          ts: '2026-01-01T00:00:05.000Z',
          duration_ms: 42,
          conversation_id: 'cs_0123456789abcdef01234567',
          tools: ['Read'],
        },
      ],
    },
  })
  const plainPayload = JSON.stringify({ request: { body: { large: 'x'.repeat(2048) } } })
  const ins = db.prepare('INSERT INTO request_log_debug (request_id, ts, record_json) VALUES (?, ?, ?)')
  ins.run(claudeToolRow.request_id, claudeToolRow.created_at, contPayload)
  ins.run(gemPlainRow.request_id, gemPlainRow.created_at, plainPayload)
  ins.run(gemFoldedRow.request_id, gemFoldedRow.created_at, contPayload)

  const debugQueries = []
  const origPrepare = db.prepare.bind(db)
  db.prepare = (sql) => {
    const stmt = origPrepare(sql)
    if (!sql.includes('FROM request_log_debug')) return stmt
    return new Proxy(stmt, {
      get(target, prop, receiver) {
        if (prop === 'all') {
          return (...args) => {
            const rows = target.all(...args)
            debugQueries.push({ sql, args, returnedIds: rows.map((r) => r.request_id) })
            return rows
          }
        }
        const val = Reflect.get(target, prop, receiver)
        return typeof val === 'function' ? val.bind(target) : val
      },
    })
  }

  const view = new UsageLogsView(db)
  for (const page of [view.listBatch({ limit: 10 }), await view.listBatchAsync({ limit: 10 })]) {
    const byId = new Map(page.logs.map((r) => [r.requestId, r]))
    assert.equal(byId.get('req-claude-tools')?.toolContinuations, undefined)
    assert.equal(byId.get('req-gem-plain')?.toolContinuations, undefined)
    assert.deepEqual(byId.get('req-gem-folded')?.toolContinuations, [
      {
        requestId: 'req-drain-1',
        ts: '2026-01-01T00:00:05.000Z',
        durationMs: 42,
        conversationId: 'cs_0123456789abcdef01234567',
        tools: ['Read'],
      },
    ])
  }

  assert.equal(debugQueries.length, 2)
  for (const q of debugQueries) {
    assert.match(q.sql, /record_json LIKE \?/)
    // Non-craggemini has_tools rows are never queried, and plain craggemini debug rows stay in SQLite.
    assert.deepEqual(q.args, ['req-gem-folded', 'req-gem-plain', '%"tool_continuations"%'])
    assert.deepEqual(q.returnedIds, ['req-gem-folded'])
  }

  // Pages with only non-craggemini tool rows issue zero request_log_debug queries.
  debugQueries.length = 0
  const claudeOnly = view.listBatch({ limit: 10, model: 'claude-sonnet-4' })
  assert.equal(claudeOnly.logs.length, 1)
  assert.equal(debugQueries.length, 0)
})

test('conversations without a caller session id group by scheduler session; historical 第三方 rows stay apart', () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  seed(db, [
    // One conversation that changed accounts: new outbound id, same scheduler id.
    { created_at: iso(30_000), scheduler_session_id: 'sched-1', outbound_session_id: 'gc_a', vm_id: 'vm-a' },
    { created_at: iso(20_000), scheduler_session_id: 'sched-1', outbound_session_id: 'gc_b', vm_id: 'vm-b' },
    { created_at: iso(15_000), scheduler_session_id: 'sched-2', outbound_session_id: 'gc_c' },
    // Rows written before the column existed.
    { created_at: iso(50_000), session_id: '第三方', outbound_session_id: 'gc_old1' },
    { created_at: iso(45_000), session_id: '第三方', outbound_session_id: 'gc_old2' },
    // The same conversation on both sides of the upgrade.
    { created_at: iso(60_000), session_id: '第三方', outbound_session_id: 'gc_c' },
    // Unrelated conversations served by one batch member.
    { created_at: iso(10_000), scheduler_session_id: 'p:anthropic:kk1:bg:s:ab#0', outbound_session_id: 'batch-1' },
    { created_at: iso(5_000), scheduler_session_id: 'p:anthropic:kk1:bg:s:ab#0', outbound_session_id: 'batch-2' },
  ])
  const view = new UsageLogsView(db)
  const active = view.activeSessions({ now })
  assert.deepEqual(active.sessions.map((s) => [s.sessionId, s.requests, s.clientSessionId]).sort(), [
    ['batch-1', 1, null],
    ['batch-2', 1, null],
    ['gc_b', 2, null],
    ['gc_c', 2, null],
    ['gc_old1', 1, null],
    ['gc_old2', 1, null],
  ])
  assert.equal(active.total, 6)
  assert.ok(view.listBatch({ limit: 20 }).logs.every((r) => r.clientSessionId === null))
})

test('an active session that changed accounts drills down to all of its requests, for its own tenant only', () => {
  const db = freshDb()
  const now = Date.now()
  const iso = (ago) => new Date(now - ago).toISOString()
  const before = { scheduler_session_id: 'sched-1', outbound_session_id: 'gc_a', vm_id: 'vm-a' }
  const after = { scheduler_session_id: 'sched-1', outbound_session_id: 'gc_b', vm_id: 'vm-b' }
  const rows = seed(db, [
    { ...before, created_at: iso(30_000), user_id: 'u1', api_key_id: 'k1' },
    { ...after, created_at: iso(20_000), user_id: 'u1', api_key_id: 'k1' },
    { ...before, created_at: iso(10_000), user_id: 'u2', api_key_id: 'k2' },
    { created_at: iso(5_000), session_id: 'caller-1', outbound_session_id: 'out-1', user_id: 'u1', api_key_id: 'k1' },
  ])
  const view = new UsageLogsView(db)
  const sessions = view.activeSessions({ now, owner_user_id: 'u1' }).sessions
  const moved = sessions.find((s) => s.sessionId === 'gc_b')
  assert.equal(moved.requests, 2)
  const logs = view.listBatch({ session_id: moved.filterId ?? moved.sessionId, owner_user_id: 'u1' }).logs
  assert.deepEqual(
    logs.map((r) => r.id),
    [rows[1].id, rows[0].id],
  )
  assert.equal(sessions.find((s) => s.clientSessionId)?.filterId, 'caller-1')
})

test('async helpers fall back to sync without pgPool and overview preserves Asia/Kolkata (+05:30) midnight boundaries', async () => {
  const db = freshDb()
  // 2026-03-10T18:32:00.000Z === 2026-03-11 00:02:00 IST (+05:30).
  // Kolkata local midnight is 18:30:00Z; the 5-minute active window starts at 18:27:00Z (crosses midnight!).
  const now = Date.parse('2026-03-10T18:32:00.000Z')
  seed(db, [
    // Yesterday same-time in IST: 2026-03-10 00:01 IST (2026-03-09T18:31Z) -> counts in yesterday
    { created_at: '2026-03-09T18:31:00.000Z', total_cost: 3, duration_ms: 100, user_id: 'u1', api_key_id: 'k1' },
    // Yesterday after same-time in IST: 2026-03-10 00:05 IST (2026-03-09T18:35Z) -> excluded from yesterday
    { created_at: '2026-03-09T18:35:00.000Z', total_cost: 9, duration_ms: 900, user_id: 'u1', api_key_id: 'k1' },
    // 2 minutes before IST midnight (23:58 IST): counts in 5m activeSessions, NOT in todayRequests
    {
      created_at: '2026-03-10T18:28:00.000Z',
      total_cost: 5,
      outbound_session_id: 'ist-pre-midnight',
      user_id: 'u1',
      api_key_id: 'k1',
    },
    // 1 minute after IST midnight (00:01:30 IST): counts in today, 5m active, and 1m rpm
    {
      created_at: '2026-03-10T18:31:30.000Z',
      total_cost: 7,
      duration_ms: 200,
      outbound_session_id: 'ist-after-midnight',
      user_id: 'u1',
      api_key_id: 'k1',
    },
  ])

  const view = new UsageLogsView(db)
  const syncOv = view.overview({ tz: 'Asia/Kolkata', now, owner_user_id: 'u1' })
  const asyncOv = await view.overviewAsync({ tz: 'Asia/Kolkata', now, owner_user_id: 'u1' })
  assert.equal(syncOv.todayRequests, 1)
  assert.equal(syncOv.todayCost, 7)
  assert.equal(syncOv.yesterdayRequests, 1)
  assert.equal(syncOv.yesterdayCost, 3)
  assert.equal(syncOv.activeSessions, 2)
  assert.equal(syncOv.rpm, 1)
  assert.deepEqual(asyncOv, { ...syncOv, inflightCount: 0, inflight_count: 0 })

  const sum = await view.summaryAsync({ owner_user_id: 'u1' })
  assert.equal(sum.totalRequests, 4)
  assert.equal(sum.totalCost, 24)
  const sugg = await view.sessionSuggestionsAsync({ q: 'ist-', owner_user_id: 'u1' })
  assert.deepEqual(sugg, ['ist-after-midnight', 'ist-pre-midnight'])
})

test('UsageLogsView native async pgPool path executes 0 sync db.prepare calls, omits COALESCE(api_key_id) and IFNULL, and writes back on bypass', async () => {
  const poisonDb = {
    engine: 'postgres',
    prepare(sql) {
      throw new Error(`sync db.prepare must not be called when pgPool is present: ${sql}`)
    },
  }
  const client = new MultiTierCacheClient({ redisConfig: null, cacheConfig: { enabled: true } })
  const cache = {
    client,
    dashboard: new DashboardCache(client),
    entity: new EntityCache(client),
    liveLogs: new LiveLogCache(client),
  }

  let dynamicModels = ['claude-sonnet-4']
  let dynamicTodayReqs = 1
  let throwDebugAndKeys = false
  const executed = []
  const liveNow = Date.now()
  const istNow = Date.parse('2026-03-10T18:32:00.000Z') // 00:02 IST (+05:30)

  const spyPool = {
    async query(sql, params = []) {
      const text = String(sql)
      executed.push({ sql: text, params })
      if (text.includes('FROM refusal_evidence_logs')) {
        if (params[0] === 'req-archived') {
          return {
            rows: [
              {
                request_id: 'req-archived',
                summary_json: JSON.stringify({
                  id: 'log_arch_1',
                  request_id: 'req-archived',
                  created_at: '2026-03-10T18:00:00.000Z',
                  status: 403,
                  error_code: 'refusal_guard',
                  final_state: 'refusal_guard',
                  api_key_id: 'k1',
                  model: 'claude-sonnet-4',
                }),
                attempts_json: JSON.stringify([
                  {
                    request_id: 'req-archived',
                    attempt_no: 1,
                    vm_id: 'vm-a',
                    account_id: 'acc-a',
                    started_at: '2026-03-10T17:59:59.500Z',
                    downstream_committed: 0,
                  },
                ]),
              },
            ],
          }
        }
        return { rows: [] }
      }
      if (text.includes('SELECT 1 AS ok FROM api_keys')) {
        return { rows: params[0] === 'k1' && params[1] === 'u1' ? [{ ok: 1 }] : [] }
      }
      const trimmed = text.trim()
      if (trimmed.startsWith('SELECT id FROM api_keys WHERE user_id = $1')) {
        if (throwDebugAndKeys) throw new Error('transient api_keys error')
        return { rows: [{ id: 'k1' }] }
      }
      if (text.includes('FROM request_log_debug')) {
        if (throwDebugAndKeys) throw new Error('transient debug error')
        return {
          rows: [
            {
              request_id: 'req-gem-1',
              record_json: JSON.stringify({
                hop_meta: {
                  tool_continuations: [
                    { request_id: 'req-drain', ts: '2026-03-10T18:31:00.000Z', duration_ms: 12, tools: ['Read'] },
                  ],
                },
              }),
            },
          ],
        }
      }
      if (text.includes('FROM request_attempts')) {
        if (!Array.isArray(params[0]) || !params[0].includes('req-gem-1')) return { rows: [] }
        return {
          rows: [
            {
              request_id: 'req-gem-1',
              attempt_no: 1,
              vm_id: 'gemini:g1',
              account_id: 'g1',
              started_at: '2026-03-10T18:30:59.500Z',
              selection_reason: 'sticky',
              downstream_committed: 1,
            },
          ],
        }
      }
      if (text.includes('FROM users WHERE id = ANY')) return { rows: [{ id: 'u1', username: 'alice', email: 'a@x' }] }
      if (text.includes('FROM api_keys WHERE id = ANY')) return { rows: [{ id: 'k1', name: 'alice-key' }] }
      if (text.includes('FROM vms WHERE id = ANY')) return { rows: [{ id: 'vm-a', name: 'Slot A' }] }
      if (text.includes('FROM accounts WHERE id = ANY')) {
        return { rows: [{ id: 'acc-a', email: 'a@pool', name: 'A' }] }
      }
      if (text.includes('FROM slot_identities WHERE slot_id = ANY')) {
        return {
          rows: [
            {
              slot_id: 'gemini:g1',
              raw_id: 'g1',
              provider: 'gemini',
              slot_seq: 1,
              slot_code: 'g-01',
              email: 'gem@example.test',
              display_name: 'Gem 1',
              active: 1,
              created_at: '2026-01-01T00:00:00Z',
              updated_at: '2026-01-01T00:00:00Z',
            },
          ],
        }
      }
      if (text.includes('WITH recent AS MATERIALIZED')) {
        return {
          rows: [
            ...dynamicModels.map((m) => ({ kind: 'model', v: m })),
            { kind: 'protocol', v: 'anthropic.messages' },
            { kind: 'path', v: '/v1/messages' },
            { kind: 'status', v: '200' },
            { kind: 'vm_id', v: 'gemini:g1' },
            ...(params.length ? [{ kind: 'final_account_id', v: 'acc-a' }] : []),
          ],
        }
      }
      if (text.includes('FROM users')) return { rows: [{ id: 'u1', username: 'alice', email: 'a@x' }] }
      if (trimmed.startsWith('SELECT id, name, user_id FROM api_keys')) {
        return { rows: [{ id: 'k1', name: 'alice-key', user_id: 'u1' }] }
      }
      if (text.includes('FROM gemini_environment_owners')) return { rows: [{ env_id: 'g1' }] }
      if (text.includes('FROM slot_identities')) return { rows: [{ slot_id: 'gemini:g1', active: 1 }] }
      if (text.includes('FROM vms')) return { rows: [{ id: 'vm-a' }] }
      if (text.includes('FROM accounts')) return { rows: [{ id: 'acc-a' }] }
      if (text.includes('FILTER (WHERE created_at >= $3)')) {
        return {
          rows: [
            {
              requests: dynamicTodayReqs,
              errors: 0,
              cost: dynamicTodayReqs * 2,
              actual_cost: dynamicTodayReqs * 2,
              input_tokens: 10,
              output_tokens: 5,
              cache_read_tokens: 40,
              cache_creation_tokens: 10,
              cache_creation_5m_tokens: 10,
              cache_creation_1h_tokens: 0,
              prompt_tokens: 60,
              avg_duration_ms: 120.4,
              avg_ttft_ms: 25.6,
              active_sessions: 2,
              rpm: 1,
            },
          ],
        }
      }
      if (text.includes('AVG(duration_ms) AS avg_duration_ms') && !text.includes('avg_ttft_ms')) {
        return { rows: [{ requests: 3, cost: 6, avg_duration_ms: 99.6 }] }
      }
      if (text.includes('AS avg_ttft_ms')) {
        return {
          rows: [
            {
              requests: 2,
              success: 2,
              errors: 0,
              cost: 4,
              actual_cost: 4,
              input_tokens: 10,
              output_tokens: 20,
              cache_creation_tokens: 5,
              cache_read_tokens: 15,
              cache_creation_5m_tokens: 5,
              cache_creation_1h_tokens: 0,
              prompt_tokens: 30,
              avg_duration_ms: 80,
              avg_ttft_ms: 15,
            },
          ],
        }
      }
      if (text.includes('AS prompt_tokens FROM usage_logs')) {
        return {
          rows: [
            {
              id: 'log_1',
              status: 200,
              total_cost: 1.5,
              actual_cost: 1.5,
              input_tokens: 10,
              output_tokens: 5,
              cache_read_tokens: 20,
              cache_creation_tokens: 0,
              cache_creation_5m_tokens: 0,
              cache_creation_1h_tokens: 0,
              prompt_tokens: 30,
              duration_ms: 50,
              first_token_ms: 10,
            },
            {
              id: 'log_2',
              status: 429,
              error_code: 'quota_5h_safety',
              total_cost: 0,
              prompt_tokens: 0,
            },
          ],
        }
      }
      if (text.includes('SELECT outbound_session_id AS sid') || text.includes('SELECT sid FROM')) {
        return { rows: [{ sid: 'out-2' }, { sid: 'out-1' }] }
      }
      if (text.includes('ROW_NUMBER() OVER')) {
        return {
          rows: [
            {
              sid: 'sess-1',
              last_at: '2026-03-10T18:31:00.000Z',
              first_at: '2026-03-10T18:30:00.000Z',
              requests: 1,
              tokens: 50,
              cost: 1,
              one_off: 1,
              client_session_id: 'sess-1',
              outbound_ids: 'out-1',
              user_id: 'u1',
              api_key_id: 'k1',
              vm_id: 'gemini:g1',
              model: 'gemini-2.5-pro',
              status: 200,
              duration_ms: 80,
              account: 'g1',
              _total: 1,
              _one_off_total: 1,
            },
          ],
        }
      }
      if (text.includes('FROM usage_logs')) {
        if (params.includes('req-archived')) return { rows: [] }
        return {
          rows: [
            {
              id: 'log_gem_1',
              request_id: 'req-gem-1',
              created_at: '2026-03-10T18:31:00.000Z',
              user_id: 'u1',
              api_key_id: 'k1',
              vm_id: 'gemini:g1',
              account_id: 'g1',
              final_account_id: 'g1',
              via: 'craggemini',
              model: 'gemini-2.5-pro',
              status: 200,
              duration_ms: 1000,
              input_tokens: 100,
              output_tokens: 50,
              cache_read_tokens: 250_000,
              cache_creation_tokens: 1000,
              cache_creation_5m_tokens: 600,
              cache_creation_1h_tokens: 400,
              stream: 1,
              has_tools: 1,
            },
          ],
        }
      }
      throw new Error(`Unexpected SQL: ${text}`)
    },
  }

  await cache.liveLogs.startRequest('req-live-1', {
    started_at: liveNow - 500,
    created_at: new Date(liveNow - 500).toISOString(),
    user_id: 'u1',
    api_key_id: 'k1',
    vm_id: 'gemini:g1',
    account_id: 'g1',
    model: 'gemini-2.5-pro',
    path: '/v1/messages',
  })
  // Duplicate of persisted PG row must be shadowed by PG (dedup)
  await cache.liveLogs.startRequest('req-gem-1', {
    started_at: liveNow - 1000,
    created_at: new Date(liveNow - 1000).toISOString(),
    user_id: 'u1',
    api_key_id: 'k1',
    vm_id: 'gemini:g1',
    account_id: 'g1',
    model: 'gemini-2.5-pro',
    path: '/v1/messages',
  })

  const view = new UsageLogsView(poisonDb, { cache, pgPool: spyPool })

  // 1. listBatchAsync: UNION ALL splitOr + multi-id session ANY + cursor + live merge + toolContinuations
  const page1 = await view.listBatchAsync(
    {
      owner_user_id: 'u1',
      account_id: 'g1',
      model: 'gemini-2.5-pro',
      q: 'messages',
      limit: 10,
    },
    { now: liveNow },
  )
  assert.equal(page1.logs.length, 2)
  assert.equal(page1.logs[0].requestId, 'req-live-1')
  assert.equal(page1.logs[0].inFlight, true)
  const gemRow = page1.logs[1]
  assert.equal(gemRow.requestId, 'req-gem-1')
  assert.equal(gemRow.inFlight, false)
  assert.equal(gemRow.cacheReadInputTokens, 250_000)
  assert.equal(gemRow.cacheCreation5mInputTokens, 600)
  assert.equal(gemRow.cacheCreation1hInputTokens, 400)
  assert.equal(gemRow.cacheTtlApplied, 'mixed')
  assert.equal(gemRow.vmCode, 'g-01')
  assert.equal(gemRow.vmEmail, 'gem@example.test')
  assert.equal(gemRow.providerChain.length, 1)
  assert.equal(gemRow.toolContinuations?.length, 1)

  await view.listBatchAsync({
    owner_user_id: 'u1',
    session_id: 's1, s2',
    cursor_created_at: '2026-03-10T18:31:00.000Z',
    cursor_id: 'log_gem_1',
    limit: 5,
  })
  assert.ok(
    executed.some(
      (q) =>
        q.sql.includes('(created_at, id) < (') &&
        q.sql.includes('outbound_session_id = ANY(') &&
        q.sql.includes('COALESCE(error_code'),
    ),
  )

  // Archived refusal_evidence_logs fallback stays 100% async on pgPool
  const archived = await view.listBatchAsync({ owner_user_id: 'u1', request_id: 'req-archived' })
  assert.equal(archived.logs.length, 1)
  assert.equal(archived.logs[0].requestId, 'req-archived')
  assert.equal(archived.logs[0].providerChain.length, 1)

  // 2. summaryAsync (SQL-only and JS-scanned)
  const sqlSum = await view.summaryAsync({ owner_user_id: 'u1' })
  assert.equal(sqlSum.totalRequests, 2)
  assert.equal(sqlSum.cacheHitRate, 0.5)
  const scanView = new UsageLogsView(poisonDb, { mutedErrorClasses: ['auth', 'quota'], cache, pgPool: spyPool })
  const scanSum = await scanView.summaryAsync({ owner_user_id: 'u1' })
  assert.equal(scanSum.totalRequests, 1)
  assert.equal(scanSum.totalCost, 1.5)

  // 3. filterOptionsAsync: single narrow CTE + bypass:true SWR writeback (admin + tenant)
  const fo1 = await view.filterOptionsAsync({ owner_user_id: 'u1' })
  assert.deepEqual(fo1.models, ['claude-sonnet-4'])
  dynamicModels = ['claude-haiku-4', 'claude-sonnet-4']
  const foCached = await view.filterOptionsAsync({ owner_user_id: 'u1' })
  assert.deepEqual(foCached.models, ['claude-sonnet-4'])
  const foBypass = await view.filterOptionsAsync({ owner_user_id: 'u1', bypass: true })
  assert.deepEqual(foBypass.models, ['claude-haiku-4', 'claude-sonnet-4'])
  const foAfter = await view.filterOptionsAsync({ owner_user_id: 'u1' })
  assert.deepEqual(foAfter.models, ['claude-haiku-4', 'claude-sonnet-4'], 'bypass:true must write back to SWR')
  const foAdmin = await view.filterOptionsAsync({ bypass: true })
  assert.ok(foAdmin.vms.some((v) => v.id === 'gemini:g1' && v.code === 'g-01'))
  const cteQueries = executed.filter((q) => q.sql.includes('WITH recent AS MATERIALIZED'))
  assert.ok(cteQueries.length >= 3)
  for (const q of cteQueries) {
    assert.equal(/SELECT\s+\*\s+FROM\s+usage_logs/i.test(q.sql), false, 'filterOptions CTE must select narrow columns')
  }

  // 4. sessionSuggestionsAsync (prefix & empty)
  assert.deepEqual(await view.sessionSuggestionsAsync({ q: 'out-', owner_user_id: 'u1' }), ['out-2', 'out-1'])
  assert.deepEqual(await view.sessionSuggestionsAsync({ owner_user_id: 'u1' }), ['out-2', 'out-1'])

  // 5. activeSessionsAsync (uses pgPool including loadOwnerKeyIdsAsync)
  const active = await view.activeSessionsAsync({ owner_user_id: 'u1', now: istNow, bypass: true })
  assert.equal(active.total, 1)
  assert.equal(active.sessions[0].vmCode, 'g-01')

  // 6. overviewAsync: FILTER (WHERE ...), +05:30 crossing midnight, bypass:true writeback, exact midnight skips yesterday
  const ov1 = await view.overviewAsync({ tz: 'Asia/Kolkata', owner_user_id: 'u1', now: istNow })
  assert.equal(ov1.todayRequests, 1)
  assert.equal(ov1.yesterdayRequests, 3)
  assert.equal(ov1.inflightCount, 2)
  const ovRecentQ = executed.find((q) => q.sql.includes('FILTER (WHERE created_at >= $3)'))
  assert.equal(ovRecentQ.params[0], '2026-03-10T18:27:00.000Z') // recentStart = activeStart < todayStart
  assert.equal(ovRecentQ.params[2], '2026-03-10T18:30:00.000Z') // Kolkata midnight (+05:30)
  assert.equal(ovRecentQ.params[3], '2026-03-10T18:27:00.000Z')
  assert.equal(ovRecentQ.params[4], '2026-03-10T18:31:00.000Z')

  dynamicTodayReqs = 9
  assert.equal((await view.overviewAsync({ tz: 'Asia/Kolkata', owner_user_id: 'u1', now: istNow })).todayRequests, 1)
  assert.equal(
    (await view.overviewAsync({ tz: 'Asia/Kolkata', owner_user_id: 'u1', now: istNow, bypass: true })).todayRequests,
    9,
  )
  assert.equal((await view.overviewAsync({ tz: 'Asia/Kolkata', owner_user_id: 'u1', now: istNow })).todayRequests, 9)

  const beforeMidnightCount = executed.length
  const exactIstMidnight = Date.parse('2026-03-10T18:30:00.000Z')
  const ovMid = await view.overviewAsync({ tz: 'Asia/Kolkata', now: exactIstMidnight, bypass: true })
  assert.equal(ovMid.yesterdayRequests, 0)
  assert.equal(executed.length - beforeMidnightCount, 1, 'exact local midnight must skip empty yesterday query')

  // 7. Error paths on debug/api_keys queries stay fail-open without falling back to sync db.prepare
  throwDebugAndKeys = true
  await cache.entity.invalidateNames('api_keys')
  const errPage = await view.listBatchAsync({ owner_user_id: 'u1', limit: 5 }, { now: liveNow })
  assert.equal(
    errPage.logs.some((r) => r.requestId === 'req-gem-1'),
    true,
  )

  // Global SQL invariants across every native PG query issued
  for (const q of executed) {
    assert.doesNotMatch(q.sql, /COALESCE\s*\(\s*api_key_id/i, `COALESCE(api_key_id) breaks idx_reqlog_key: ${q.sql}`)
    assert.doesNotMatch(q.sql, /\bIFNULL\s*\(/i, `SQLite IFNULL is invalid in PG18: ${q.sql}`)
  }
})

test('PostgreSQL 18 live parity: UsageLogsView async pgPool matches sync and /api/panel/usage-logs* performs 0 sync/worker hops', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const tmpProj = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ulview-pg-'))
  const testDb = await openTestDatabase({ prefix: 'ulview_p5_global', global: true })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(tmpProj, { recursive: true, force: true })
  })

  // Start pg-read-worker pool explicitly so we prove all 6 /api/panel/usage-logs* GET routes bypass it.
  openDatabase({ pooled: true })
  assert.equal(usagePoolEnabled(), true)

  const { db, pgPool: pool } = testDb
  assert.ok(pool)

  const now = Date.parse('2026-03-10T18:32:00.000Z') // 00:02 IST (+05:30)
  await pool.query(`
      INSERT INTO users (id, email, username, password_hash) VALUES
        ('u1', 'a@x', 'alice', 'x'),
        ('u2', 'b@x', 'bob', 'x');
      INSERT INTO api_keys (id, name, key, user_id, deleted_at) VALUES
        ('k1', 'alice-key', 'sk-p5-1', 'u1', NULL),
        ('k1-del', 'alice-old', 'sk-p5-old', 'u1', '2026-01-02T00:00:00.000Z'),
        ('k2', 'bob-key', 'sk-p5-2', 'u2', NULL);
      INSERT INTO vms (id, name, vm_json, owner_user_id) VALUES
        ('vm-a', 'Slot A', '{}', 'u1'),
        ('vm-b', 'Slot B', '{}', 'u2');
      INSERT INTO accounts (id, vm_id, email, name) VALUES
        ('acc-a', 'vm-a', 'a@pool', 'A'),
        ('acc-b', 'vm-b', NULL, 'Bee');
      INSERT INTO slot_identities (slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at) VALUES
        ('vm-a', 'vm-a', 'anthropic', 1, 'vm-a-01', 'a@pool', 'Prod A', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
        ('gemini:gem-1', 'gem-1', 'gemini', 1, 'g-01', 'gem@x', 'Gem 1', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
      INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at) VALUES ('gem-1', 'u1', '2026-01-01T00:00:00Z');
    `)

  const seedRows = [
    [
      'l1',
      'r1',
      '2026-03-09T18:31:00.000Z',
      'u1',
      'k1',
      'vm-a',
      'acc-a',
      'acc-a',
      'claude-sonnet-4',
      'claude-sonnet-4',
      200,
      120,
      20,
      10,
      5,
      40,
      10,
      10,
      0,
      2.5,
      'out-yest',
      'cs-yest',
      'crag',
      null,
      1,
    ],
    [
      'l2',
      'r2',
      '2026-03-09T18:40:00.000Z',
      'u1',
      'k1',
      'vm-a',
      'acc-a',
      'acc-a',
      'claude-sonnet-4',
      'claude-sonnet-4',
      200,
      200,
      30,
      10,
      5,
      0,
      0,
      0,
      0,
      9.0,
      'out-yest2',
      'cs-yest2',
      'crag',
      null,
      0,
    ],
    [
      'l3',
      'r3',
      '2026-03-10T18:28:00.000Z',
      null,
      'k1',
      'gemini:gem-1',
      'gem-1',
      'gem-1',
      'gemini-2.5-pro',
      'gemini-2.5-pro',
      200,
      500,
      50,
      20,
      10,
      100,
      0,
      0,
      0,
      3.0,
      'out-pre',
      'cs-pre',
      'craggemini',
      null,
      1,
    ],
    [
      'l4',
      'r4',
      '2026-03-10T18:31:30.000Z',
      'u1',
      'k1',
      'vm-a',
      'acc-b',
      'acc-a',
      'claude-opus-4',
      'opus-alias',
      504,
      800,
      null,
      5,
      0,
      0,
      0,
      0,
      0,
      1.25,
      'out-live-1',
      'cs-live',
      'crag',
      'upstream_timeout',
      0,
    ],
    [
      'l5',
      'r5',
      '2026-03-10T18:31:40.000Z',
      null,
      null,
      null,
      null,
      null,
      'claude-sonnet-4',
      'claude-sonnet-4',
      401,
      5,
      null,
      0,
      0,
      0,
      0,
      0,
      0,
      0,
      null,
      null,
      'crag',
      'invalid_api_key',
      0,
    ],
    [
      'l6',
      'r6',
      '2026-03-10T18:31:50.000Z',
      'u2',
      'k2',
      'vm-b',
      'acc-b',
      'acc-b',
      'claude-haiku-4',
      'claude-haiku-4',
      200,
      60,
      10,
      8,
      4,
      0,
      0,
      0,
      0,
      4.0,
      'out-bob',
      'cs-bob',
      'crag',
      null,
      0,
    ],
  ]
  for (const r of seedRows) {
    await pool.query(
      `INSERT INTO usage_logs (
          id, request_id, created_at, user_id, api_key_id, vm_id, account_id, final_account_id,
          model, requested_model, status, duration_ms, first_token_ms, input_tokens, output_tokens,
          cache_read_tokens, cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
          total_cost, actual_cost, outbound_session_id, session_id, via, error_code, has_tools,
          method, path, protocol, log_mode
        ) VALUES (
          $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$20,$21,$22,$23,$24,$25,
          'POST','/v1/messages','anthropic.messages','normal'
        )`,
      r,
    )
  }
  await pool.query(
    `INSERT INTO request_attempts (request_id, attempt_no, vm_id, account_id, started_at, selection_reason, downstream_committed)
       VALUES ('r3', 1, 'gemini:gem-1', 'gem-1', '2026-03-10T18:27:59.700Z', 'sticky', 1)`,
  )
  await pool.query(
    `INSERT INTO request_log_debug (request_id, ts, record_json)
       VALUES ('r3', '2026-03-10T18:28:00.000Z', $1)`,
    [
      JSON.stringify({
        hop_meta: {
          tool_continuations: [
            { request_id: 'r3-sub', ts: '2026-03-10T18:28:00.000Z', duration_ms: 9, tools: ['Grep'] },
          ],
        },
      }),
    ],
  )
  await pool.query(
    `INSERT INTO refusal_evidence_logs (request_id, summary_json, attempts_json, created_at, updated_at)
       VALUES ('r-arch', $1, $2, '2026-03-10T18:00:00.000Z', '2026-03-10T18:00:00.000Z')`,
    [
      JSON.stringify({
        id: 'l_arch',
        request_id: 'r-arch',
        created_at: '2026-03-10T18:00:00.000Z',
        api_key_id: 'k1',
        status: 403,
        error_code: 'refusal_guard',
        final_state: 'refusal_guard',
        model: 'claude-sonnet-4',
      }),
      JSON.stringify([
        {
          request_id: 'r-arch',
          attempt_no: 1,
          vm_id: 'vm-a',
          account_id: 'acc-a',
          started_at: '2026-03-10T17:59:59.500Z',
          downstream_committed: 0,
        },
      ]),
    ],
  )

  const cacheRt = getCacheRuntime()
  await cacheRt.dashboard.invalidateAll()
  const view = new UsageLogsView(db)
  const stripLiveFlags = (res) => ({
    ...res,
    logs: res.logs.map(({ in_flight: _a, inFlight: _b, ...rest }) => rest),
  })

  // Sync vs async parity across all filter dimensions
  for (const filters of [
    { limit: 10 },
    { owner_user_id: 'u1', limit: 2 },
    { account_id: 'acc-a', limit: 10 },
    { model: 'opus-alias', limit: 10 },
    { session_id: 'out-pre, out-live-1', owner_user_id: 'u1', limit: 10 },
    { error_class: 'timeout', owner_user_id: 'u1', limit: 10 },
    { q: 'upstream_timeout', limit: 10 },
    { request_id: 'r-arch', owner_user_id: 'u1' },
    { request_id: 'r-arch', owner_user_id: 'u2' },
  ]) {
    const syncRes = view.listBatch(filters)
    const asyncRes = await view.listBatchAsync(filters, { now })
    assert.deepEqual(stripLiveFlags(asyncRes), syncRes, `listBatch parity mismatch for ${JSON.stringify(filters)}`)
  }
  // Keyset page 2 parity
  const p1 = await view.listBatchAsync({ owner_user_id: 'u1', limit: 2 }, { now })
  assert.equal(p1.hasMore, true)
  const p2Sync = view.listBatch({
    owner_user_id: 'u1',
    limit: 2,
    cursor_created_at: p1.nextCursor.createdAt,
    cursor_id: p1.nextCursor.id,
  })
  const p2Async = await view.listBatchAsync(
    {
      owner_user_id: 'u1',
      limit: 2,
      cursor_created_at: p1.nextCursor.createdAt,
      cursor_id: p1.nextCursor.id,
    },
    { now },
  )
  assert.deepEqual(stripLiveFlags(p2Async), p2Sync)

  // Summary parity (SQL-only + JS-scanned)
  assert.deepEqual(await view.summaryAsync({}), view.summary({}))
  assert.deepEqual(await view.summaryAsync({ owner_user_id: 'u1' }), view.summary({ owner_user_id: 'u1' }))
  const jsView = new UsageLogsView(db, { mutedErrorClasses: ['auth', 'timeout'] })
  assert.deepEqual(await jsView.summaryAsync({ owner_user_id: 'u1' }), jsView.summary({ owner_user_id: 'u1' }))

  // filterOptions parity (admin + tenant)
  assert.deepEqual(await view.filterOptionsAsync({ bypass: true }), view.filterOptions({}))
  assert.deepEqual(
    await view.filterOptionsAsync({ owner_user_id: 'u1', bypass: true }),
    view.filterOptions({ owner_user_id: 'u1' }),
  )

  // sessionSuggestions parity (prefix + empty, admin + tenant)
  assert.deepEqual(await view.sessionSuggestionsAsync({ q: 'out-' }), view.sessionSuggestions({ q: 'out-' }))
  assert.deepEqual(
    await view.sessionSuggestionsAsync({ q: 'out-', owner_user_id: 'u1' }),
    view.sessionSuggestions({ q: 'out-', owner_user_id: 'u1' }),
  )
  assert.deepEqual(
    await view.sessionSuggestionsAsync({ owner_user_id: 'u1' }),
    view.sessionSuggestions({ owner_user_id: 'u1' }),
  )

  // overview parity (UTC + Asia/Kolkata +05:30 crossing midnight + exact midnight)
  for (const [tz, ts, owner] of [
    ['UTC', now, null],
    ['Asia/Kolkata', now, 'u1'],
    ['Asia/Kolkata', Date.parse('2026-03-10T18:30:00.000Z'), null],
  ]) {
    const syncOv = view.overview({ tz, now: ts, owner_user_id: owner })
    const asyncOv = await view.overviewAsync({ tz, now: ts, owner_user_id: owner, bypass: true })
    assert.deepEqual(asyncOv, { ...syncOv, inflightCount: 0, inflight_count: 0 })
  }

  // activeSessions parity
  const syncAct = view.activeSessions({ minutes: 5, limit: 50, owner_user_id: 'u1', now })
  const asyncAct = await view.activeSessionsAsync({ minutes: 5, limit: 50, owner_user_id: 'u1', now, bypass: true })
  assert.equal(asyncAct.total, syncAct.total)
  assert.equal(asyncAct.oneOffTotal, syncAct.oneOffTotal)
  assert.deepEqual(
    asyncAct.sessions.map((s) => [s.sessionId, s.oneOff, s.vmCode]),
    syncAct.sessions.map((s) => [s.sessionId, s.oneOff, s.vmCode]),
  )

  // End-to-end panel-routes /api/panel/usage-logs* GET handlers: 0 sync db.prepare calls, native pgPool active
  const reqLog = new RequestLogStore({ dataDir: tmpProj, db, mode: 'normal', cache: cacheRt })
  const keyStore = new ApiKeyStore({ db, dataDir: tmpProj })
  const panelHandler = createPanelHandler({
    cfg: { paths: { project: tmpProj }, limits: { max_body_bytes: 65536 }, api_key: 'master' },
    routingConfig: {},
    json(res, status, payload) {
      res.status = status
      res.body = payload
      return true
    },
    readBody: async (r) => r._body || {},
    requireAuth: () => {
      throw new Error('sync requireAuth forbidden')
    },
    requireAuthAsync: async (req) => {
      req.panelUser = 'alice'
      req.panelRole = 'user'
      req.panelUserId = 'u1'
      return true
    },
    requestLog: reqLog,
    apiKeyStore: keyStore,
    panelUsers: { getByUsername: () => ({ id: 'u1', username: 'alice', role: 'user' }) },
  })

  await cacheRt.dashboard.invalidateAll()
  const origPrepare = db.prepare.bind(db)
  let syncPrepareCalls = 0
  db.prepare = (sql) => {
    syncPrepareCalls += 1
    throw new Error(`Unexpected sync db.prepare during PG GET route: ${sql}`)
  }
  const origQuery = pool.query.bind(pool)
  const queriedSqls = []
  pool.query = (...args) => {
    queriedSqls.push(String(args[0] || ''))
    return origQuery(...args)
  }
  const makeRes = () => ({
    status: null,
    body: null,
    headers: {},
    setHeader(k, v) {
      this.headers[k.toLowerCase()] = v
    },
    getHeader(k) {
      return this.headers[k.toLowerCase()]
    },
    writeHead(code, hdrs = {}) {
      this.status = code
      for (const [k, v] of Object.entries(hdrs)) this.headers[k.toLowerCase()] = v
    },
    end() {},
  })
  const get = async (url, headers = {}) => {
    const res = makeRes()
    await panelHandler({ method: 'GET', url, headers }, res, new URL(`http://x${url}`))
    return res
  }
  try {
    const rList = await get('/api/panel/usage-logs?limit=10')
    assert.equal(rList.status, 200)
    assert.equal(rList.body.data.logs.length, 4)
    assert.equal(
      queriedSqls.some((s) => s.includes('SELECT * FROM usage_logs')),
      true,
      '/usage-logs must query usage_logs on native pgPool, not pg-read-worker',
    )

    queriedSqls.length = 0
    const rSum = await get('/api/panel/usage-logs/summary')
    assert.equal(rSum.status, 200)
    assert.equal(rSum.body.data.totalRequests, 4)
    assert.equal(
      queriedSqls.some((s) => s.includes('AS avg_ttft_ms') && s.includes('FROM usage_logs')),
      true,
      '/usage-logs/summary must query usage_logs on native pgPool, not pg-read-worker',
    )
    const rSum304 = await get('/api/panel/usage-logs/summary', { 'if-none-match': rSum.headers.etag })
    assert.equal(rSum304.status, 304)

    queriedSqls.length = 0
    const rFo = await get('/api/panel/usage-logs/filter-options')
    assert.equal(rFo.status, 200)
    assert.ok(rFo.body.data.models.includes('claude-opus-4'))
    assert.equal(
      queriedSqls.some((s) => s.includes('WITH recent AS MATERIALIZED')),
      true,
      '/usage-logs/filter-options must run narrow CTE on native pgPool, not pg-read-worker',
    )
    const rFo304 = await get('/api/panel/usage-logs/filter-options', { 'if-none-match': rFo.headers.etag })
    assert.equal(rFo304.status, 304)

    queriedSqls.length = 0
    const rSugg = await get('/api/panel/usage-logs/session-suggestions?q=out-')
    assert.equal(rSugg.status, 200)
    assert.equal(rSugg.body.data.includes('out-bob'), false)
    assert.equal(
      queriedSqls.some((s) => s.includes('SELECT outbound_session_id AS sid')),
      true,
      '/usage-logs/session-suggestions must query native pgPool, not pg-read-worker',
    )

    queriedSqls.length = 0
    const rAct = await get('/api/panel/usage-logs/active-sessions?minutes=5&limit=50')
    assert.equal(rAct.status, 200)
    assert.equal(
      queriedSqls.some((s) => s.includes('ROW_NUMBER() OVER')),
      true,
      '/usage-logs/active-sessions must query native pgPool, not pg-read-worker',
    )
    const rAct304 = await get('/api/panel/usage-logs/active-sessions?minutes=5&limit=50', {
      'if-none-match': rAct.headers.etag,
    })
    assert.equal(rAct304.status, 304)

    queriedSqls.length = 0
    const rOv = await get('/api/panel/usage-logs/overview?tz=Asia/Kolkata')
    assert.equal(rOv.status, 200)
    assert.equal(
      queriedSqls.some((s) => s.includes('FILTER (WHERE created_at >= $3)')),
      true,
      '/usage-logs/overview must query native pgPool with FILTER, not pg-read-worker',
    )
    const rOv304 = await get('/api/panel/usage-logs/overview?tz=Asia/Kolkata', { 'if-none-match': rOv.headers.etag })
    assert.equal(rOv304.status, 304)

    // ?refresh=1 bypass reloads fresh DB row AND writes it back to SWR cache
    await origQuery(
      `INSERT INTO usage_logs (
        id, request_id, created_at, user_id, api_key_id, model, status, method, path, protocol, log_mode
      ) VALUES ('l7', 'r7', '2026-03-10T18:31:55.000Z', 'u1', 'k1', 'claude-fresh-model', 200, 'POST', '/v1/messages', 'anthropic.messages', 'normal')`,
    )
    const rFoStale = await get('/api/panel/usage-logs/filter-options')
    assert.equal(rFoStale.body.data.models.includes('claude-fresh-model'), false)
    const rFoRef = await get('/api/panel/usage-logs/filter-options?refresh=1')
    assert.equal(rFoRef.status, 200)
    assert.equal(rFoRef.body.data.models.includes('claude-fresh-model'), true)
    const rFoAfterRef = await get('/api/panel/usage-logs/filter-options')
    assert.equal(
      rFoAfterRef.body.data.models.includes('claude-fresh-model'),
      true,
      '?refresh=1 must write refreshed value back into SWR cache',
    )

    assert.equal(syncPrepareCalls, 0)
  } finally {
    db.prepare = origPrepare
    pool.query = origQuery
  }
})

test('sqlite-pool evicts failed reader workers, respawns live replacements, and restarts when pgSyncDb changes', async () => {
  const prevWorkers = process.env.VM2API_PG_READ_WORKERS
  process.env.VM2API_PG_READ_WORKERS = '1'
  const ports = []
  function makeMockPgSyncDb(tag, { failFirstChannel = false } = {}) {
    let calls = 0
    return {
      get channelCount() {
        return calls
      },
      createChannel() {
        calls += 1
        if (failFirstChannel && calls === 1) {
          return null
        }
        const { port1, port2 } = new MessageChannel()
        ports.push(port1)
        port1.on('message', (req) => {
          if (req?.sab && typeof req.id === 'number') {
            port1.postMessage({ id: req.id, ok: true, result: [{ tag }] })
            const i32 = new Int32Array(req.sab)
            Atomics.add(i32, 0, 1)
            Atomics.notify(i32, 0)
          }
        })
        port1.unref()
        return port2
      },
    }
  }

  try {
    const flakyDb = makeMockPgSyncDb('recovered-db', { failFirstChannel: true })
    await assert.rejects(() => startPgReadPool(flakyDb, null), /requires an attached MessagePort/)
    assert.equal(usagePoolEnabled(), true, 'usagePoolEnabled must stay true so next read triggers respawn')
    const recoveredRows = await readAll('SELECT 1')
    assert.deepEqual(recoveredRows, [{ tag: 'recovered-db' }])
    assert.equal(flakyDb.channelCount, 2)

    const db2 = makeMockPgSyncDb('db2')
    await startPgReadPool(db2, null)
    assert.equal(db2.channelCount, 1, 'startPgReadPool must restart readers when pgSyncDb instance changes')
    const rows2 = await readAll('SELECT 1')
    assert.deepEqual(rows2, [{ tag: 'db2' }])
  } finally {
    stopSqlitePool()
    for (const p of ports) {
      try {
        p.close()
      } catch {}
    }
    if (prevWorkers === undefined) delete process.env.VM2API_PG_READ_WORKERS
    else process.env.VM2API_PG_READ_WORKERS = prevWorkers
  }
})

test('listBatch projects actualReasoningEffort alongside reasoningEffort and keeps historical NULL rows null', () => {
  const db = freshDb()
  seed(db, [
    {
      model: 'gemini-4-hydrogen',
      upstream_model: 'gemini-4-hydrogen',
      reasoning_effort: 'ultra',
      actual_reasoning_effort: 'xhigh',
    },
    {
      model: 'gemini-4-carbon',
      upstream_model: 'gemini-4-carbon-high',
      reasoning_effort: 'ultra',
      actual_reasoning_effort: null,
    },
  ])
  const view = new UsageLogsView(db)
  const logs = view.listBatch({ limit: 10 }).logs
  const hydrogen = logs.find((r) => r.model === 'gemini-4-hydrogen')
  const carbon = logs.find((r) => r.model === 'gemini-4-carbon')
  assert.equal(hydrogen?.reasoningEffort, 'ultra')
  assert.equal(hydrogen?.actualReasoningEffort, 'xhigh')
  assert.equal(carbon?.reasoningEffort, 'ultra')
  assert.equal(carbon?.actualReasoningEffort, null)
})
