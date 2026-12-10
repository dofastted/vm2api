import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test from 'node:test'
import { ApiEndpointStore } from '../../src/lib/admin/api-endpoints.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { PANEL_STATUS_SYM, readBody } from '../../src/lib/http/respond.mjs'
import { SchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createSlotIdentityRegistry } from '../../src/lib/vm/slot-code.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

// Regression: pool members built from on-disk vm records (no `getVms` injected)
// must resolve inherited Codex quota from routing.codex.quota. Before the fix,
// `loadVms()` called `listVms(project)` without routing, so `summarizeVm` fell
// back to OPENAI_QUOTA_DEFAULTS and every inheriting Codex member showed
// max_concurrency 2 regardless of the configured global policy.

const SAMPLE_VMS = [
  {
    id: 'vm-codex-inherit',
    name: 'Codex inherit',
    platform: 'openai',
    family: 'codex',
    status: 'running',
    schedulable: true,
    // Inherit global routing.codex.quota for all three knobs.
    policy: { concurrencyOverride: false, rpmOverride: false, sessionsOverride: false, weight: 10 },
    codex: { plan_type: 'pro' },
  },
  {
    id: 'vm-codex-override',
    name: 'Codex override',
    platform: 'openai',
    family: 'codex',
    status: 'running',
    schedulable: true,
    // Explicit per-slot overrides must keep winning over routing.
    policy: { maxConcurrency: 3, concurrencyOverride: true, weight: 10 },
    codex: { plan_type: 'pro' },
  },
]

