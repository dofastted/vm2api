import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createDatabase, openDatabase, closeDatabase } from '../../src/lib/db/database.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { JevUsageRepo } from '../../src/lib/db/repos/jev-usage-repo.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { classifyJev, publicJevKeys, resumeJevKeys } from '../../src/lib/protocol/jev-intercept.mjs'
import {
  installJevUsageRecorder,
  recordJevUsage,
  normalizeJevUsage,
  jevKeyFingerprint,
  jevUsageDroppedEvents,
  jevUsageStorageErrors,
  shanghaiUsageDay,
  isOfficialTypeSafeUrl,
} from '../../src/lib/protocol/jev-usage.mjs'

const NOW = Date.parse('2026-10-25T02:00:00.000Z')
const value = (extra = {}) => ({
  created_at: new Date(NOW).toISOString(),
  provider: 'jev',
  model: 'jev-latest',
  response_model: 'jev-1.14.0',
  key_fingerprint: jevKeyFingerprint('isolated-synthetic-credential'),
  http_status: 200,
  outcome: 'success',
  duration_ms: 12,
  usage: { input_tokens: 1000, output_tokens: 20 },
  official_typesafe: true,
  ...extra,
})
function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'jev-usage-'))
  let db
  t.after(() => {
    db?.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  db = createDatabase({ dbPath: path.join(dir, 'kin.db') })
  return new JevUsageRepo(db, { now: () => NOW })
}
test('attempt normalization strips all secret and content fields', () => {
  const raw = value({
    api_key: 'NEVER_STORE_THIS',
    state: 'NEVER_STORE_THIS',
    response: 'NEVER_STORE_THIS',
    url: 'NEVER_STORE_THIS',
  })
  const event = normalizeJevUsage(raw)
  assert.ok(!JSON.stringify(event).includes('NEVER_STORE_THIS'))
  assert.equal(event.model, 'jev-1.14.0')
  assert.equal(event.estimated_cost_nano_usd, 42000)
  assert.equal(event.output_nano_usd_per_token, 0)
})
test('failed responses without usage remain unknown, not free', (t) => {
  const repo = fixture(t)
  repo.record(normalizeJevUsage(value({ http_status: 402, outcome: 'http_error', usage: null })))
  const overview = repo.overview(),
    event = repo.list().rows[0]
  assert.equal(event.input_tokens, null)
  assert.equal(event.estimated_cost_nano_usd, null)
  assert.equal(overview.total.requests, 1)
  assert.equal(overview.total.successful, 0)
  assert.equal(overview.total.unknown_usage_requests, 1)
  assert.equal(overview.total.unknown_cost_requests, 1)
})
test('lifetime and Shanghai-day totals both count every actual call', (t) => {
  const repo = fixture(t)
  repo.record(normalizeJevUsage(value()))
  repo.record(normalizeJevUsage(value({ created_at: '2026-10-24T12:00:00.000Z' })))
  const s = repo.overview()
  assert.equal(s.day, '2026-10-25')
  assert.equal(s.total.requests, 2)
  assert.equal(s.total.input_tokens, 2000)
  assert.equal(s.today.requests, 1)
})
test('Shanghai daily boundary is used rather than host timezone', () => {
  assert.equal(shanghaiUsageDay('2026-10-24T15:59:59.000Z'), '2026-10-24')
  assert.equal(shanghaiUsageDay('2026-10-24T16:00:00.000Z'), '2026-10-25')
})
test('same-time pagination is stable and does not double count', (t) => {
  const repo = fixture(t)
  for (let i = 0; i < 7; i++) repo.record(normalizeJevUsage(value()))
  const first = repo.list({ limit: 3 }),
    next = repo.list({
      limit: 3,
      cursor_created_at: first.next_cursor.created_at,
      cursor_id: first.next_cursor.id,
    })
  assert.equal(first.has_more, true)
  assert.equal(new Set([...first.rows, ...next.rows].map((x) => x.id)).size, 6)
  assert.equal(repo.overview().total.requests, 7)
})
test('fingerprint filters and malformed cursors are bounded and validated', (t) => {
  const repo = fixture(t)
  repo.record(normalizeJevUsage(value()))
  assert.equal(repo.list({ key_fingerprint: '000000000000' }).rows.length, 0)
  assert.throws(() => repo.list({ cursor_id: 'wrong' }), TypeError)
  assert.throws(() => repo.list({ key_fingerprint: 'not-an-id' }), TypeError)
})
test('detail retention does not erase lifetime accounting', (t) => {
  const repo = fixture(t)
  repo.record(normalizeJevUsage(value({ created_at: new Date(NOW - 31 * 86400000).toISOString() })))
  assert.equal(repo.list().rows.length, 0)
  assert.equal(repo.overview().total.requests, 1)
  assert.equal(repo.overview().today.requests, 0)
})
test('duplicate persistence rolls back without doubling aggregates', (t) => {
  const repo = fixture(t),
    event = normalizeJevUsage(value())
  repo.record(event)
  assert.throws(() => repo.record(event))
  assert.equal(repo.overview().total.requests, 1)
})
test('unknown endpoints and malformed tokens do not fabricate prices', () => {
  assert.equal(isOfficialTypeSafeUrl('https://api.typesafe.ai/v1/systemone'), true)
  assert.equal(isOfficialTypeSafeUrl('https://api.typesafe.ai.other.example/v1/systemone'), false)
  assert.equal(isOfficialTypeSafeUrl('bad URL'), false)
  assert.equal(normalizeJevUsage(value({ official_typesafe: false })).estimated_cost_nano_usd, null)
  assert.equal(normalizeJevUsage(value({ usage: { input_tokens: -1, output_tokens: '5' } })).input_tokens, null)
})
test('telemetry storage errors are visible but cannot change classification flow', (t) => {
  const before = jevUsageStorageErrors()
  t.after(() => installJevUsageRecorder(null))
  installJevUsageRecorder(() => {
    throw new Error('synthetic store unavailable')
  })
  assert.doesNotThrow(() => recordJevUsage(value()))
  assert.equal(jevUsageStorageErrors(), before + 1)
})

test('the additive migration preserves old schema/data and permits old-version reopening', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'jev-upgrade-'))
  const migrationDir = path.join(dir, 'baseline-migrations')
  fs.mkdirSync(migrationDir)
  const original = path.resolve(import.meta.dirname, '../../src/lib/db/migrations')
  for (const name of fs.readdirSync(original))
    if (name.endsWith('.sql') && name !== '045_jev_usage.sql')
      fs.copyFileSync(path.join(original, name), path.join(migrationDir, name))
  const file = path.join(dir, 'kin.db')
  let db
  t.after(() => {
    db?.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  db = createDatabase({ dbPath: file, migrationsDir: migrationDir })
  db.prepare('INSERT INTO settings(key,value,updated_at) VALUES (?,?,?)').run(
    'jev_intercept',
    JSON.stringify({ enabled: true, api_keys: ['isolated-synthetic-key'] }),
    '2026-10-24T00:00:00.000Z',
  )
  const beforeSchema = db
    .prepare("SELECT type,name,tbl_name,sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name")
    .all()
  const beforeSettings = db.prepare('SELECT * FROM settings').all()
  const beforeMigrations = db.prepare('SELECT * FROM schema_migrations ORDER BY name').all()
  db.close()
  db = null
  db = createDatabase({ dbPath: file })
  const afterSchema = db
    .prepare(
      "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' AND tbl_name NOT IN ('jev_usage_events','jev_usage_meta','jev_usage_totals') ORDER BY type,name",
    )
    .all()
  assert.deepEqual(afterSchema, beforeSchema)
  assert.deepEqual(db.prepare('SELECT * FROM settings').all(), beforeSettings)
  assert.deepEqual(
    db.prepare("SELECT * FROM schema_migrations WHERE name <> '045_jev_usage.sql' ORDER BY name").all(),
    beforeMigrations,
  )
  const started = db.prepare('SELECT started_at FROM jev_usage_meta').get().started_at
  db.close()
  db = null
  db = createDatabase({ dbPath: file, migrationsDir: migrationDir })
  assert.deepEqual(db.prepare('SELECT * FROM settings').all(), beforeSettings)
  assert.equal(db.prepare('SELECT started_at FROM jev_usage_meta').get().started_at, started)
})

