import test from 'node:test'
import assert from 'node:assert/strict'
import { validTimezone } from '../../src/lib/core/timezone.mjs'
import { GeminiOwnersRepo } from '../../src/lib/db/repos/gemini-owners-repo.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'

function fakeDb() {
  const rows = new Map()
  const calls = { list: 0, get: 0 }
  const db = {
    calls,
    rows,
    prepare(sql) {
      if (/^\s*SELECT .* WHERE env_id = \?/.test(sql)) {
        return {
          get: (id) => {
            calls.get++
            return rows.has(id) ? { env_id: id, owner_user_id: rows.get(id) } : undefined
          },
        }
      }
      if (/WHERE owner_user_id = \?/.test(sql)) {
        return { all: (o) => [...rows].filter(([, v]) => v === o).map(([env_id]) => ({ env_id })) }
      }
      if (/^\s*SELECT/.test(sql)) {
        return {
          all: () => {
            calls.list++
            return [...rows].map(([env_id, owner_user_id]) => ({ env_id, owner_user_id }))
          },
        }
      }
      if (/^\s*INSERT/.test(sql)) {
        return {
          run: (id, owner) => {
            const changed = rows.get(id) !== owner
            rows.set(id, owner)
            return { changes: changed ? 1 : 0 }
          },
        }
      }
      if (/^\s*DELETE/.test(sql)) {
        return { run: (id) => ({ changes: rows.delete(id) ? 1 : 0 }) }
      }
      throw new Error(`unexpected sql ${sql}`)
    },
  }
  return db
}

