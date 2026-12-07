import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { unitCircuit } from '../../src/lib/pool/unit-circuit.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { DEFAULT_GEMINI_ROUTING } from '../../src/lib/gemini/routing-config.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { mergeStickyConfig } from '../../src/lib/pool/sticky-router.mjs'
import { SchedulerRuntime, VIRTUAL_POOL_IDS } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

test('default Gemini circuit_failure_threshold is 0 and saving gemini.pool.circuit_* forwards to host without configuring JS unitCircuit', async (t) => {
  assert.equal(DEFAULT_GEMINI_ROUTING.pool.circuit_failure_threshold, 0)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-circuit-config-'))
  const policies = []
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: path.join(root, 'routing.json'),
    stickyRouter: { reloadConfig() {} },
    accountQuota: {
      reloadConfig() {},
      applyTierConcurrency: () => ({}),
      applyTierRpm: () => ({}),
      repo: { list: () => [] },
    },
    routingConfig: { pool: { circuit_failure_threshold: 3, circuit_open_ms: 30_000 } },
    callGeminiHost: async (action, body) => {
      policies.push({ action, pool: body.policy.pool })
      return { shards_updated: 1, shards_total: 1 }
    },
  })
  const saved = { ...unitCircuit }
  const env = 'gemini:env-config'
  t.after(() => {
    unitCircuit.failureThreshold = saved.failureThreshold
    unitCircuit.openMs = saved.openMs
    unitCircuit.reset(env)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const t0 = Date.now()

  await runtime.persistRoutingPatch({ pool: { circuit_failure_threshold: 3, circuit_open_ms: 30_000 } })
  await runtime.persistRoutingPatch({ gemini: { pool: { circuit_failure_threshold: 1, circuit_open_ms: 5_000 } } })
  assert.deepEqual(
    policies.map((p) => [p.action, p.pool.circuit_failure_threshold, p.pool.circuit_open_ms]),
    [['apply-policy', 1, 5_000]],
  )
  // Gemini no longer registers a per-prefix JS unitCircuit scope; Rust cooldown owns Gemini health.
  assert.equal(unitCircuit.view(env, t0).threshold, 3)
  unitCircuit.recordFailure(env, t0)
  assert.equal(unitCircuit.inspect(env, t0).ok, true)

  // Retired Claude pool.circuit_* fields are stripped on save and never reconfigure JS unitCircuit.
  const patchRes = await runtime.persistRoutingPatch({ pool: { circuit_failure_threshold: 1 } })
  assert.equal('circuit_failure_threshold' in (patchRes.routing?.pool || {}), false)
  assert.equal(unitCircuit.view(env, t0).threshold, 3)
  unitCircuit.recordFailure(env, t0)
  assert.equal(unitCircuit.inspect(env, t0).ok, true)
})

function makePoolRequest(method, urlPath, body = null) {
  const chunks = body == null ? [] : [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))]
  const req = Readable.from(chunks)
  req.method = method
  req.url = urlPath
  req.headers = { 'content-type': 'application/json' }
  return req
}

