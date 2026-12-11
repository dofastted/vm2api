import crypto from 'node:crypto'
import test from 'node:test'
import assert from 'node:assert/strict'
import { DatabaseSync } from 'node:sqlite'
import { authorizePanelRoute, canViewPage, normalizePanelRole, viewsForRole } from '../../src/lib/admin/panel-acl.mjs'
import {
  boundKeyIds,
  createGeminiViewerHandler,
  maskEmail,
  normalizeBindings,
  projectAccount,
  projectLogRow,
} from '../../src/lib/admin/gemini-viewer.mjs'

const RAW_ENV = {
  id: 'gemini-aaa',
  slot_code: 'g-17',
  email: 'katafuku0314@gmail.com',
  proxy_id: 'px-secret',
  owner_user_id: 'owner-1',
  supplier: { supplier_id: 's1', supplier_name: 'supplier@gmail.com' },
  supplier_name: 'supplier@gmail.com',
  status: 'ready',
  unavailable_reasons: [],
  restrict_reasons: ['cooldown'],
  weight: 10,
  schedule_level: 10,
  computer_profile: {
    egress: {
      bound_ip: '63.88.220.2',
      geo: { country: 'United States', iso3166: 'US' },
    },
    device: { machine_id: 'm1', mac_address: '10:78' },
    account: { oauth_client_id: 'cid' },
  },
  account: {
    plan: 'Google AI Pro',
    email: 'katafuku0314@gmail.com',
    project_id: 'p1',
    quotas: { x: 1 },
  },
  quota_status: {
    state: 'available',
    model_count: 2,
    available_count: 1,
    exhausted_models: ['m2'],
    reset_at: null,
  },
  created_at: '2026-12-08T05:24:14+00:00',
  lifetime_usage: { requests: 583, cost: 12 },
  credential_lifecycle: { credential_key: 'secret' },
}

test('viewer role sees only the audit page and only /api/panel/gv/* reads', () => {
  assert.equal(normalizePanelRole('gemini_viewer'), 'gemini_viewer')
  assert.deepEqual(viewsForRole('gemini_viewer'), ['gemini-audit'])
  assert.equal(canViewPage('gemini_viewer', 'statistics'), false)
  assert.equal(canViewPage('admin', 'gemini-audit'), true)
  assert.equal(canViewPage('super', 'gemini-audit'), false)

  const ok = (m, p, r = 'gemini_viewer') => authorizePanelRoute(m, p, r).ok
  assert.equal(ok('GET', '/api/panel/gv/accounts'), true)
  assert.equal(ok('GET', '/api/panel/gv/logs'), true)
  assert.equal(ok('GET', '/api/panel/gv/stats'), true)
  assert.equal(ok('GET', '/api/panel/gv/logs/abc/attempts'), true)
  assert.equal(ok('GET', '/api/panel/onboarding'), true)
  for (const p of [
    '/api/panel/gemini',
    '/api/panel/vms',
    '/api/panel/usage-logs',
    '/api/panel/statistics',
    '/api/panel/request-logs',
    '/api/panel/pool/stream',
    '/api/panel/dashboard',
    '/api/panel/api-keys',
    '/api/panel/crag-shop/plans',
    '/api/panel/gemini/crag-shop/quote',
    '/api/panel/gv/bindings',
  ]) {
    assert.equal(ok('GET', p), false, p)
  }
  assert.equal(ok('POST', '/api/panel/gv/accounts'), false)
  assert.equal(ok('PUT', '/api/panel/gv/bindings'), false)
  // Bindings are admin-only; other roles cannot open the audit routes.
  assert.equal(ok('PUT', '/api/panel/gv/bindings', 'admin'), true)
  assert.equal(ok('GET', '/api/panel/gv/accounts', 'admin'), true)
  assert.equal(ok('GET', '/api/panel/gv/accounts', 'super'), false)
  assert.equal(ok('GET', '/api/panel/gv/logs', 'user'), false)
})