test('configured keys aggregate separately, include unused keys, and distinguish quota from throttling', (t) => {
  const repo = fixture(t)
  const a = jevKeyFingerprint('synthetic-a'),
    b = jevKeyFingerprint('synthetic-b')
  repo.record(normalizeJevUsage(value({ key_fingerprint: a })))
  repo.record(
    normalizeJevUsage(
      value({
        key_fingerprint: a,
        created_at: '2026-10-25T02:01:00.000Z',
        http_status: 402,
        outcome: 'http_error',
        usage: null,
      }),
    ),
  )
  repo.record(
    normalizeJevUsage(
      value({
        key_fingerprint: b,
        http_status: 429,
        outcome: 'http_error',
        usage: null,
      }),
    ),
  )
  const keys = repo.configuredKeys([
    { number: 1, key_fingerprint: a, retired: false },
    { number: 2, key_fingerprint: b, retired: true },
    { number: 3, key_fingerprint: '000000000000', retired: false },
  ])
  assert.equal(keys[0].estimated_cost_nano_usd, 42000)
  assert.equal(keys[0].requests, 2)
  assert.equal(keys[0].unknown_cost_requests, 1)
  assert.equal(keys[0].status, 'insufficient_balance')
  assert.equal(keys[1].status, 'rate_limited')
  assert.equal(keys[2].status, 'unrequested')
  assert.equal(keys[2].last_request_at, null)
})