async function makeHarness(t, { routing = {} } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pools-inherited-codex-'))
  const pg = await openTestDatabase({ global: true, prefix: 'kin_pools_codex' })
  t.after(async () => {
    await pg.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const vmsDir = path.join(dir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  for (const vm of SAMPLE_VMS) {
    fs.writeFileSync(path.join(vmsDir, `${vm.id}.json`), JSON.stringify(vm, null, 2))
  }
  const apiKeyStore = new ApiKeyStore({ dataDir: dir, db: pg.db })
  // Deliberately no `getVms`: force the `cfg.paths.project` -> listVms path.
  const handler = createSchedulerPoolsHandler({
    getDb: () => apiKeyStore.db,
    getRouting: () => routing,
    cfg: { paths: { project: dir, data: dir } },
    apiKeyStore,
    apiEndpointStore: { listRaw: () => [], list: () => [], get: () => null },
    geminiScheduler: { listEnvironments: () => [] },
    json: (_res, status, payload) => ({ status, body: payload }),
    readBody,
  })
  const call = async (method, urlPath, body = null) => {
    const chunks = body == null ? [] : [Buffer.from(JSON.stringify(body))]
    const req = Readable.from(chunks)
    req.method = method
    req.url = urlPath
    req.headers = { 'content-type': 'application/json' }
    req._testAuth = { role: 'admin', user: 'admin', userId: 'u-admin' }
    const u = new URL(`http://localhost${urlPath}`)
    return handler(req, {}, u.pathname, u)
  }
  return { dir, call }
}

async function createOpenaiPoolAndReadMembers(h) {
  const created = await h.call('POST', '/api/panel/pools', {
    name: 'Codex inherited quota',
    provider_scope: 'openai',
    members: SAMPLE_VMS.map((vm) => ({ node_id: vm.id, node_type: 'codex_vm' })),
  })
  assert.equal(created.status, 201, JSON.stringify(created.body))
  const poolId = created.body.data.pool.id
  const listed = await h.call('GET', '/api/panel/pools')
  assert.equal(listed.status, 200, JSON.stringify(listed.body))
  const pool = listed.body.data.pools.find((p) => p.id === poolId)
  assert.ok(pool, 'created pool must appear in GET /api/panel/pools')
  const byNode = new Map((pool.members || []).map((m) => [m.node_id, m]))
  return { pool, byNode }
}

test('pool members inherit max_concurrency from routing.codex.quota for on-disk Codex slots', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const h = await makeHarness(t, { routing: { codex: { quota: { max_concurrency: 4 } } } })
  const { pool, byNode } = await createOpenaiPoolAndReadMembers(h)

  const inherit = byNode.get('vm-codex-inherit')
  assert.ok(inherit, 'inheriting member present')
  assert.equal(inherit.max_concurrency, 4)

  const override = byNode.get('vm-codex-override')
  assert.ok(override, 'overriding member present')
  assert.equal(override.max_concurrency, 3)

  // Pool-level capacity is the sum over members.
  assert.equal(pool.max_concurrency, 7)
})

test('pool members fall back to built-in Codex quota defaults when routing has no codex.quota', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const h = await makeHarness(t, { routing: {} })
  const { byNode } = await createOpenaiPoolAndReadMembers(h)
  assert.equal(byNode.get('vm-codex-inherit').max_concurrency, 2)
  assert.equal(byNode.get('vm-codex-override').max_concurrency, 3)
})

test('POST /api/panel/pools inherits only the global sticky TTLs (clamped), keeps the enabled switches at pool defaults, and PATCH never re-inherits (#2793)', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const routing = {
    sticky: {
      enabled: false,
      machine_enabled: false,
      machine_ttl_seconds: 172_800,
      session_ttl_seconds: 7_200,
      ttl_seconds: 86_400,
    },
  }
  const h = await makeHarness(t, { routing })

  const inherited = await h.call('POST', '/api/panel/pools', {
    name: 'Inherited Global Sticky',
    provider_scope: 'anthropic',
  })
  assert.equal(inherited.status, 201, JSON.stringify(inherited.body))
  const p1 = inherited.body.data.pool
  assert.equal(p1.machine_ttl_seconds, 172_800)
  assert.equal(p1.session_ttl_seconds, 7_200)
  // 全局粘性开关关闭不会把新池的开关一并关掉。
  assert.equal(p1.machine_sticky_enabled, true)
  assert.equal(p1.session_sticky_enabled, true)

  // 全局值之后变化，已建池的 PATCH 不再重新继承。
  routing.sticky = { enabled: true, machine_ttl_seconds: 86_400, session_ttl_seconds: 3_600 }
  const patched = await h.call('PATCH', `/api/panel/pools/${p1.id}`, { description: 'keep persisted sticky settings' })
  assert.equal(patched.status, 200, JSON.stringify(patched.body))
  assert.equal(patched.body.data.pool.machine_ttl_seconds, 172_800)
  assert.equal(patched.body.data.pool.session_ttl_seconds, 7_200)

  // 显式传入的池级值优先于全局值。
  const explicit = await h.call('POST', '/api/panel/pools', {
    name: 'Explicit Pool Sticky',
    provider_scope: 'anthropic',
    machine_sticky_enabled: false,
    machine_ttl_seconds: 259_200,
    session_sticky_enabled: false,
    session_ttl_seconds: 14_400,
  })
  assert.equal(explicit.status, 201, JSON.stringify(explicit.body))
  assert.equal(explicit.body.data.pool.machine_ttl_seconds, 259_200)
  assert.equal(explicit.body.data.pool.session_ttl_seconds, 14_400)
  assert.equal(explicit.body.data.pool.machine_sticky_enabled, false)
  assert.equal(explicit.body.data.pool.session_sticky_enabled, false)

  // 全局值越界时夹到池级 TTL 的合法范围（machine 60..2_592_000，session 60..604_800）。
  routing.sticky = { machine_ttl_seconds: 9_999_999, session_ttl_seconds: 1 }
  const clamped = await h.call('POST', '/api/panel/pools', {
    name: 'Clamped Global Sticky',
    provider_scope: 'anthropic',
  })
  assert.equal(clamped.status, 201, JSON.stringify(clamped.body))
  assert.equal(clamped.body.data.pool.machine_ttl_seconds, 2_592_000)
  assert.equal(clamped.body.data.pool.session_ttl_seconds, 60)
  routing.sticky = { machine_ttl_seconds: 10, session_ttl_seconds: 9_999_999 }
  const clampedOpposite = await h.call('POST', '/api/panel/pools', {
    name: 'Clamped Opposite',
    provider_scope: 'anthropic',
  })
  assert.equal(clampedOpposite.body.data.pool.machine_ttl_seconds, 60)
  assert.equal(clampedOpposite.body.data.pool.session_ttl_seconds, 604_800)

  // 旧别名：只有 device_ttl_seconds / ttl_seconds 的存量配置同样生效；全局无 sticky 段时回落到池级缺省。
  routing.sticky = { device_ttl_seconds: 345_600, ttl_seconds: 5_400 }
  const legacy = await h.call('POST', '/api/panel/pools', { name: 'Legacy Alias Sticky', provider_scope: 'anthropic' })
  assert.equal(legacy.body.data.pool.machine_ttl_seconds, 345_600)
  assert.equal(legacy.body.data.pool.session_ttl_seconds, 5_400)
  delete routing.sticky
  const bare = await h.call('POST', '/api/panel/pools', { name: 'No Global Sticky', provider_scope: 'anthropic' })
  assert.equal(bare.body.data.pool.machine_ttl_seconds, 604_800)
  assert.equal(bare.body.data.pool.session_ttl_seconds, 86_400)
})

function makeMockRes() {
  const headers = {}
  return {
    status: null,
    body: null,
    headers,
    setHeader(k, v) {
      headers[String(k).toLowerCase()] = v
    },
    writeHead(status, extra = {}) {
      this.status = status
      for (const [k, v] of Object.entries(extra)) headers[String(k).toLowerCase()] = v
    },
    end() {},
  }
}