test('account projection keeps only the approved fields', () => {
  const view = projectAccount(RAW_ENV, {
    requests: 10,
    success: 9,
    avg_first_token_ms: 1200,
    last_success_at: null,
  })
  assert.deepEqual(Object.keys(view).sort(), [
    'egress_country',
    'egress_country_name',
    'email',
    'last_success_at',
    'lifetime_requests',
    'loaded_at',
    'model_cooldowns',
    'models',
    'plan',
    'quota',
    'reasons',
    'slot',
    'status',
    'traffic_24h',
  ])
  assert.equal(view.slot, 'g-17')
  assert.equal(view.email, 'ka***@gmail.com')
  assert.equal(view.plan, 'Google AI Pro')
  assert.equal(view.egress_country, 'US')
  assert.equal(view.traffic_24h.success_rate, 0.9)
  const blob = JSON.stringify(view)
  for (const secret of [
    'px-secret',
    'owner-1',
    'supplier@gmail.com',
    '63.88.220.2',
    'katafuku0314',
    'cid',
    'm1',
    'p1',
  ]) {
    assert.equal(blob.includes(secret), false, secret)
  }
})

test('email masking', () => {
  assert.equal(maskEmail('ab@x.com'), 'a***@x.com')
  assert.equal(maskEmail('abcdef@x.com'), 'ab***@x.com')
  assert.equal(maskEmail(''), null)
})

test('log projection drops bodies, other customers and error text', () => {
  const index = new Map([['gemini:gemini-aaa', { slot: 'g-17', email: 'ka***@gmail.com' }]])
  const row = projectLogRow(
    {
      request_id: 'r1',
      created_at: '2026-12-11T10:00:00.000Z',
      vm_id: 'gemini:gemini-aaa',
      via: 'craggemini',
      requested_model: 'gemini-4-hydrogen',
      upstream_model: 'gemini-4-hydrogen',
      model_mismatch: 0,
      status: 200,
      error_message: 'proxy http://user:pw@1.2.3.4 failed',
      user_agent: 'x',
      ip_address: '9.9.9.9',
      api_key_id: 'key_other',
      actual_cost: 0.01,
      total_cost: 0.02,
    },
    index,
  )
  assert.equal(row.slot, 'g-17')
  assert.equal(row.account, 'ka***@gmail.com')
  assert.equal(row.cost_usd, 0.01)
  const blob = JSON.stringify(row)
  for (const s of ['1.2.3.4', '9.9.9.9', 'key_other', 'error_message']) assert.equal(blob.includes(s), false, s)
})

test('bindings normalize to username → key ids', () => {
  const b = normalizeBindings('{"cust":["key_a","key_a"," key_b ","bad id"],"x":"nope"}')
  assert.deepEqual(b, { cust: ['key_a', 'key_b'] })
  assert.deepEqual(boundKeyIds(b, 'cust'), ['key_a', 'key_b'])
  assert.deepEqual(boundKeyIds(b, 'other'), [])
})

function sqliteDeps(rows, bindings) {
  const db = new DatabaseSync(':memory:')
  db.exec(`CREATE TABLE usage_logs (id TEXT PRIMARY KEY, request_id TEXT, created_at TEXT, model TEXT,
    requested_model TEXT, upstream_model TEXT, model_mismatch INTEGER, vm_id TEXT, via TEXT, protocol TEXT,
    status INTEGER, final_state TEXT, error_code TEXT, attempt_count INTEGER, stream INTEGER, input_tokens INTEGER,
    output_tokens INTEGER, cache_read_tokens INTEGER, reasoning_effort TEXT, actual_reasoning_effort TEXT,
    first_token_ms INTEGER, duration_ms INTEGER, actual_cost REAL, session_id TEXT, api_key_id TEXT)`)
  db.exec(`CREATE TABLE request_attempts (request_id TEXT, attempt_no INTEGER, vm_id TEXT, model TEXT,
    upstream_status INTEGER, terminal_state TEXT, action TEXT, ttft_ms INTEGER, latency_ms INTEGER, started_at TEXT)`)
  const ins = db.prepare(`INSERT INTO usage_logs (id, request_id, created_at, model, requested_model, upstream_model,
    model_mismatch, vm_id, via, protocol, status, api_key_id, input_tokens, output_tokens, actual_cost)
    VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, 10, 5, 0.5)`)
  for (const r of rows)
    ins.run(
      r.id || crypto.randomUUID(),
      r.request_id,
      r.created_at,
      r.model,
      r.model,
      r.model,
      r.vm_id,
      r.via,
      r.protocol,
      r.status,
      r.key,
    )
  db.prepare(
    `INSERT INTO request_attempts VALUES ('own-1', 1, 'gemini:gemini-aaa', 'm', 200, 'ok', null, 900, 2000, ?)`,
  ).run(rows[0].created_at)
  let store = bindings
  return {
    pg: () => false,
    query: async (sql, params) => db.prepare(sql).all(...params),
    loadEnvironments: async () => [RAW_ENV],
    getBindings: async () => store,
    setBindings: async (v) => {
      store = v
    },
    readBody: async () => ({ bindings: { cust: ['key_cust'] } }),
    now: () => Date.parse('2026-12-11T12:00:00.000Z'),
  }
}