test('key statuses come from the latest event alone, without the usage aggregate (#1043)', (t) => {
  const repo = fixture(t)
  const a = jevKeyFingerprint('status-insufficient')
  const b = jevKeyFingerprint('status-throttled')
  for (const [fingerprint, http_status] of [
    [a, 402],
    [b, 429],
  ]) {
    repo.record(
      normalizeJevUsage(value({ key_fingerprint: fingerprint, http_status, outcome: 'http_error', usage: null })),
    )
  }
  const configured = [
    { number: 1, key_fingerprint: a, retired: false },
    { number: 2, key_fingerprint: b, retired: true },
    { number: 3, key_fingerprint: '000000000000', retired: false },
    { number: 4, key_fingerprint: '111111111111', retired: true },
  ]
  const statuses = repo.configuredKeyStatuses(configured)
  assert.deepEqual(
    statuses.map((row) => row.status),
    ['insufficient_balance', 'rate_limited', 'unrequested', 'paused'],
  )

  // The panel and the usage page must not derive two different verdicts.
  const full = repo.configuredKeys(configured)
  for (const [index, row] of statuses.entries()) {
    assert.equal(row.status, full[index].status, `status ${index}`)
    assert.equal(row.last_http_status, full[index].last_http_status, `last_http_status ${index}`)
    assert.equal(row.last_request_at, full[index].last_request_at, `last_request_at ${index}`)
    assert.equal(row.key_fingerprint, configured[index].key_fingerprint)
  }

  // Status rows carry no usage totals: nothing here needs the table-wide sums.
  for (const row of statuses) {
    for (const name of ['requests', 'successful', 'estimated_cost_nano_usd', 'unknown_cost_requests']) {
      assert.equal(Object.hasOwn(row, name), false, name)
    }
  }
  // The usage page still gets its totals.
  assert.equal(full[0].requests, 1)
  assert.equal(Object.hasOwn(full[0], 'estimated_cost_nano_usd'), true)
})

const classifierConfig = (extra) => ({
  enabled: true,
  provider: 'jev',
  base_url: 'https://api.typesafe.ai',
  model: 'jev-latest',
  dedup_sec: 0,
  api_keys: ['synthetic-usage-key'],
  max_state_chars: 16000,
  ...extra,
})

function captureJevUsage(t) {
  const events = []
  installJevUsageRecorder((e) => events.push(e))
  t.after(() => installJevUsageRecorder(null))
  return events
}

const classifierSuccess = () =>
  new Response(
    JSON.stringify({
      model: 'jev-1.14.0',
      answers: { safety: { noul: 0.99 } },
      usage: { input_tokens: 123, output_tokens: 20 },
    }),
    { status: 200 },
  )

test('real classifier success records reported tokens and only a key fingerprint', async (t) => {
  const events = captureJevUsage(t)
  await classifyJev(
    'Explain neutral interface spacing.',
    classifierConfig({ policy_request_id: 'request-fixture-1' }),
    async () => classifierSuccess(),
  )
  assert.equal(events.length, 1)
  assert.equal(events[0].input_tokens, 123)
  assert.equal(events[0].outcome, 'success')
  assert.equal(events[0].key_fingerprint, jevKeyFingerprint('synthetic-usage-key'))
  assert.equal(events[0].request_id, 'request-fixture-1')
  assert.ok(!JSON.stringify(events).includes('synthetic-usage-key'))
  assert.ok(!JSON.stringify(events).includes('neutral interface'))
})

test('cache hits do not invent additional billable calls', async (t) => {
  const events = captureJevUsage(t)
  let calls = 0
  const cfg = classifierConfig({ dedup_sec: 60, api_keys: ['synthetic-cache-usage-key'] })
  const fetch = async () => {
    calls++
    return classifierSuccess()
  }
  await classifyJev('Neutral cache usage sample.', cfg, fetch)
  await classifyJev('Neutral cache usage sample.', cfg, fetch)
  assert.equal(calls, 1)
  assert.equal(events.length, 1)
})