test('SchedulerPoolsRepo and pools GET routes execute 0 db.prepare() with explicit pgPool and preserve ETag/304', async () => {
  let prepareCalls = 0
  const poisonDb = {
    engine: 'postgres',
    prepare() {
      prepareCalls += 1
      throw new Error('sync db.prepare must not be called on async PG reads')
    },
  }
  const futureMs = Date.now() + 120_000
  const poolRows = [
    {
      id: 'pool_async_1',
      slug: 'async-1',
      name: 'Async Pool 1',
      description: 'desc',
      enabled: 1,
      exclusive_members: 0,
      provider_scope: 'mixed',
      plan_tags_json: '["pro"]',
      pool_role: 'primary',
      sort_order: 0,
      fallback_pool_id: null,
      allow_cross_prompt_fallback: 0,
      intra_tier_strategy: 'least_inflight_swrr',
      session_queue_max: 16,
      session_queue_timeout_ms: 60000,
      queue_wait_ms: 15000,
      queue_max: 50,
      machine_sticky_enabled: 1,
      machine_ttl_seconds: 604800,
      session_sticky_enabled: 1,
      session_ttl_seconds: 86400,
      session_busy_wait_ms: 0,
      session_overflow_policy: 'spill_immediately',
      system_prompt_mode: 'official',
      system_prompt_preset: 'official_full',
      system_prompt_text: '',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      required_runtime_capabilities_json: '[]',
      config_version: '3',
      created_at: '2026-12-01T00:00:00.000Z',
      updated_at: '2026-12-01T00:00:00.000Z',
    },
  ]
  const memberRows = [
    {
      pool_id: 'pool_async_1',
      node_type: 'claude_vm',
      node_id: 'vm-a1',
      enabled: 1,
      member_role: 'active',
      weight_tier_override: null,
      sub_weight_override: 25,
      member_order: 0,
      created_at: '2026-12-01T00:00:00.000Z',
      updated_at: '2026-12-01T00:00:00.000Z',
    },
  ]
  const keyRows = [
    {
      api_key_id: 'key_1',
      pool_id: 'pool_async_1',
      is_default: 1,
      created_at: '2026-12-01T00:00:00.000Z',
      name: 'Primary Key',
      key_prefix: 'sk-vm-1111',
      status: 'active',
      pool_binding_mode: 'strict_pool',
      max_concurrency: 5,
      rpm: 60,
      requests: '42',
    },
  ]
  const penaltyRows = [
    {
      node_type: 'claude_vm',
      node_id: 'vm-a1',
      model_scope: '*',
      reason: 'http_429',
      cooldown_until_ms: String(futureMs),
      ladder_step: 2,
      updated_at: '2026-12-01T00:00:00.000Z',
    },
  ]
  const fakePgPool = {
    async query(sql, params = []) {
      if (sql.includes('FROM scheduler_pools WHERE id = $1')) {
        return { rows: poolRows.filter((r) => r.id === params[0]) }
      }
      if (sql.includes('FROM scheduler_pools ORDER BY')) {
        return { rows: [...poolRows] }
      }
      if (sql.includes('FROM scheduler_pool_members WHERE pool_id = $1')) {
        return { rows: memberRows.filter((r) => r.pool_id === params[0]) }
      }
      if (sql.includes('FROM scheduler_pool_members ORDER BY')) {
        return { rows: [...memberRows] }
      }
      if (sql.includes('FROM api_key_pool_bindings b') && sql.includes('WHERE b.pool_id = $1')) {
        return { rows: keyRows.filter((r) => r.pool_id === params[0]) }
      }
      if (sql.includes('FROM api_key_pool_bindings b')) {
        return { rows: [...keyRows] }
      }
      if (sql.includes('FROM scheduler_node_penalties WHERE cooldown_until_ms > $1')) {
        return { rows: penaltyRows.filter((r) => Number(r.cooldown_until_ms) > Number(params[0])) }
      }
      throw new Error(`unexpected SQL: ${sql}`)
    },
  }

  const repo = new SchedulerPoolsRepo(poisonDb, { pgPool: fakePgPool })
  assert.equal((await repo.listAsync()).length, 1)
  assert.equal((await repo.getAsync('pool_async_1')).config_version, 3)
  assert.equal(await repo.getAsync('missing'), null)
  assert.equal((await repo.listMembersAsync('pool_async_1')).length, 1)
  assert.equal((await repo.listAllBoundKeySummariesAsync())[0].requests, 42)
  assert.equal((await repo.listBoundKeySummariesByPoolAsync('pool_async_1'))[0].is_default, true)
  assert.equal((await repo.listActiveNodePenaltiesAsync(Date.now()))[0].cooldown_until_ms, futureMs)
  assert.equal(prepareCalls, 0)

  let listRawAsyncCalls = 0
  let snapshotAsyncCalls = 0
  const handler = createSchedulerPoolsHandler({
    getDb: () => poisonDb,
    pgPool: fakePgPool,
    getVms: () => [{ id: 'vm-a1', name: 'VM A1', status: 'running', schedulable: true }],
    apiEndpointStore: {
      listRaw() {
        throw new Error('sync listRaw must not run when listRawAsync exists')
      },
      async listRawAsync() {
        listRawAsyncCalls += 1
        return []
      },
    },
    accountQuota: {
      snapshot() {
        throw new Error('sync snapshot must not run when snapshotAsync exists')
      },
      async snapshotAsync() {
        snapshotAsyncCalls += 1
        return null
      },
    },
    json(res, status, body) {
      res.status = status
      res.body = body
      res[PANEL_STATUS_SYM] = status
      return true
    },
    readBody,
  })

  const listRes = makeMockRes()
  await handler({ method: 'GET', headers: {} }, listRes, '/api/panel/pools', new URL('http://x/api/panel/pools'))
  assert.equal(listRes.status, 200)
  assert.equal(listRes.body.data.pools[0].id, 'pool_async_1')
  assert.equal(listRes.body.data.pools[0].members[0].cooldown_reason, 'http_429')
  assert.equal(listRes.body.data.pools[0].bound_keys_count, 1)
  assert.equal(listRawAsyncCalls, 1)
  assert.equal(snapshotAsyncCalls, 1)
  assert.ok(listRes.headers.etag)

  const list304 = makeMockRes()
  await handler(
    { method: 'GET', headers: { 'if-none-match': listRes.headers.etag } },
    list304,
    '/api/panel/pools',
    new URL('http://x/api/panel/pools'),
  )
  assert.equal(list304.status, 304)
  assert.equal(list304[PANEL_STATUS_SYM], 304)

  const filteredRes = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    filteredRes,
    '/api/panel/pools',
    new URL('http://x/api/panel/pools?plan_tag=pro&enabled=1'),
  )
  assert.equal(filteredRes.status, 200)
  assert.notEqual(filteredRes.headers.etag, listRes.headers.etag)
  const filtered304 = makeMockRes()
  await handler(
    { method: 'GET', headers: { 'if-none-match': filteredRes.headers.etag } },
    filtered304,
    '/api/panel/pools',
    new URL('http://x/api/panel/pools?plan_tag=pro&enabled=1'),
  )
  assert.equal(filtered304.status, 304)
  assert.equal(filtered304[PANEL_STATUS_SYM], 304)

  // Single-pool lookup via baseline hit + 304
  const singleRes = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    singleRes,
    '/api/panel/pools/pool_async_1',
    new URL('http://x/api/panel/pools/pool_async_1'),
  )
  assert.equal(singleRes.status, 200)
  assert.equal(singleRes.body.data.pool.id, 'pool_async_1')

  // Baseline-hit fallback when a second pool appears directly in PG
  poolRows.push({ ...poolRows[0], id: 'pool_async_2', slug: 'async-2', name: 'Async Pool 2' })
  const fallbackRes = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    fallbackRes,
    '/api/panel/pools/pool_async_2',
    new URL('http://x/api/panel/pools/pool_async_2'),
  )
  assert.equal(fallbackRes.status, 200)
  assert.equal(fallbackRes.body.data.pool.id, 'pool_async_2')

  // GET /api/panel/pools/:id/keys stays async too
  const keysRes = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    keysRes,
    '/api/panel/pools/pool_async_1/keys',
    new URL('http://x/api/panel/pools/pool_async_1/keys'),
  )
  assert.equal(keysRes.status, 200)
  assert.equal(keysRes.body.data.keys[0].api_key_id, 'key_1')
  assert.equal(prepareCalls, 0, 'all async PG GET pool routes must execute 0 sync db.prepare calls')
})