test('validTimezone keeps its results and memoizes them', () => {
  assert.equal(validTimezone('america/los_angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('America/Los_Angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('america/los_angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('Not/AZone'), '')
  assert.equal(validTimezone('Not/AZone'), '')
  assert.equal(validTimezone('+08:00'), '')
  assert.equal(validTimezone(''), '')
  assert.equal(validTimezone(null), '')
  assert.equal(validTimezone('UTC'), 'UTC')
})

test('getOwner answers a burst of lookups from one owner snapshot', () => {
  const db = fakeDb()
  db.rows.set('env-a', 'u1')
  const repo = new GeminiOwnersRepo(db)
  let now = 1_000
  repo._now = () => now
  for (let i = 0; i < 50; i++) {
    assert.equal(repo.getOwner('env-a'), 'u1')
    assert.equal(repo.getOwner('env-b'), null)
  }
  assert.equal(db.calls.list, 1)
  assert.equal(db.calls.get, 0)
  // Another controller's write shows up once the snapshot is a second old.
  db.rows.set('env-b', 'u2')
  now += 999
  assert.equal(repo.getOwner('env-b'), null)
  now += 1
  assert.equal(repo.getOwner('env-b'), 'u2')
  assert.equal(db.calls.list, 2)
  // A clock step backwards reloads instead of trusting the snapshot forever.
  now -= 10_000
  repo.getOwner('env-a')
  assert.equal(db.calls.list, 3)
})

test('own writes are visible immediately', () => {
  const db = fakeDb()
  const repo = new GeminiOwnersRepo(db)
  repo._now = () => 5_000
  assert.equal(repo.getOwner('env-a'), null)
  repo.setOwner('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), 'u1')
  repo.setOwner('env-a', 'u2')
  assert.equal(repo.getOwner('env-a'), 'u2')
  repo.setOwner('env-a', '')
  assert.equal(repo.getOwner('env-a'), null)
  repo.setOwner('env-a', 'u3')
  assert.equal(repo.getOwner('env-a'), 'u3')
  repo.remove('env-a')
  assert.equal(repo.getOwner('env-a'), null)
})

test('async writes drop the snapshot too', async () => {
  const db = fakeDb()
  const queries = []
  const pgPool = {
    async query(sql, params) {
      queries.push(sql)
      if (/^INSERT/.test(sql.trim())) {
        db.rows.set(params[0], params[1])
        return { rowCount: 1 }
      }
      if (/^DELETE/.test(sql.trim())) return { rowCount: db.rows.delete(params[0]) ? 1 : 0 }
      return { rows: [] }
    },
  }
  const repo = new GeminiOwnersRepo(db, { pgPool })
  repo._resolvePgPool = () => pgPool
  repo._now = () => 9_000
  assert.equal(repo.getOwner('env-a'), null)
  await repo.setOwnerAsync('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), 'u1')
  await repo.setOwnerAsync('env-a', '')
  assert.equal(repo.getOwner('env-a'), null)
  db.rows.set('env-a', 'u9')
  await repo.removeAsync('env-a')
  assert.equal(repo.getOwner('env-a'), null)
  assert.ok(queries.length >= 3)
})

test('a lookup that lands while an async write is in flight does not outlive the commit', async () => {
  const db = fakeDb()
  let release = null
  const pgPool = {
    async query(sql, params) {
      if (/^INSERT/.test(sql.trim())) {
        await new Promise((resolve) => {
          release = resolve
        })
        db.rows.set(params[0], params[1])
        return { rowCount: 1 }
      }
      if (/^DELETE/.test(sql.trim())) {
        await new Promise((resolve) => {
          release = resolve
        })
        return { rowCount: db.rows.delete(params[0]) ? 1 : 0 }
      }
      return { rows: [] }
    },
  }
  const repo = new GeminiOwnersRepo(db, { pgPool })
  repo._resolvePgPool = () => pgPool
  repo._now = () => 20_000

  const insert = repo.setOwnerAsync('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), null, 'before the commit the old owner is still served')
  release()
  await insert
  assert.equal(repo.getOwner('env-a'), 'u1', 'the snapshot loaded during the write must be dropped at commit')

  const removal = repo.removeAsync('env-a')
  assert.equal(repo.getOwner('env-a'), 'u1')
  release()
  await removal
  assert.equal(repo.getOwner('env-a'), null)

  db.rows.set('env-a', 'u2')
  const clear = repo.setOwnerAsync('env-a', '')
  assert.equal(repo.getOwner('env-a'), null, 'snapshot from before the write still applies until commit')
  repo._ownerSnapshotAt = 0
  assert.equal(repo.getOwner('env-a'), 'u2')
  release()
  await clear
  assert.equal(repo.getOwner('env-a'), null)
})

test('GET /api/panel/gemini batch-prefetches PG stores, reuses unchanged views, and preserves Rust live OAuth capacity', async () => {
  const envs = Array.from({ length: 55 }, (_, i) => ({
    id: `gemini-${String(i).padStart(24, '0')}`,
    name: `acct-${i}`,
    proxy_id: 'proxy-1',
    auth_state: 'authorized',
    auth_method: i === 0 ? 'api_key' : 'oauth',
    runtime_ready: true,
    max_concurrency: 20,
    active_slots: 0,
    models: ['gemini-2.5-pro'],
    models_discovered: true,
    account: { state: 'ok', email: `u${i}@example.com` },
    created_at: '2026-12-13T00:00:00Z',
    updated_at: '2026-12-13T00:00:00Z',
  }))
  const counts = {
    settingsGet: 0,
    proxySnap: 0,
    supplierMap: 0,
    supplierGet: 0,
    slotPrefetch: 0,
    slotSyncResolve: 0,
    lcPrefetch: 0,
    lcSyncGet: 0,
    liveFetch: 0,
  }
  const settingsData = new Map([
    ['gemini_slot_prefs', {}],
    ['gemini_config', { telemetry_enabled: true }],
  ])
  const settingsRepo = {
    get(key, fallback) {
      counts.settingsGet += 1
      return settingsData.has(key) ? structuredClone(settingsData.get(key)) : fallback
    },
    set(key, value) {
      settingsData.set(key, structuredClone(value))
    },
  }
  const slotPrefs = createGeminiSlotPrefs(settingsRepo)
  const proxyPool = {
    snapshot() {
      counts.proxySnap += 1
      return { proxies: [{ id: 'proxy-1', enabled: true, status: 'ok', owner_user_id: null }] }
    },
    getProxyByIdWithAuth() {
      return { id: 'proxy-1', url: 'socks5://203.0.113.10:1080' }
    },
  }
  const supplierTagStore = {
    mapFor() {
      counts.supplierMap += 1
      return new Map()
    },
    get() {
      counts.supplierGet += 1
      return null
    },
  }
  const slotRegistry = {
    async prefetchSlotIdentitiesAsync(items) {
      counts.slotPrefetch += 1
      const map = new Map()
      for (const item of items) {
        map.set(item.id, { slot_id: item.id, slot_code: 'g-01', slot_seq: 1 })
      }
      return map
    },
    resolveSlotIdentity() {
      counts.slotSyncResolve += 1
      return { slot_code: 'g-01', slot_seq: 1 }
    },
  }
  const lifecycleTracker = {
    async prefetchSlotLifecycleSummariesAsync(items) {
      counts.lcPrefetch += 1
      const map = new Map()
      for (const item of items) {
        map.set(item.id, { lifecycle_id: `lc-${item.id}`, requests: 1, total_cost: 0, total_tokens: 10 })
      }
      return map
    },
    getSlotLifecycleSummary() {
      counts.lcSyncGet += 1
      return { lifecycle_id: 'lc-sync', requests: 1, total_cost: 0, total_tokens: 10 }
    },
  }
  const liveNodes = [
    {
      node_key: `gemini_env:${envs[0].id}`,
      node_type: 'gemini_env',
      node_id: envs[0].id,
      schedulable: true,
      in_flight: 3,
      max_concurrency: 12,
      max_sessions: 20,
    },
    {
      node_key: `gemini_env:${envs[1].id}`,
      node_type: 'gemini_env',
      node_id: envs[1].id,
      schedulable: true,
      in_flight: 1,
      max_concurrency: 20,
      max_sessions: 20,
    },
  ]
  const schedulerRuntime = {
    async fetchLiveSnapshot() {
      counts.liveFetch += 1
      return { ok: true, nodes: liveNodes, pools: [] }
    },
    liveNodeState() {
      return null
    },
  }
  const geminiScheduler = {
    // Legacy Node counter stays 0 when Rust gateway serves requests.
    inflightOf: () => 0,
    environmentRestriction: () => ({ restriction: null, circuit: null, liveNode: null }),
  }

  let clock = 10_000
  const handler = createGeminiPanelHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
    },
    readBody: async (req) => req.body || {},
    proxyPool: () => proxyPool,
    geminiSlotPrefs: slotPrefs,
    geminiScheduler,
    supplierTagStore,
    slotRegistry,
    lifecycleTracker,
    requireComputerProfile: false,
    getSchedulerRuntime: () => schedulerRuntime,
    callHost: async (op, payload) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          payload_mode: 'crag_subscription',
          environments: envs.map((e) => ({ ...e })),
        }
      }
      if (op === 'create') {
        const created = {
          id: `gemini-${String(envs.length).padStart(24, '0')}`,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_state: 'authorized',
          auth_method: 'oauth',
          runtime_ready: true,
          max_concurrency: 20,
          active_slots: 0,
          models: ['gemini-2.5-pro'],
          models_discovered: true,
          account: { state: 'ok', email: `u${envs.length}@example.com` },
          created_at: '2026-12-13T00:01:00Z',
          updated_at: '2026-12-13T00:01:00Z',
        }
        envs.push(created)
        return created
      }
      throw new Error(`unexpected op ${op}`)
    },
    inventorySwrMs: 2_000,
    now: () => clock,
  })

  const runGet = async () => {
    const req = { method: 'GET', url: '/api/panel/gemini', headers: {} }
    const res = {
      headers: {},
      setHeader(k, v) {
        this.headers[k] = v
      },
    }
    await handler(req, res, '/api/panel/gemini')
    return res
  }

  const first = await runGet()
  assert.equal(first.statusCode, 200)
  assert.equal(first.body.data.environments.length, 55)
  // Batch PG prefetch ran once, zero per-env sync fallbacks, O(1) settings/proxy/supplier reads.
  assert.equal(counts.slotPrefetch, 1)
  assert.equal(counts.lcPrefetch, 1)
  assert.equal(counts.slotSyncResolve, 0)
  assert.equal(counts.lcSyncGet, 0)
  assert.equal(counts.supplierMap, 1)
  assert.equal(counts.supplierGet, 0)
  assert.equal(counts.proxySnap, 1)
  assert.ok(counts.settingsGet <= 2, `expected <=2 settings reads via snapshot, got ${counts.settingsGet}`)

  // Rust live in_flight overrides legacy Node inflight=0 and preserves OAuth account capacity.
  const apiKeyRow = first.body.data.environments[0]
  const oauthBusyRow = first.body.data.environments[1]
  const oauthIdleRow = first.body.data.environments[2]
  assert.equal(apiKeyRow.inflight, 3)
  assert.equal(apiKeyRow.effective_max_concurrency, 12)
  assert.equal(oauthBusyRow.inflight, 1)
  assert.equal(oauthBusyRow.effective_max_concurrency, 20)
  assert.equal(oauthBusyRow.restricted, false)
  assert.equal(oauthIdleRow.inflight, 0)
  assert.equal(oauthIdleRow.effective_max_concurrency, 20)

  // Adding 1 more account invalidates inventoryCache without rebuilding the 55 unchanged views.
  const createReq = {
    method: 'POST',
    url: '/api/panel/gemini/environments',
    headers: {},
    body: { name: 'acct-55', proxy_id: 'proxy-1' },
  }
  const createRes = {
    headers: {},
    setHeader(k, v) {
      this.headers[k] = v
    },
  }
  await handler(createReq, createRes, '/api/panel/gemini/environments')
  assert.equal(createRes.statusCode, 200)

  const second = await runGet()
  assert.equal(second.statusCode, 200)
  assert.equal(second.body.data.environments.length, 56)
  // The 55 untouched environment views are reused by reference (no full rebuild).
  assert.equal(second.body.data.environments[2], first.body.data.environments[2])
  assert.equal(second.body.data.environments[54], first.body.data.environments[54])

  // Reuse is keyed on the raw host row, not only on the overlay: when a fresh `list`
  // reports changed host-side fields for an environment whose overlay row is identical,
  // that environment must be reprojected instead of serving the stale cached view.
  envs[3].kernel_version = '0.6.24'
  envs[3].name = 'acct-3-renamed'
  const createReq2 = {
    method: 'POST',
    url: '/api/panel/gemini/environments',
    headers: {},
    body: { name: 'acct-56', proxy_id: 'proxy-1' },
  }
  const createRes2 = {
    headers: {},
    setHeader(k, v) {
      this.headers[k] = v
    },
  }
  await handler(createReq2, createRes2, '/api/panel/gemini/environments')
  assert.equal(createRes2.statusCode, 200)

  const third = await runGet()
  assert.equal(third.statusCode, 200)
  assert.equal(third.body.data.environments.length, 57)
  const changedRow = third.body.data.environments[3]
  assert.notEqual(changedRow, second.body.data.environments[3])
  assert.equal(changedRow.kernel_version, '0.6.24')
  assert.equal(changedRow.name, 'acct-3-renamed')
  // Environments whose raw row and overlay are both unchanged still reuse their view.
  assert.equal(third.body.data.environments[4], second.body.data.environments[4])
})