test('402 and failed transport are visible with unknown usage', async (t) => {
  const events = captureJevUsage(t)
  await classifyJev(
    'Neutral HTTP sample.',
    classifierConfig({ api_keys: ['synthetic-billing-key'] }),
    async () => new Response('{}', { status: 402 }),
  )
  await classifyJev('Neutral network sample.', classifierConfig({ api_keys: ['synthetic-network-key'] }), async () => {
    throw new Error('synthetic network failure')
  })
  assert.equal(events.length, 2)
  assert.equal(events[0].http_status, 402)
  assert.equal(events[0].input_tokens, null)
  assert.equal(events[0].estimated_cost_nano_usd, null)
  assert.equal(events[1].http_status, null)
})

test('usage persistence failure cannot turn a valid model decision into a request failure', async (t) => {
  installJevUsageRecorder(() => {
    throw new Error('synthetic disk failure')
  })
  t.after(() => installJevUsageRecorder(null))
  const verdict = await classifyJev(
    'Explain neutral menu spacing.',
    classifierConfig({ api_keys: ['synthetic-storage-failure'] }),
    async () => classifierSuccess(),
  )
  assert.equal(verdict.action, 'pass')
})

test('an unavailable response followed by a successful attempt records both actual requests', async (t) => {
  const events = captureJevUsage(t)
  let calls = 0
  await classifyJev(
    'Explain neutral panel spacing.',
    classifierConfig({ api_keys: ['synthetic-attempt-a', 'synthetic-attempt-b'] }),
    async () => (++calls === 1 ? new Response('{}', { status: 429 }) : classifierSuccess()),
  )
  assert.equal(calls, 2)
  assert.equal(events.length, 2)
  assert.equal(events[0].http_status, 429)
  assert.equal(events[1].http_status, 200)
  assert.notEqual(events[0].key_fingerprint, events[1].key_fingerprint)
})

test('JEV actual panel route enforces roles, sanitization and pagination', async (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'jev-usage-panel-'))
  t.after(() => {
    closeDatabase()
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  const dataDir = path.join(tmp, 'data')
  fs.mkdirSync(dataDir)
  const passed = []
  openDatabase({ dataDir })
  new SettingsRepo().set('jev_intercept', {
    provider: 'jev',
    base_url: 'https://api.typesafe.ai',
    api_keys: ['DO_NOT_EXPOSE_FIRST', 'DO_NOT_EXPOSE_SECOND'],
  })
  const repo = new JevUsageRepo()
  for (const extra of [{}, { http_status: 402, outcome: 'http_error', usage: null }]) {
    repo.record(
      normalizeJevUsage({
        provider: 'jev',
        model: 'jev-1.14.0',
        official_typesafe: true,
        key_fingerprint: 'abcdef123456',
        request_id: 'isolated-panel-fixture',
        http_status: 200,
        outcome: 'success',
        usage: { input_tokens: 281, output_tokens: 20 },
        api_key: 'DO_NOT_EXPOSE_SYNTHETIC_KEY',
        state: 'DO_NOT_EXPOSE_SYNTHETIC_BODY',
        ...extra,
      }),
    )
  }
  async function request(identity, suffix = '') {
    const response = {}
    const handler = createPanelHandler({
      cfg: { paths: { project: tmp } },
      routingConfig: {},
      requireAuth(req) {
        if (identity === null) {
          response.status = 401
          return false
        }
        Object.assign(req, identity)
        return true
      },
      json(_res, status, body) {
        Object.assign(response, { status, body })
        return true
      },
    })
    await handler({ method: 'GET' }, {}, new URL(`http://localhost/api/panel/jev-usage${suffix}`))
    return response
  }
  assert.equal((await request(null)).status, 401)
  passed.push('unauthenticated rejected')
  for (const role of ['user', 'super']) {
    assert.equal((await request({ panelUser: 'isolated-user', panelRole: role })).status, 403)
    passed.push(`${role} cannot read global ledger`)
  }
  assert.equal((await request({ apiKeyKind: 'managed' })).status, 403)
  passed.push('managed protocol credential cannot read panel')
  const admin = { panelUser: 'isolated-admin', panelRole: 'admin' }
  const result = await request(admin)
  assert.equal(result.status, 200)
  assert.equal(result.body.ok, true)
  assert.equal(result.body.data.total.requests, 2)
  assert.equal(result.body.data.total.successful, 1)
  assert.equal(result.body.data.total.unknown_usage_requests, 1)
  assert.equal(result.body.data.rows.length, 2)
  assert.equal(result.body.data.keys.length, 2)
  assert.equal(result.body.data.keys[0].masked_key, 'DO_N********IRST')
  assert.equal(result.body.data.keys[1].masked_key, 'DO_N********COND')
  assert.equal(result.body.data.keys[0].status, 'unrequested')
  assert.match(result.body.data.keys[0].key_fingerprint, /^[a-f0-9]{12}$/)
  assert.notEqual(result.body.data.keys[0].key_fingerprint, result.body.data.keys[1].key_fingerprint)
  assert.equal(result.body.data.rows.find((row) => row.http_status === 402).estimated_cost_nano_usd, null)
  assert.ok(!JSON.stringify(result.body).includes('DO_NOT_EXPOSE_'))
  passed.push('admin sees exact totals, unknowns and sanitized rows')
  assert.equal((await request({ apiKeyKind: 'master' })).status, 200)
  passed.push('existing master-key admin identity supported')
  const first = await request(admin, '?limit=1')
  assert.equal(first.body.data.rows.length, 1)
  assert.equal(first.body.data.has_more, true)
  const cursor = first.body.data.next_cursor
  const next = await request(
    admin,
    `?${new URLSearchParams({
      limit: '1',
      cursor_created_at: cursor.created_at,
      cursor_id: cursor.id,
    })}`,
  )
  assert.equal(next.body.data.rows.length, 1)
  assert.notEqual(next.body.data.rows[0].id, first.body.data.rows[0].id)
  passed.push('actual route cursor pages have no duplicate')
  assert.equal((await request(admin, '?cursor_id=invalid')).status, 400)
  assert.equal((await request(admin, '?key_fingerprint=invalid')).status, 400)
  passed.push('malformed cursor and key filter rejected')
  const missing = await request(admin, '?key_fingerprint=000000000000')
  assert.equal(missing.body.data.rows.length, 0)
  assert.equal(missing.body.data.total.requests, 2)
  passed.push('filter does not alter global totals')
  assert.equal(passed.length, 9)
})