test('PG18 GET /api/panel/pools, /pools/:id, and /pools/:id/keys execute 0 Atomics.wait and 0 db.prepare with full live context', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pools-pg-p5-'))
  const pg = await openTestDatabase({ global: true, prefix: 'kin_pools_p5' })
  t.after(async () => {
    await pg.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const apiKeyStore = new ApiKeyStore({ dataDir: dir, db: pg.db })
  const apiEndpointStore = new ApiEndpointStore({ dataDir: dir, db: pg.db })
  const settingsRepo = new SettingsRepo(pg.db)
  const geminiSlotPrefs = createGeminiSlotPrefs({ settingsRepo })
  const slotRegistry = createSlotIdentityRegistry({ db: pg.db })
  const repo = new SchedulerPoolsRepo(pg.db)

  slotRegistry.ensureSlot({ rawId: 'vm-live-1', provider: 'anthropic', email: 'c1@example.test' })
  slotRegistry.ensureSlot({ rawId: 'gemini-111111111111111111111111', provider: 'gemini', email: 'g1@example.test' })
  geminiSlotPrefs.patch('gemini-111111111111111111111111', { display_name: 'Gem Display', weight: 42 })
  const ep = apiEndpointStore.create({
    name: 'EP Alpha',
    kind: 'custom',
    protocol: 'anthropic',
    base_url: 'https://api.example.test',
  })
  const activeKey = apiKeyStore.create({ name: 'Bound Active' })
  const deletedKey = apiKeyStore.create({ name: 'Bound Deleted' })

  const pool = repo.insert({
    id: 'pool_pg_live',
    name: 'PG Live Pool',
    provider_scope: 'mixed',
    plan_tags: ['pro'],
  })
  repo.setMembers(pool.id, [
    { node_type: 'claude_vm', node_id: 'vm-live-1' },
    { node_type: 'claude_vm', node_id: 'vm-unregistered-miss' },
    { node_type: 'gemini_env', node_id: 'gemini-111111111111111111111111' },
    { node_type: 'api_endpoint', node_id: ep.id },
  ])
  repo.setKeyBindings(activeKey.id, [pool.id], { defaultPoolId: pool.id, bindingMode: 'strict_pool' })
  repo.setKeyBindings(deletedKey.id, [pool.id], { defaultPoolId: pool.id, bindingMode: 'strict_pool' })
  apiKeyStore.remove(deletedKey.id)

  const futureMs = Date.now() + 180_000
  repo.upsertNodePenalty({
    node_type: 'claude_vm',
    node_id: 'vm-live-1',
    model_scope: '*',
    reason: 'http_429',
    cooldown_until_ms: futureMs,
    ladder_step: 1,
  })

  // Exact repo async vs sync parity
  const now = Date.now()
  assert.deepEqual(await repo.listAsync(), repo.list())
  assert.deepEqual(await repo.getAsync(pool.id), repo.get(pool.id))
  assert.deepEqual(await repo.listAllBoundKeySummariesAsync(), repo.listAllBoundKeySummaries())
  assert.deepEqual(await repo.listBoundKeySummariesByPoolAsync(pool.id), repo.listBoundKeySummariesByPool(pool.id))
  assert.deepEqual(await repo.listActiveNodePenaltiesAsync(now), repo.listActiveNodePenalties(now))

  // Evict settings entity L1 so cold GET must warm gemini_slot_prefs asynchronously.
  await getCacheRuntime().entity.invalidateSettings()
  await getCacheRuntime().dashboard.invalidateNamespaces(['panel'])

  const handler = createSchedulerPoolsHandler({
    getDb: () => pg.db,
    getVms: () => [
      { id: 'vm-live-1', name: 'Claude Live', status: 'running', schedulable: true },
      { id: 'vm-unregistered-miss', name: 'Claude Miss', status: 'running', schedulable: true },
    ],
    apiKeyStore,
    apiEndpointStore,
    geminiScheduler: {
      listEnvironments: () => [{ id: 'gemini-111111111111111111111111', name: 'Gem Raw', schedulable: true }],
    },
    geminiSlotPrefs,
    slotRegistry,
    accountQuota: {
      snapshot() {
        throw new Error('sync accountQuota.snapshot must not run on PG GET')
      },
      async snapshotAsync() {
        return { accounts: [] }
      },
    },
    json(res, status, body) {
      res.status = status
      res.body = body
      res[PANEL_STATUS_SYM] = status
      return true
    },
    readBody,
  })

  let waitCalls = 0
  let prepareCalls = 0
  const origWait = Atomics.wait
  const origPrepare = pg.db.prepare.bind(pg.db)
  Atomics.wait = (...args) => {
    waitCalls += 1
    return origWait(...args)
  }
  pg.db.prepare = (...args) => {
    prepareCalls += 1
    return origPrepare(...args)
  }
  t.after(() => {
    Atomics.wait = origWait
    pg.db.prepare = origPrepare
  })

  // 1. Cold baseline GET /api/panel/pools
  const r1 = makeMockRes()
  await handler({ method: 'GET', headers: {} }, r1, '/api/panel/pools', new URL('http://x/api/panel/pools'))
  assert.equal(r1.status, 200)
  const pView = r1.body.data.pools.find((x) => x.id === pool.id)
  assert.equal(pView.bound_keys.length, 1, 'soft-deleted bound key must be excluded')
  assert.equal(pView.bound_keys[0].api_key_id, activeKey.id)
  const claudeMem = pView.members.find((m) => m.node_id === 'vm-live-1')
  assert.equal(claudeMem.slot_code, 'vm-a-01')
  assert.equal(claudeMem.email, 'c1@example.test')
  assert.equal(claudeMem.cooldown_reason, 'http_429')
  assert.equal(pView.members.find((m) => m.node_id === 'vm-unregistered-miss').slot_code, null)
  const gemMem = pView.members.find((m) => m.node_id === 'gemini-111111111111111111111111')
  assert.equal(gemMem.slot_code, 'g-01')
  assert.equal(gemMem.name, 'Gem Display')
  assert.equal(gemMem.effective_sub_weight, 42)
  assert.equal(pView.members.find((m) => m.node_id === ep.id).name, 'EP Alpha')

  // 2. Conditional 304 on /pools
  const r304 = makeMockRes()
  await handler(
    { method: 'GET', headers: { 'if-none-match': r1.headers.etag } },
    r304,
    '/api/panel/pools',
    new URL('http://x/api/panel/pools'),
  )
  assert.equal(r304.status, 304)
  assert.equal(r304[PANEL_STATUS_SYM], 304)

  // 3. Single-pool baseline hit + 304
  const s1 = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    s1,
    `/api/panel/pools/${pool.id}`,
    new URL(`http://x/api/panel/pools/${pool.id}`),
  )
  assert.equal(s1.status, 200)
  const s304 = makeMockRes()
  await handler(
    { method: 'GET', headers: { 'if-none-match': s1.headers.etag } },
    s304,
    `/api/panel/pools/${pool.id}`,
    new URL(`http://x/api/panel/pools/${pool.id}`),
  )
  assert.equal(s304.status, 304)
  assert.equal(s304[PANEL_STATUS_SYM], 304)

  // 4. Insert a new pool directly via pgPool to exercise baseline-hit single-pool async fallback
  const nowIso = new Date().toISOString()
  await pg.pgPool.query(
    `INSERT INTO scheduler_pools (id, slug, name, enabled, provider_scope, system_prompt_mode, created_at, updated_at)
       VALUES ($1, $2, $3, 1, 'anthropic', 'official', $4, $4)`,
    ['pool_pg_replica', 'pg-replica', 'PG Replica Pool', nowIso],
  )
  const sReplica = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    sReplica,
    '/api/panel/pools/pool_pg_replica',
    new URL('http://x/api/panel/pools/pool_pg_replica'),
  )
  assert.equal(sReplica.status, 200)
  assert.equal(sReplica.body.data.pool.name, 'PG Replica Pool')

  // 5. Missing pool returns 404 without sync queries
  const sMissing = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    sMissing,
    '/api/panel/pools/pool_does_not_exist',
    new URL('http://x/api/panel/pools/pool_does_not_exist'),
  )
  assert.equal(sMissing.status, 404)

  // 6. ?refresh=1 bypass and GET /pools/:id/keys
  const rBypass = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    rBypass,
    '/api/panel/pools',
    new URL('http://x/api/panel/pools?refresh=1'),
  )
  assert.equal(rBypass.status, 200)
  assert.equal(rBypass.body.data.pools.length, 2)

  const kRes = makeMockRes()
  await handler(
    { method: 'GET', headers: {} },
    kRes,
    `/api/panel/pools/${pool.id}/keys`,
    new URL(`http://x/api/panel/pools/${pool.id}/keys`),
  )
  assert.equal(kRes.status, 200)
  assert.equal(kRes.body.data.keys.length, 1)
  assert.equal(kRes.body.data.keys[0].api_key_id, activeKey.id)

  assert.equal(waitCalls, 0, 'PG18 pools GET routes must execute 0 Atomics.wait')
  assert.equal(prepareCalls, 0, 'PG18 pools GET routes must execute 0 sync db.prepare')
})

