import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'

// Regression: pool members built from on-disk vm records (no `getVms` injected)
// must resolve inherited Codex quota from routing.codex.quota. Before the fix,
// `loadVms()` called `listVms(project)` without routing, so `summarizeVm` fell
// back to OPENAI_QUOTA_DEFAULTS and every inheriting Codex member showed
// max_concurrency 2 regardless of the configured global policy.

import { useGlobalTestDatabase } from '../lib/pg-test-db.mjs'

useGlobalTestDatabase()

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

function makeHarness({ routing = {} } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pools-inherited-codex-'))
  const vmsDir = path.join(dir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  for (const vm of SAMPLE_VMS) {
    fs.writeFileSync(path.join(vmsDir, `${vm.id}.json`), JSON.stringify(vm, null, 2))
  }
  const apiKeyStore = new ApiKeyStore({ dataDir: dir })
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

test('pool members inherit max_concurrency from routing.codex.quota for on-disk Codex slots', async () => {
  const h = makeHarness({ routing: { codex: { quota: { max_concurrency: 4 } } } })
  try {
    const { pool, byNode } = await createOpenaiPoolAndReadMembers(h)

    const inherit = byNode.get('vm-codex-inherit')
    assert.ok(inherit, 'inheriting member present')
    assert.equal(inherit.max_concurrency, 4)

    const override = byNode.get('vm-codex-override')
    assert.ok(override, 'overriding member present')
    assert.equal(override.max_concurrency, 3)

    // Pool-level capacity is the sum over members.
    assert.equal(pool.max_concurrency, 7)
  } finally {
    fs.rmSync(h.dir, { recursive: true, force: true })
  }
})

test('pool members fall back to built-in Codex quota defaults when routing has no codex.quota', async () => {
  const h = makeHarness({ routing: {} })
  try {
    const { byNode } = await createOpenaiPoolAndReadMembers(h)
    assert.equal(byNode.get('vm-codex-inherit').max_concurrency, 2)
    assert.equal(byNode.get('vm-codex-override').max_concurrency, 3)
  } finally {
    fs.rmSync(h.dir, { recursive: true, force: true })
  }
})