test('masked key labels never expose short credentials or endpoint URLs', () => {
  const rows = publicJevKeys({
    provider: 'jev',
    base_url: 'https://api.typesafe.ai',
    api_keys: ['tiny', 'https://example.test token-abcdefghijk'],
  })
  assert.equal(rows[0].masked_key, '********')
  assert.equal(rows[1].masked_key, 'toke********hijk')
  const serialized = JSON.stringify(rows)
  assert.ok(!serialized.includes('tiny'))
  assert.ok(!serialized.includes('token-abcdefghijk'))
  assert.ok(!serialized.includes('example.test'))
})

test('paused/cooling status overrides latest success and resume route enforces admin role', async (t) => {
  const { Readable } = await import('node:stream')
  const { readBody } = await import('../../src/lib/http/respond.mjs')
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'jev-pause-panel-'))
  t.after(() => {
    closeDatabase()
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  const dataDir = path.join(tmp, 'data')
  fs.mkdirSync(dataDir)
  openDatabase({ dataDir })
  const cfg = {
    enabled: true,
    provider: 'jev',
    base_url: 'https://pause-panel.example',
    api_keys: ['sk-panel-auth-0001', 'sk-panel-cool-0002'],
    dedup_sec: 0,
    timeout_ms: 500,
  }
  new SettingsRepo().set('jev_intercept', cfg)
  const [authKey, coolKey] = publicJevKeys(cfg)
  const repo = new JevUsageRepo()

  // Both keys have a recent 200 success event in history.
  for (const fp of [authKey.key_fingerprint, coolKey.key_fingerprint]) {
    repo.record(
      normalizeJevUsage({
        provider: 'jev',
        model: 'jev-latest',
        official_typesafe: false,
        key_fingerprint: fp,
        request_id: 'panel-probe',
        http_status: 200,
        outcome: 'success',
      }),
    )
  }

  // Pause key 1 permanently (401) and key 2 in cooldown (529).
  await classifyJev('panel-p1', { ...cfg, api_keys: ['sk-panel-auth-0001'] }, async () => ({ ok: false, status: 401 }))
  await classifyJev('panel-p2', { ...cfg, api_keys: ['sk-panel-cool-0002'] }, async () => ({ ok: false, status: 529 }))

  const currentKeys = publicJevKeys(cfg)
  const statuses = repo.configuredKeyStatuses(currentKeys)
  assert.equal(statuses[0].status, 'paused')
  assert.equal(statuses[1].status, 'cooling')
  assert.notEqual(statuses[0].status, 'normal')
  assert.notEqual(statuses[1].status, 'normal')

  async function callPanel(method, routePath, identity, bodyObj = null) {
    const response = {}
    const handler = createPanelHandler({
      cfg: { paths: { project: tmp } },
      routingConfig: {},
      readBody,
      requireAuth(req) {
        if (identity === null) {
          response.status = 401
          return false
        }
        Object.assign(req, identity)
        return true
      },
      json(_res, status, body) {
        Object.assign(response, { status, body })
        return true
      },
    })
    const req =
      bodyObj == null ? { method } : Object.assign(Readable.from([Buffer.from(JSON.stringify(bodyObj))]), { method })
    await handler(req, {}, new URL(`http://localhost${routePath}`))
    return response
  }

  const admin = { panelUser: 'admin', panelRole: 'admin' }
  const usageRes = await callPanel('GET', '/api/panel/jev-usage', admin)
  assert.equal(usageRes.status, 200)
  assert.equal(usageRes.body.data.keys[0].status, 'paused')
  assert.equal(usageRes.body.data.keys[0].paused_reason, 'auth')
  assert.equal(usageRes.body.data.keys[1].status, 'cooling')
  assert.equal(usageRes.body.data.keys[1].paused_reason, 'overloaded')
  assert.ok(usageRes.body.data.keys[1].seconds_left > 0)

  // Non-admin roles cannot call resume.
  assert.equal((await callPanel('POST', '/api/panel/jev-intercept/resume', null, {})).status, 401)
  for (const role of ['user', 'super']) {
    assert.equal(
      (await callPanel('POST', '/api/panel/jev-intercept/resume', { panelUser: 'u', panelRole: role }, {})).status,
      403,
    )
  }
  assert.equal(
    (await callPanel('POST', '/api/panel/jev-intercept/resume', admin, { key_fingerprint: 'bad' })).status,
    400,
  )

  // Resume single key by fingerprint.
  const one = await callPanel('POST', '/api/panel/jev-intercept/resume', admin, {
    key_fingerprint: authKey.key_fingerprint,
  })
  assert.equal(one.status, 200)
  assert.deepEqual(one.body.data.resumed, [authKey.key_fingerprint])
  assert.equal(one.body.data.keys[0].retired, false)
  assert.equal(one.body.data.keys[0].status, 'normal')
  assert.equal(one.body.data.keys[0].last_http_status, 200)
  assert.equal(one.body.data.keys[1].retired, true)
  assert.equal(one.body.data.keys[1].status, 'cooling')

  // Resume remaining keys.
  const all = await callPanel('POST', '/api/panel/jev-intercept/resume', admin, {})
  assert.equal(all.status, 200)
  assert.deepEqual(all.body.data.resumed, [coolKey.key_fingerprint])
  assert.equal(
    all.body.data.keys.every((k) => !k.retired && k.paused_reason === null),
    true,
  )
  resumeJevKeys(cfg)
})