test('GET /api/panel/gemini refreshes model_cooldowns cooldown_left_ms on cached hits', async () => {
  let clock = 1_760_000_000_000
  const until = clock + 60_000
  const slotPrefs = createGeminiSlotPrefs({ settingsRepo: { get: () => null, set: () => {} }, now: () => clock })
  const schedulerRuntime = {
    async fetchLiveSnapshot() {
      return {
        ok: true,
        nodes: [
          {
            node_key: 'gemini_env:env-cool',
            node_type: 'gemini_env',
            node_id: 'env-cool',
            main_pool: 'google',
            in_cooldown: true,
            cooldown_until_ms: until,
            cooldown_left_ms: Math.max(0, until - clock),
            model_cooldowns: [
              {
                model_scope: 'gemini-2.5-pro',
                reason: 'rate_limited',
                cooldown_until_ms: until,
                cooldown_left_ms: Math.max(0, until - clock),
              },
            ],
          },
        ],
        pools: [],
      }
    },
    liveNodeState() {
      return null
    },
  }
  const handler = createGeminiPanelHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
    },
    readBody: async (req) => req.body || {},
    geminiSlotPrefs: slotPrefs,
    geminiScheduler: {
      inflightOf: () => 0,
      environmentRestriction: () => ({ restriction: null, circuit: null, liveNode: null }),
    },
    requireComputerProfile: false,
    getSchedulerRuntime: () => schedulerRuntime,
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-cool',
              name: 'cool-0',
              proxy_id: 'proxy-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              runtime_ready: true,
              models: ['gemini-2.5-pro'],
              account: { state: 'ok', email: 'cool@example.com' },
            },
          ],
        }
      }
      throw new Error(`unexpected op ${op}`)
    },
    inventorySwrMs: 10_000,
    now: () => clock,
  })

  const runGet = async () => {
    const req = { method: 'GET', url: '/api/panel/gemini', headers: {} }
    const res = {
      headers: {},
      setHeader(k, v) {
        this.headers[k] = v
      },
    }
    await handler(req, res, '/api/panel/gemini')
    return res
  }

  const first = await runGet()
  assert.equal(first.statusCode, 200)
  assert.equal(first.body.data.environments[0].model_cooldowns[0].cooldown_left_ms, 60_000)

  clock += 5_000
  const second = await runGet()
  assert.equal(second.statusCode, 200)
  assert.equal(second.headers['X-Snapshot-Cache'], 'hit')
  assert.equal(second.body.data.environments[0].model_cooldowns[0].cooldown_left_ms, 55_000)
  assert.notEqual(second.headers.ETag, first.headers.ETag)
})

test('PoolScheduler.seatSnapshot emits live gemini_seats from Rust scheduler liveSnapshot', () => {
  const scheduler = new PoolScheduler({ config: { queue_max: 50 } })
  const snap = scheduler.seatSnapshot({
    global_queue_depth: 0,
    queue_max: 50,
    pools: [],
    nodes: [
      {
        node_key: 'gemini_env:gemini-001',
        node_type: 'gemini_env',
        node_id: 'gemini-001',
        main_pool: 'google',
        in_flight: 1,
        max_concurrency: 1,
        availability_state: 'available',
        restricted: true,
        restrict_reasons: ['seats_full'],
      },
    ],
  })
  assert.deepEqual(snap.gemini_seats['gemini-001'], {
    seats_used: 1,
    seats_max: 1,
    queue_depth: 0,
    inflight: 1,
    sessions: [],
    schedule_rank: null,
    schedule_rank_reason: null,
    main_pool: 'google',
    availability_state: 'available',
    restricted: true,
    restrict_reasons: ['concurrency_full'],
  })
})