test('PG18 pool members convert 0..1 quota utilization ratios to percents and /scheduler/explain enriches resolved member_role, live restrictions, and excluded names', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pools-pct-explain-'))
  const pg = await openTestDatabase({ global: true, prefix: 'kin_pools_pct_exp' })
  t.after(async () => {
    await pg.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const vms = [
    {
      id: 'vm-crag-1',
      name: 'Claude CRAG 1',
      platform: 'anthropic',
      dataplane: 'crag',
      runtime_kind: 'crag',
      status: 'running',
      schedulable: true,
      policy: { max_concurrency: 6, weight: 20, priority: 3 },
      claude: { account_tier: 'max_20x', email: 'crag1@example.test' },
    },
    {
      id: 'vm-legacy-1',
      name: 'Claude Standby 1',
      platform: 'anthropic',
      dataplane: 'crag',
      runtime_kind: 'crag',
      status: 'running',
      schedulable: true,
      policy: { max_concurrency: 4, weight: 10 },
      claude: { account_tier: 'pro', email: 'legacy1@example.test' },
    },
  ]
  const accountSnap = {
    accounts: [
      {
        id: 'vm-crag-1',
        vm_id: 'vm-crag-1',
        email: 'crag1@example.test',
        unified: { '5h': { utilization: 0.42 }, '7d': { utilization: 0.875 } },
      },
      {
        id: 'vm-legacy-1',
        vm_id: 'vm-legacy-1',
        email: 'legacy1@example.test',
        unified: { '5h': { utilization: 65 }, '7d': {} },
      },
    ],
  }
  const accountQuota = {
    snapshot: () => accountSnap,
    snapshotAsync: async () => accountSnap,
    findForVm: (vm) => accountSnap.accounts.find((a) => a.vm_id === vm.id) || null,
  }
  let fallbackPoolId = null
  const schedulerRuntime = {
    configVersion: 7,
    peekLiveSnapshot: () => ({
      nodes: [
        {
          node_key: 'claude_vm:vm-legacy-1',
          availability_state: 'available',
          restricted: true,
          restrict_reasons: ['rate_limited_429'],
        },
      ],
    }),
    explainDispatch: async ({ originPoolId }) => ({
      resolved_pool_id: fallbackPoolId || originPoolId,
      selected_node: { node_key: 'claude_vm:vm-legacy-1' },
      explain: {
        origin_pool_id: originPoolId,
        resolved_pool_id: fallbackPoolId || originPoolId,
        fallback_chain: [originPoolId, fallbackPoolId].filter(Boolean),
        order: [
          {
            node: 'claude_vm:vm-legacy-1',
            tier: 5,
            sub_weight: 10,
            sub_bucket: 0,
            in_flight: 1,
            max_conc: 4,
            active_sessions: 1,
            max_sessions: 4,
            sunk: false,
          },
        ],
        excluded: [
          {
            node: 'claude_vm:vm-crag-1',
            pool_id: originPoolId,
            reason: 'quota_gate_reached',
            detail: '5h exhausted',
          },
        ],
      },
    }),
  }
  const apiKeyStore = new ApiKeyStore({ dataDir: dir, db: pg.db })
  const handler = createSchedulerPoolsHandler({
    getDb: () => apiKeyStore.db,
    pgPool: pg.pgPool,
    getVms: () => vms,
    apiKeyStore,
    apiEndpointStore: { listRaw: () => [], list: () => [], get: () => null },
    geminiScheduler: { listEnvironments: () => [] },
    accountQuota,
    schedulerRuntime,
    json: (_res, status, payload) => ({ status, body: payload }),
    readBody,
  })
  const call = async (method, urlPath, body = null) => {
    const chunks = body == null ? [] : [Buffer.from(JSON.stringify(body))]
    const req = Readable.from(chunks)
    req.method = method
    req.url = urlPath
    req.headers = { 'content-type': 'application/json' }
    req._testAuth = { role: 'admin', user: 'admin', userId: 'u-admin' }
    const u = new URL(`http://localhost${urlPath}`)
    return handler(req, {}, u.pathname, u)
  }

  const fbCreated = await call('POST', '/api/panel/pools', {
    name: 'Fallback Anthropic Pool',
    provider_scope: 'anthropic',
    members: [{ node_type: 'claude_vm', node_id: 'vm-legacy-1', member_role: 'standby', enabled: true }],
  })
  assert.equal(fbCreated.status, 201)
  fallbackPoolId = fbCreated.body.data.pool.id

  const primaryCreated = await call('POST', '/api/panel/pools', {
    name: 'Primary Anthropic Pool',
    provider_scope: 'anthropic',
    fallback_pool_id: fallbackPoolId,
    members: [{ node_type: 'claude_vm', node_id: 'vm-crag-1', member_role: 'active', enabled: true }],
  })
  assert.equal(primaryCreated.status, 201)
  const primary = primaryCreated.body.data.pool
  assert.equal(primary.members[0].quota_util_5h_pct, 42)
  assert.equal(primary.members[0].quota_util_7d_pct, 87.5)

  const fbDetail = await call('GET', `/api/panel/pools/${fallbackPoolId}`)
  assert.equal(fbDetail.status, 200)
  assert.equal(fbDetail.body.data.pool.members[0].quota_util_5h_pct, 65)
  assert.equal(fbDetail.body.data.pool.members[0].quota_util_7d_pct, null)

  const explained = await call('POST', '/api/panel/scheduler/explain', {
    pool_id: primary.id,
    model: 'claude-sonnet-4-5',
    protocol: 'anthropic',
  })
  assert.equal(explained.status, 200)
  const data = explained.body.data
  assert.equal(data.resolved_pool_id, fallbackPoolId)
  assert.equal(data.order.length, 1)
  assert.equal(data.order[0].member_role, 'standby')
  assert.equal(data.order[0].restricted, true)
  assert.deepEqual(data.order[0].restrict_reasons, ['rate_limited_429'])
  assert.equal(data.excluded.length, 1)
  assert.equal(data.excluded[0].name, 'Claude CRAG 1')
})

test('POST/PATCH /api/panel/pools persists unbound_idle_first_window_seconds (0..86400 or null inherit) on PG18 and compiles into ConfigSnapshot', {
  skip: !getTestPgUrl(),
}, async () => {
  const tdb = await openTestDatabase({ global: true, prefix: 'vm2api_pool_idle' })
  try {
    const apiKeyStore = new ApiKeyStore({ db: tdb.db })
    const repo = new SchedulerPoolsRepo(tdb.db)
    const sampleVms = [
      {
        id: 'vm-crag-1',
        name: 'Claude CRAG 1',
        platform: 'anthropic',
        dataplane: 'crag',
        runtime_kind: 'crag',
        status: 'running',
        schedulable: true,
        policy: { max_concurrency: 6, weight: 20, priority: 3 },
      },
    ]
    const handler = createSchedulerPoolsHandler({
      getDb: () => tdb.db,
      getVms: () => sampleVms,
      apiKeyStore,
      apiEndpointStore: { listRaw: () => [], list: () => [], get: () => null },
      geminiScheduler: { listEnvironments: () => [] },
      json: (_res, status, payload) => ({ status, body: payload }),
      readBody,
    })
    const callPool = async (method, urlPath, body = null) => {
      const chunks = body == null ? [] : [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))]
      const req = Readable.from(chunks)
      req.method = method
      req.url = urlPath
      req.headers = { 'content-type': 'application/json' }
      req._testAuth = { role: 'admin', user: 'admin', userId: 'u-admin' }
      const u = new URL(`http://localhost${urlPath}`)
      return handler(req, {}, u.pathname, u)
    }

    const createDefault = await callPool('POST', '/api/panel/pools', {
      name: 'Idle Window Inherit Pool',
      provider_scope: 'anthropic',
      intra_tier_strategy: 'cache_first',
    })
    assert.equal(createDefault.status, 201)
    const poolId = createDefault.body.data.pool.id
    assert.equal(createDefault.body.data.pool.unbound_idle_first_window_seconds, null)
    assert.equal(repo.get(poolId).unbound_idle_first_window_seconds, null)

    const patchZero = await callPool('PATCH', `/api/panel/pools/${poolId}`, {
      unbound_idle_first_window_seconds: 0,
    })
    assert.equal(patchZero.status, 200)
    assert.equal(patchZero.body.data.pool.unbound_idle_first_window_seconds, 0)
    assert.equal(repo.get(poolId).unbound_idle_first_window_seconds, 0)

    const rt = new SchedulerRuntime({
      client: { isReady: () => false },
      getDb: () => tdb.db,
      getVms: () => sampleVms,
      getRoutingConfig: () => ({ pool: { strategy: 'cache_first', unbound_idle_first_window_seconds: 1800 } }),
    })
    assert.equal(rt.buildConfigSnapshot().pools.find((p) => p.id === poolId)?.unbound_idle_first_window_seconds, 0)

    const patchCustom = await callPool('PATCH', `/api/panel/pools/${poolId}`, {
      unbound_idle_first_window_seconds: 7200,
    })
    assert.equal(patchCustom.status, 200)
    assert.equal(patchCustom.body.data.pool.unbound_idle_first_window_seconds, 7200)
    assert.equal(rt.buildConfigSnapshot().pools.find((p) => p.id === poolId)?.unbound_idle_first_window_seconds, 7200)

    const patchInherit = await callPool('PATCH', `/api/panel/pools/${poolId}`, {
      unbound_idle_first_window_seconds: null,
    })
    assert.equal(patchInherit.status, 200)
    assert.equal(patchInherit.body.data.pool.unbound_idle_first_window_seconds, null)
    assert.equal(rt.buildConfigSnapshot().pools.find((p) => p.id === poolId)?.unbound_idle_first_window_seconds, 1800)

    const badRange = await callPool('PATCH', `/api/panel/pools/${poolId}`, {
      unbound_idle_first_window_seconds: 90_000,
    })
    assert.equal(badRange.status, 400)
    assert.equal(badRange.body.error.code, 'invalid_unbound_idle_first_window_seconds')

    // A PATCH that does not mention the field must leave the stored override untouched.
    const patchSet = await callPool('PATCH', `/api/panel/pools/${poolId}`, {
      unbound_idle_first_window_seconds: 900,
    })
    assert.equal(patchSet.status, 200)
    const patchOther = await callPool('PATCH', `/api/panel/pools/${poolId}`, { name: 'Idle Window Renamed Pool' })
    assert.equal(patchOther.status, 200)
    assert.equal(patchOther.body.data.pool.unbound_idle_first_window_seconds, 900)
    assert.equal(repo.get(poolId).unbound_idle_first_window_seconds, 900)

    // POST with an explicit value persists it (not only the null default).
    const createWithValue = await callPool('POST', '/api/panel/pools', {
      name: 'Idle Window Explicit Pool',
      provider_scope: 'anthropic',
      intra_tier_strategy: 'cache_first',
      unbound_idle_first_window_seconds: 450,
    })
    assert.equal(createWithValue.status, 201)
    assert.equal(createWithValue.body.data.pool.unbound_idle_first_window_seconds, 450)
    assert.equal(repo.get(createWithValue.body.data.pool.id).unbound_idle_first_window_seconds, 450)
  } finally {
    await tdb.close()
  }
})