test('PG async batching coalesces all/day totals into 1 UPSERT per period, supports flush/close, and moves prune off hot path', async () => {
  const queries = []
  let txCount = 0
  let released = 0
  const mockPool = {
    async connect() {
      return {
        async query(sql, params = []) {
          const text = String(sql).trim()
          if (text === 'BEGIN') txCount += 1
          queries.push({ sql: text, params })
          if (text.startsWith('INSERT INTO jev_usage_events')) {
            const ids = params[0] || []
            return { rows: ids.map((id) => ({ id })), rowCount: ids.length }
          }
          return { rows: [], rowCount: 1 }
        },
        release() {
          released += 1
        },
      }
    },
    async query(sql, params = []) {
      const text = String(sql).trim()
      queries.push({ sql: text, params })
      return { rows: [], rowCount: 3 }
    },
  }

  let nowMs = NOW
  const mockPgDb = { engine: 'postgres', pgPool: mockPool }
  const repo = new JevUsageRepo(mockPgDb, {
    now: () => nowMs,
    batchSize: 64,
    flushIntervalMs: 60_000,
    maxPending: 4,
  })

  // 3 events across 2 Shanghai days (2 on 2026-10-25, 1 on 2026-10-24)
  repo.record(normalizeJevUsage(value({ created_at: '2026-10-25T02:00:00.000Z' })))
  repo.record(
    normalizeJevUsage(
      value({
        created_at: '2026-10-25T03:00:00.000Z',
        outcome: 'http_error',
        http_status: 429,
        usage: null,
      }),
    ),
  )
  repo.record(normalizeJevUsage(value({ created_at: '2026-10-24T12:00:00.000Z' })))

  // Hot path: 0 synchronous PG calls and 0 prune DELETEs before flush()
  assert.equal(queries.length, 0)

  const flushed = await repo.flush()
  assert.equal(flushed.flushed, 3)
  assert.equal(flushed.errors, 0)
  assert.equal(txCount, 1)
  assert.equal(released, 1)

  const batchInserts = queries.filter((q) => q.sql.startsWith('INSERT INTO jev_usage_events'))
  assert.equal(batchInserts.length, 1)
  assert.equal(batchInserts[0].params[0].length, 3)

  const totalUpserts = queries.filter((q) => q.sql.startsWith('INSERT INTO jev_usage_totals'))
  // Exactly 1 UPSERT for 'all' + 1 for '2026-10-24' + 1 for '2026-10-25'
  assert.equal(totalUpserts.length, 3)
  assert.deepEqual(
    totalUpserts.map((q) => q.params[0]),
    ['all', '2026-10-24', '2026-10-25'],
  )
  // 'all': 3 requests, 2 successful, 2000 input, 40 output, 1 unknown usage, 84000 nano USD, 1 unknown cost
  assert.deepEqual(totalUpserts[0].params, ['all', 3, 2, 2000, 40, 1, 84000, 1])
  assert.deepEqual(totalUpserts[1].params, ['2026-10-24', 1, 1, 1000, 20, 0, 42000, 0])
  assert.deepEqual(totalUpserts[2].params, ['2026-10-25', 2, 1, 1000, 20, 1, 42000, 1])

  // No prune DELETE ran on hot path
  assert.equal(
    queries.some((q) => q.sql.startsWith('DELETE FROM jev_usage_')),
    false,
  )

  // Explicit async pruneOldEvents runs bounded PG DELETEs
  const pruned = await repo.pruneOldEvents(new Date(nowMs).toISOString())
  assert.deepEqual(pruned, { eventsDeleted: 3, totalsDeleted: 3 })
  assert.equal(queries.filter((q) => q.sql.startsWith('DELETE FROM jev_usage_')).length, 2)

  // Bounded queue cap drops oldest to prevent OOM when PG flush is stalled, and close() drains remaining
  let releaseConnect
  let stalledOnce = false
  const stalledPool = {
    async connect() {
      if (!stalledOnce) {
        stalledOnce = true
        await new Promise((resolve) => {
          releaseConnect = resolve
        })
      }
      return mockPool.connect()
    },
    query: mockPool.query,
  }
  const cappedRepo = new JevUsageRepo(
    { engine: 'postgres', pgPool: stalledPool },
    { now: () => nowMs, batchSize: 2, flushIntervalMs: 60_000, maxPending: 4 },
  )
  // First 2 trigger an in-flight flush (spliced out); next 6 queue up against maxPending=4 -> 2 dropped
  for (let i = 0; i < 8; i += 1) {
    cappedRepo.record(normalizeJevUsage(value({ request_id: `req-cap-${i}` })))
  }
  assert.equal(cappedRepo.droppedEvents, 2)
  releaseConnect()
  const closed = await cappedRepo.close()
  assert.equal(closed.flushed, 0)
  // Total written to mockPool: 3 from first flush + 6 (2 in-flight + 4 queued) from cappedRepo
  const cappedInserts = queries.filter((q) => q.sql.startsWith('INSERT INTO jev_usage_events'))
  assert.equal(
    cappedInserts.reduce((sum, q) => sum + (q.params[0]?.length || 0), 0),
    9,
  )
})