async function pgDeps(rows, bindings) {
  const { default: pg } = await import('pg')
  const pool = new pg.Pool({
    connectionString: process.env.VM2API_TEST_PG_URL,
    max: 2,
  })
  const schema = `gv_test_${process.pid}_${Date.now()}`
  await pool.query(`CREATE SCHEMA ${schema}`)
  pool.on('connect', (c) => c.query(`SET search_path TO ${schema}`))
  const c = await pool.connect()
  await c.query(`SET search_path TO ${schema}`)
  await c.query(`CREATE TABLE usage_logs (id TEXT PRIMARY KEY, request_id TEXT, created_at TEXT, model TEXT,
    requested_model TEXT, upstream_model TEXT, model_mismatch INTEGER, vm_id TEXT, via TEXT, protocol TEXT,
    status INTEGER, final_state TEXT, error_code TEXT, attempt_count INTEGER, stream INTEGER, input_tokens INTEGER,
    output_tokens INTEGER, cache_read_tokens INTEGER, reasoning_effort TEXT, actual_reasoning_effort TEXT,
    first_token_ms BIGINT, duration_ms BIGINT, actual_cost DOUBLE PRECISION, session_id TEXT, api_key_id TEXT)`)
  await c.query(`CREATE TABLE request_attempts (request_id TEXT, attempt_no INTEGER, vm_id TEXT, model TEXT,
    upstream_status INTEGER, terminal_state TEXT, action TEXT, ttft_ms BIGINT, latency_ms BIGINT, started_at TEXT)`)
  for (const r of rows) {
    await c.query(
      `INSERT INTO usage_logs (id, request_id, created_at, model, requested_model, upstream_model, model_mismatch, vm_id,
        via, protocol, status, api_key_id, input_tokens, output_tokens, actual_cost, first_token_ms)
        VALUES ($9, $1, $2, $3, $3, $3, 0, $4, $5, $6, $7, $8, 10, 5, 0.5, 800)`,
      [r.request_id, r.created_at, r.model, r.vm_id, r.via, r.protocol, r.status, r.key, r.id || crypto.randomUUID()],
    )
  }
  await c.query(
    `INSERT INTO request_attempts VALUES ('own-1', 1, 'gemini:gemini-aaa', 'm', 200, 'ok', null, 900, 2000, $1)`,
    [rows[0].created_at],
  )
  c.release()
  let store = bindings
  return {
    pg: () => true,
    query: async (sql, params) => {
      const cl = await pool.connect()
      try {
        await cl.query(`SET search_path TO ${schema}`)
        return (await cl.query(sql, params)).rows
      } finally {
        cl.release()
      }
    },
    loadEnvironments: async () => [RAW_ENV],
    getBindings: async () => store,
    setBindings: async (v) => {
      store = v
    },
    readBody: async () => ({}),
    now: () => Date.parse('2026-12-11T12:00:00.000Z'),
    close: async () => {
      await pool.query(`DROP SCHEMA ${schema} CASCADE`)
      await pool.end()
    },
  }
}

async function call(handler, path, identity, method = 'GET') {
  let out = null
  const url = new URL(`http://x${path}`)
  await handler({ method, url: path }, {}, url, identity, (_res, status, body) => {
    out = { status, body }
  })
  return out
}

