import assert from 'node:assert/strict'
import test from 'node:test'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'

function fixture({ failHost = () => false, authMethod = 'api_key', clearRestriction, logger } = {}) {
  const id = 'gemini-old'
  const owners = new Map([[id, 'tenant-a']])
  const prefs = createGeminiSlotPrefs()
  prefs.patch(id, { schedulable: false, display_name: 'original', schedule_level: 7 })
  prefs.markUnschedulable(id, 'reauth_required')
  const tags = new SupplierTagStore()
  tags.set('gemini', id, { supplier_id: 'supplier-a' })
  const original = {
    id,
    name: 'old',
    proxy_id: 'proxy-platform',
    max_concurrency: 1,
    auth_method: authMethod,
    auth_state: 'authorized',
    models: ['gemini-3-pro'],
    models_discovered: true,
  }
  const envs = new Map([[id, original]])
  const calls = []
  const clearedRestrictions = []
  const releasedSeats = []
  const ensuredSeats = []
  const panel = createGeminiPanelHandler({
    json: (_, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool: () => ({
      snapshot: () => ({
        proxies: ['proxy-platform', 'proxy-next'].map((id) => ({
          id,
          enabled: true,
          status: 'ok',
          owner_user_id: null,
        })),
      }),
      getProxyByIdWithAuth: () => ({ url: 'socks5h://192.0.2.1:1080' }),
    }),
    geminiSlotPrefs: prefs,
    supplierTagStore: tags,
    geminiOwnersRepo: {
      getOwner: (id) => owners.get(id),
      setOwner: (id, owner) => owners.set(id, owner),
      remove: (id) => owners.delete(id),
    },
    logger,
    geminiScheduler: { clearRestriction: clearRestriction ?? ((id) => clearedRestrictions.push(id)), invalidateCatalogCache() {} },
    cragSubscription: {
      releaseEnvironment: async (id) => releasedSeats.push(id),
      ensureEnvironmentSeat: async (id) => {
        ensuredSeats.push(id)
        return { bound: false }
      },
    },
    callHost: async (op, payload) => {
      calls.push({ op, ...payload })
      if (await failHost(op, payload, envs))
        throw Object.assign(new Error('host disconnected'), { status: 503, code: 'gemini_host_unavailable' })
      if (op === 'get') return envs.get(payload.id)
      if (op === 'enable') return { environment: envs.get(payload.id) }
      if (op === 'create') {
        const created = { ...original, ...payload, id: 'gemini-new' }
        envs.set(created.id, created)
        return created
      }
      if (op === 'delete') {
        envs.delete(payload.id)
        return {}
      }
      if (op === 'proxy-bind' || op === 'concurrency-set') {
        const changed = { ...envs.get(payload.id), ...payload }
        envs.set(payload.id, changed)
        return changed
      }
      throw new Error(op)
    },
  })
  return {
    id,
    owners,
    prefs,
    tags,
    envs,
    calls,
    clearedRestrictions,
    releasedSeats,
    ensuredSeats,
    request: (body, action = '', method = 'PATCH') =>
      panel({ method, body }, { setHeader() {} }, `/api/panel/gemini/environments/${id}${action}`),
  }
}

test('Gemini enable reports scheduler failure and preserves local restrictions', async () => {
  for (const clearRestriction of [() => ({ cleared: false }), async () => { throw new Error('unavailable') }]) {
    const warnings = []
    const f = fixture({ clearRestriction, logger: { warn: (event) => warnings.push(event) } })
    const result = await f.request({}, '/enable', 'POST')
    assert.equal(result.status, 503)
    assert.equal(result.body.error.code, 'gemini_unrest_failed')
    assert.equal(f.prefs.get(f.id).unschedulable.reason, 'reauth_required')
    assert.deepEqual(warnings, [{ envId: f.id, reason: 'unrest_failed' }])
  }
})

for (const [label, body, action] of [
  ['invalid proxy', { proxy_id: 'bad proxy' }, ''],
  ['invalid supplier', { supplier: [] }, ''],
  ['invalid supplier action', { supplier: [] }, '/supplier'],
  ['invalid owner supplier action', { owner_user_id: '   ' }, '/supplier'],
]) {
  test(`rejected ${label} preserves owner and account metadata`, async () => {
    const f = fixture()
    const before = f.prefs.get(f.id)
    const result = await f.request({ owner_user_id: 'tenant-b', name: 'changed', schedulable: true, ...body }, action)
    assert.equal(result.status, 400)
    assert.equal(f.owners.get(f.id), 'tenant-a')
    assert.deepEqual(f.prefs.get(f.id), before)
    assert.equal(f.tags.get('gemini', f.id).supplier_id, 'supplier-a')
    assert.equal(
      f.calls.some((c) => c.op !== 'get'),
      false,
    )
  })
}

for (const failingOp of ['get', 'proxy-bind', 'concurrency-set']) {
  test(`PATCH ${failingOp} failure preserves owner and account metadata`, async () => {
    const f = fixture({ failHost: (op) => op === failingOp })
    const before = f.prefs.get(f.id)
    const result = await f.request({
      owner_user_id: 'tenant-b',
      name: 'changed',
      supplier_id: 'supplier-b',
      proxy_id: 'proxy-next',
      max_concurrency: 2,
    })
    assert.equal(result.status, 503)
    assert.equal(f.owners.get(f.id), 'tenant-a')
    assert.deepEqual(f.prefs.get(f.id), before)
    assert.equal(f.tags.get('gemini', f.id).supplier_id, 'supplier-a')
  })
}

test('successful PATCH commits host changes and validated metadata', async () => {
  const f = fixture()
  const result = await f.request({
    owner_user_id: 'tenant-b',
    name: 'changed',
    supplier_id: 'supplier-b',
    proxy_id: 'proxy-next',
    max_concurrency: 2,
    schedulable: true,
  })
  assert.equal(result.status, 200)
  assert.equal(f.owners.get(f.id), 'tenant-b')
  assert.equal(f.prefs.get(f.id).display_name, 'changed')
  assert.equal(f.prefs.get(f.id).schedulable, true)
  assert.equal(f.prefs.get(f.id).unschedulable, null)
  assert.equal(f.tags.get('gemini', f.id).supplier_id, 'supplier-b')
  assert.equal(f.envs.get(f.id).proxy_id, 'proxy-next')
  assert.equal(f.envs.get(f.id).max_concurrency, 2)
})

test('failed second host mutation rolls back the first before restoring scheduling', async () => {
  const f = fixture({ failHost: (op, payload) => op === 'concurrency-set' && payload.max_concurrency === 2 })
  f.prefs.patch(f.id, { schedulable: true })
  const before = f.prefs.get(f.id)
  const result = await f.request({ owner_user_id: 'tenant-b', proxy_id: 'proxy-next', max_concurrency: 2 })
  assert.equal(result.status, 503)
  assert.equal(f.envs.get(f.id).proxy_id, 'proxy-platform')
  assert.equal(f.envs.get(f.id).max_concurrency, 1)
  assert.equal(f.owners.get(f.id), 'tenant-a')
  assert.deepEqual(f.prefs.get(f.id), before)
})

test('uncertain host rollback leaves an enabled account off under its original owner', async () => {
  const f = fixture({
    failHost: (op, payload) =>
      op === 'concurrency-set' || (op === 'proxy-bind' && payload.proxy_id === 'proxy-platform'),
  })
  f.prefs.patch(f.id, { schedulable: true })
  const result = await f.request({ owner_user_id: 'tenant-b', proxy_id: 'proxy-next', max_concurrency: 2 })
  assert.equal(result.status, 503)
  assert.equal(f.envs.get(f.id).proxy_id, 'proxy-next')
  assert.equal(f.owners.get(f.id), 'tenant-a')
  assert.equal(f.prefs.get(f.id).schedulable, false)
})

test('successful supplier action commits attribution and ownership together', async () => {
  const f = fixture()
  const result = await f.request({ owner_user_id: 'tenant-b', supplier_id: 'supplier-b' }, '/supplier')
  assert.equal(result.status, 200)
  assert.equal(f.owners.get(f.id), 'tenant-b')
  assert.equal(f.tags.get('gemini', f.id).supplier_id, 'supplier-b')
})

for (const [action, method, body] of [
  ['', 'PATCH', { schedulable: false }],
  ['/schedulable', 'POST', { schedulable: false }],
  ['/prefs', 'PATCH', { name: 'later edit', schedule_level: 9 }],
]) {
  test(`an in-flight host edit cannot overwrite a later ${action || 'PATCH'} update`, async () => {
    const started = Promise.withResolvers()
    const proceed = Promise.withResolvers()
    const f = fixture({
      failHost: async (op, payload) => {
        if (op === 'concurrency-set' && payload.max_concurrency === 2) {
          started.resolve()
          await proceed.promise
        }
        return false
      },
    })
    f.prefs.patch(f.id, { schedulable: true })
    const first = f.request({ max_concurrency: 2 })
    await started.promise
    const later = f.request(body, action, method)
    await new Promise((resolve) => setImmediate(resolve))
    proceed.resolve()
    assert.equal((await first).status, 200)
    assert.equal((await later).status, 200)
    if (action === '/prefs') {
      assert.equal(f.prefs.get(f.id).display_name, 'later edit')
      assert.equal(f.prefs.get(f.id).schedule_level, 9)
    } else {
      assert.equal(f.prefs.get(f.id).schedulable, false)
    }
  })
}

test('Gemini panel marks quota_gate_reached restricted only when all model quotas are exhausted, keeping partial quota environments unrestricted', async () => {
  const nowIso = new Date().toISOString()
  const resetIso = new Date(Date.now() + 180_000).toISOString()
  const panelHandler = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async () => ({}),
    callHost: async () => ({
      payload_state: 'installed',
      environments: [
        {
          id: 'env-partial',
          proxy_id: 'px-1',
          auth_state: 'authorized',
          auth_method: 'oauth',
          models_discovered: true,
          models: ['gemini-4-neon', 'gemini-3.8-flash'],
          account: {
            state: 'ok',
            checked_at: nowIso,
            quotas: [
              { model: 'gemini-4-neon', remaining_fraction: 0, reset_at: resetIso },
              { model: 'gemini-3.8-flash', remaining_fraction: 0.75, reset_at: resetIso },
            ],
          },
        },
        {
          id: 'env-exhausted',
          proxy_id: 'px-1',
          auth_state: 'authorized',
          auth_method: 'oauth',
          models_discovered: true,
          models: ['gemini-4-neon', 'gemini-3.8-flash'],
          account: {
            state: 'ok',
            checked_at: nowIso,
            quotas: [
              { model: 'gemini-4-neon', remaining_fraction: 0, reset_at: resetIso },
              { model: 'gemini-3.8-flash', remaining_fraction: 0, reset_at: resetIso },
            ],
          },
        },
      ],
    }),
  })

  const listed = await panelHandler({ method: 'GET', headers: {} }, { setHeader() {} }, '/api/panel/gemini')
  assert.equal(listed.status, 200)
  const partialEnv = listed.body.data.environments.find((e) => e.id === 'env-partial')
  const exhaustedEnv = listed.body.data.environments.find((e) => e.id === 'env-exhausted')

  assert.equal(partialEnv.quota_status.state, 'partial')
  assert.equal(partialEnv.availability_state, 'available')
  assert.equal(partialEnv.restricted, false)
  assert.deepEqual(partialEnv.restrict_reasons, [])

  assert.equal(exhaustedEnv.quota_status.state, 'exhausted')
  assert.equal(exhaustedEnv.availability_state, 'available')
  assert.equal(exhaustedEnv.restricted, true)
  assert.deepEqual(exhaustedEnv.restrict_reasons, ['quota_gate_reached'])
})