test('POST /api/panel/pools inherits global routing.sticky defaults when omitted and preserves explicit overrides (#2793)', async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_pool_sticky' })
  try {
    const apiKeyStore = new ApiKeyStore({ db: tdb.db })
    let routing = {
      sticky: {
        enabled: false,
        machine_enabled: true,
        machine_ttl_seconds: 172_800,
        session_ttl_seconds: 7_200,
        ttl_seconds: 86_400,
      },
    }
    const handler = createSchedulerPoolsHandler({
      getDb: () => tdb.db,
      getRouting: () => routing,
      getVms: () => [],
      apiKeyStore,
      apiEndpointStore: { listRaw: () => [], list: () => [], get: () => null },
      geminiScheduler: { listEnvironments: () => [] },
      json: (_res, status, payload) => ({ status, body: payload }),
      readBody,
    })
    const callPool = async (method, urlPath, body = null) => {
      const req = makePoolRequest(method, urlPath, body)
      const u = new URL(`http://localhost${urlPath}`)
      return handler(req, {}, u.pathname, u)
    }

    const inherited = await callPool('POST', '/api/panel/pools', {
      name: 'Inherited Global Sticky',
      provider_scope: 'anthropic',
    })
    assert.equal(inherited.status, 201)
    const p1 = inherited.body.data.pool
    assert.equal(p1.machine_sticky_enabled, true)
    assert.equal(p1.machine_ttl_seconds, 172_800)
    assert.equal(p1.session_sticky_enabled, false)
    assert.equal(p1.session_ttl_seconds, 7_200)

    routing = {
      sticky: {
        enabled: true,
        machine_ttl_seconds: 86_400,
        session_ttl_seconds: 3_600,
      },
    }
    const patched = await callPool('PATCH', `/api/panel/pools/${p1.id}`, {
      description: 'keep persisted sticky settings',
    })
    assert.equal(patched.status, 200)
    assert.equal(patched.body.data.pool.machine_sticky_enabled, true)
    assert.equal(patched.body.data.pool.machine_ttl_seconds, 172_800)
    assert.equal(patched.body.data.pool.session_sticky_enabled, false)
    assert.equal(patched.body.data.pool.session_ttl_seconds, 7_200)

    const explicit = await callPool('POST', '/api/panel/pools', {
      name: 'Explicit Pool Sticky',
      provider_scope: 'anthropic',
      machine_sticky_enabled: false,
      machine_ttl_seconds: 259_200,
      session_sticky_enabled: true,
      session_ttl_seconds: 14_400,
    })
    assert.equal(explicit.status, 201)
    assert.equal(explicit.body.data.pool.machine_sticky_enabled, false)
    assert.equal(explicit.body.data.pool.machine_ttl_seconds, 259_200)
    assert.equal(explicit.body.data.pool.session_sticky_enabled, true)
    assert.equal(explicit.body.data.pool.session_ttl_seconds, 14_400)
  } finally {
    await tdb.close()
  }
})

test('virtual pools, sticky-router, and persistRoutingPatch honor sticky.session_ttl_seconds alongside ttl_seconds', async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_virt_sticky' })
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-sticky-sync-'))
  try {
    const routingFile = path.join(dir, 'routing.json')
    const routingConfig = {
      sticky: {
        enabled: true,
        ttl_seconds: 86_400,
        machine_ttl_seconds: 172_800,
      },
    }
    fs.writeFileSync(routingFile, JSON.stringify(routingConfig, null, 2))
    const mgr = createRoutingRuntime({
      cfg: { paths: { project: dir } },
      routingConfigPath: routingFile,
      routingConfig,
      stickyRouter: { reloadConfig() {} },
      accountQuota: {
        setMaxConcurrency() {},
        setMaxRpm() {},
        reloadConfig() {},
        applyTierConcurrency() {},
        applyTierRpm() {},
        repo: { get: () => null },
      },
      requestLog: { setConfig() {} },
    })

    await mgr.persistRoutingPatch({ sticky: { session_ttl_seconds: 1_800 } })
    assert.equal(routingConfig.sticky.session_ttl_seconds, 1_800)
    assert.equal(routingConfig.sticky.ttl_seconds, 1_800)
    assert.equal(mergeStickyConfig({ sticky: { session_ttl_seconds: 1_800, ttl_seconds: 86_400 } }).ttl_seconds, 1_800)

    const rt = new SchedulerRuntime({
      getDb: () => tdb.db,
      getRoutingConfig: () => ({
        sticky: {
          enabled: true,
          session_ttl_seconds: 1_800,
          ttl_seconds: 86_400,
          machine_ttl_seconds: 172_800,
        },
      }),
      getVms: () => [],
    })
    const snap = rt.buildConfigSnapshot()
    const virtClaude = snap.pools.find((p) => p.id === VIRTUAL_POOL_IDS.claude)
    assert.ok(virtClaude)
    assert.equal(virtClaude.session_ttl_seconds, 1_800)
    assert.equal(virtClaude.machine_ttl_seconds, 172_800)

    await mgr.persistRoutingPatch({ sticky: { ttl_seconds: 3_600 } })
    assert.equal(routingConfig.sticky.ttl_seconds, 3_600)
    assert.equal(routingConfig.sticky.session_ttl_seconds, 3_600)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
    await tdb.close()
  }
})
