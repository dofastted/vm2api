import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'

let seq = 0

function freshDb() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ulview-'))
  const db = createDatabase({ dbPath: path.join(dir, 'logs.db') })
  db.exec(`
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
  t.after(() => db.close())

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