test('configuredKeysAsync uses async pgPool with short-TTL cache in PG mode and falls back to sync on SQLite', async (t) => {
  const fpA = jevKeyFingerprint('pg-async-a')
  const fpB = jevKeyFingerprint('pg-async-b')
  let poolCalls = 0
  const mockPool = {
    async query(sql, params) {
      poolCalls += 1
      if (String(sql).includes('GROUP BY key_fingerprint')) {
        assert.deepEqual(params[0], [fpA, fpB].sort())
        return {
          rows: [
            {
              key_fingerprint: fpA,
              requests: '5',
              successful: '4',
              estimated_cost_nano_usd: '168000',
              unknown_cost_requests: '1',
            },
          ],
        }
      }
      if (String(sql).includes('DISTINCT ON (key_fingerprint)')) {
        return {
          rows: [
            {
              key_fingerprint: fpA,
              created_at: '2026-10-25T02:05:00.000Z',
              http_status: 200,
              outcome: 'success',
            },
          ],
        }
      }
      return { rows: [] }
    },
  }

  let clock = NOW
  const pgRepo = new JevUsageRepo(
    { engine: 'postgres', pgPool: mockPool },
    { now: () => clock, configuredKeysCacheTtlMs: 15_000 },
  )
  const first = await pgRepo.configuredKeysAsync([
    { number: 1, key_fingerprint: fpA, retired: false },
    { number: 2, key_fingerprint: fpB, retired: false },
  ])
  assert.equal(poolCalls, 2)
  assert.equal(first[0].requests, 5)
  assert.equal(first[0].estimated_cost_nano_usd, 168000)
  assert.equal(first[0].status, 'normal')
  assert.equal(first[1].requests, 0)
  assert.equal(first[1].status, 'unrequested')

  // Within 15s TTL: 0 extra PG queries, yet dynamic paused_reason reflects immediately
  clock += 5_000
  const cached = await pgRepo.configuredKeysAsync([
    { number: 1, key_fingerprint: fpA, retired: true, paused_reason: 'auth' },
    { number: 2, key_fingerprint: fpB, retired: false },
  ])
  assert.equal(poolCalls, 2)
  assert.equal(cached[0].status, 'paused')
  assert.equal(cached[0].requests, 5)

  // After TTL expiry: refreshes from pgPool
  clock += 11_000
  await pgRepo.configuredKeysAsync([
    { number: 1, key_fingerprint: fpA, retired: false },
    { number: 2, key_fingerprint: fpB, retired: false },
  ])
  assert.equal(poolCalls, 4)

  // SQLite fallback matches configuredKeys()
  const sqliteRepo = fixture(t)
  sqliteRepo.record(normalizeJevUsage(value({ key_fingerprint: fpA })))
  const sqliteAsync = await sqliteRepo.configuredKeysAsync([{ number: 1, key_fingerprint: fpA, retired: false }])
  assert.deepEqual(sqliteAsync, sqliteRepo.configuredKeys([{ number: 1, key_fingerprint: fpA, retired: false }]))
})