const ROWS = (t) => [
  {
    request_id: 'own-1',
    created_at: t,
    model: 'gemini-4-hydrogen',
    vm_id: 'gemini:gemini-aaa',
    via: 'craggemini',
    protocol: 'google.gemini',
    status: 200,
    key: 'key_cust',
  },
  {
    request_id: 'own-claude',
    created_at: t,
    model: 'claude-opus',
    vm_id: 'vm-1',
    via: 'crag-uds',
    protocol: 'anthropic.messages',
    status: 200,
    key: 'key_cust',
  },
  {
    request_id: 'own-2',
    created_at: t,
    model: 'gemini-4-neon',
    vm_id: 'gemini:gemini-aaa',
    via: 'craggemini',
    protocol: 'google.gemini',
    status: 200,
    key: 'key_cust',
  },
  {
    request_id: 'other-1',
    created_at: t,
    model: 'gemini-4-hydrogen',
    vm_id: 'gemini:gemini-aaa',
    via: 'craggemini',
    protocol: 'google.gemini',
    status: 200,
    key: 'key_other',
  },
]

test('logs and stats only return the bound keys’ Gemini rows (sqlite placeholders)', async () => {
  await scenario(sqliteDeps(ROWS('2026-12-11T11:00:00.000Z'), { cust: ['key_cust'] }))
})

test(
  'logs and stats only return the bound keys’ Gemini rows (PostgreSQL)',
  { skip: !process.env.VM2API_TEST_PG_URL },
  async () => {
    const deps = await pgDeps(ROWS('2026-12-11T11:00:00.000Z'), {
      cust: ['key_cust'],
    })
    try {
      await scenario(deps)
    } finally {
      await deps.close()
    }
  },
)

async function scenario(deps) {
  const h = createGeminiViewerHandler(deps)
  const me = { user: 'cust', role: 'gemini_viewer' }

  const logs = await call(h, '/api/panel/gv/logs?range=24h', me)
  assert.equal(logs.status, 200)
  assert.deepEqual(logs.body.data.items.map((r) => r.request_id).sort(), ['own-1', 'own-2'])
  // Pages by (created_at, id) with text ids (production ids are UUIDs).
  const p1 = await call(h, '/api/panel/gv/logs?range=24h&limit=1', me)
  const c = p1.body.data.next_cursor
  assert.ok(c)
  const p2 = await call(
    h,
    `/api/panel/gv/logs?range=24h&limit=1&cursor_created_at=${encodeURIComponent(c.created_at)}&cursor_id=${encodeURIComponent(c.id)}`,
    me,
  )
  assert.equal(p2.body.data.items.length, 1)
  assert.notEqual(p2.body.data.items[0].request_id, p1.body.data.items[0].request_id)
  assert.equal(p2.body.data.next_cursor, null)
  assert.equal(logs.body.data.items[0].slot, 'g-17')

  const stats = await call(h, '/api/panel/gv/stats?range=24h', me)
  assert.equal(stats.body.data.by_model.length, 2)
  assert.equal(stats.body.data.by_slot[0].requests, 2)
  assert.equal(stats.body.data.by_slot[0].slot, 'g-17')

  const att = await call(h, '/api/panel/gv/logs/own-1/attempts', me)
  assert.equal(att.body.data.attempts[0].slot, 'g-17')
  const foreign = await call(h, '/api/panel/gv/logs/other-1/attempts', me)
  assert.equal(foreign.status, 404)

  // An unbound viewer sees nothing; an admin without ?as= sees nothing either.
  const stranger = await call(h, '/api/panel/gv/logs', {
    user: 'nobody',
    role: 'gemini_viewer',
  })
  assert.deepEqual(stranger.body.data.items, [])
  const admin = await call(h, '/api/panel/gv/logs', {
    user: 'root',
    role: 'admin',
  })
  assert.deepEqual(admin.body.data.items, [])
  const preview = await call(h, '/api/panel/gv/logs?as=cust', {
    user: 'root',
    role: 'admin',
  })
  assert.equal(preview.body.data.items.length, 2)

  const accounts = await call(h, '/api/panel/gv/accounts', me)
  assert.equal(accounts.body.data.accounts[0].traffic_24h.requests, 3)
}