test('the provider usage endpoint is not exposed to non-admin panel roles', () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/jev-usage', 'admin').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/jev-usage', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/jev-usage', 'super').ok, false)
})

test('PG batch flush failure increments jevUsageStorageErrors, re-queues failed batch for retry, and counts overflow drops', async () => {
  let failPool = true
  const writtenIds = []
  const mockPool = {
    async connect() {
      return {
        async query(sql, params = []) {
          const text = String(sql).trim()
          if (text === 'BEGIN' || text === 'ROLLBACK' || text === 'COMMIT') return { rows: [] }
          if (failPool) throw new Error('simulated pg blip')
          if (text.startsWith('INSERT INTO jev_usage_events')) {
            const ids = params[0] || []
            writtenIds.push(...ids)
            return { rows: ids.map((id) => ({ id })), rowCount: ids.length }
          }
          return { rows: [], rowCount: 1 }
        },
        release() {},
      }
    },
    async query() {
      throw new Error('simulated pg blip')
    },
  }

  const errBefore = jevUsageStorageErrors()
  const dropBefore = jevUsageDroppedEvents()
  const repo = new JevUsageRepo(
    { engine: 'postgres', pgPool: mockPool },
    { now: () => NOW, batchSize: 2, flushIntervalMs: 60_000, maxPending: 3 },
  )

  const e1 = normalizeJevUsage(value({ request_id: 'pg-fail-1' }))
  const e2 = normalizeJevUsage(value({ request_id: 'pg-fail-2' }))
  const e3 = normalizeJevUsage(value({ request_id: 'pg-fail-3' }))
  const e4 = normalizeJevUsage(value({ request_id: 'pg-fail-4' }))

  // Enqueue 3 events (< maxPending=3) and trigger flush while PG is failing
  repo._queue.push(e1, e2, e3)
  const failedFlush = await repo.flush()
  assert.equal(failedFlush.flushed, 0)
  assert.equal(failedFlush.errors, 1)
  assert.equal(repo.flushErrors, 1)
  assert.equal(jevUsageStorageErrors(), errBefore + 1, 'failed PG batch flush must increment jevUsageStorageErrors')
  assert.equal(repo.droppedEvents, 0, 'failed batch within maxPending must be re-queued, not dropped')
  assert.equal(repo._queue.length, 3, 'all 3 events stay queued for retry')

  // Adding a 4th event while queue is full overflows oldest (e1) -> counts both droppedEvents and storageErrors
  repo.record(e4)
  await Promise.resolve()
  // Wait for auto-triggered flush to settle
  if (repo._flushPromise) await repo._flushPromise
  assert.ok(repo.droppedEvents >= 1, 'overflow must increment repo.droppedEvents')
  assert.ok(jevUsageDroppedEvents() >= dropBefore + 1, 'overflow must increment jevUsageDroppedEvents')
  assert.ok(jevUsageStorageErrors() >= errBefore + 2, 'overflow + flush failure must increment jevUsageStorageErrors')

  // Once PG recovers, flush drains the re-queued events cleanly
  failPool = false
  const recovered = await repo.close()
  assert.equal(recovered.errors, 0)
  assert.equal(recovered.flushed, 3)
  assert.deepEqual(writtenIds, [e2.id, e3.id, e4.id])
})
