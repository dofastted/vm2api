import { test, beforeEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import { flushVmDbSyncAsync, initVmDbSync, reconcileVms, resetVmDbSyncState } from '../../src/lib/vm/vm-db-sync.mjs'
import { setVmWriteHook } from '../../src/lib/vm/vm-file.mjs'
import { getActiveVmId, setActiveVm } from '../../src/lib/vm/vm-registry.mjs'
import { reloadActiveVm } from '../../src/lib/core/config.mjs'
import { renameVmId } from '../../src/lib/vm/vm-rename.mjs'
import { handleAfoPanelRoute } from '../../src/lib/afo/integration-ext.mjs'

let project
let cfg
let response
let handle

beforeEach(async (context) => {
  const database = await openTestDatabase({ global: true })
  context.after(async () => {
    setVmWriteHook(null)
    try {
      await flushVmDbSyncAsync()
    } finally {
      resetVmDbSyncState()
      await database.close()
    }
  })
  project = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-deactivate-'))
  fs.mkdirSync(path.join(project, 'vms'))
  for (const id of ['vm-01', 'vm-02']) {
    fs.writeFileSync(
      path.join(project, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        status: 'running',
        schedulable: true,
        policy: { maxConcurrency: 2 },
      }),
    )
  }
  initVmDbSync(project, { watch: false })
  setActiveVm(project, 'vm-01')
  await flushVmDbSyncAsync()
  cfg = { paths: { project }, vm: { id: null } }
  reloadActiveVm(cfg)
  response = {}
  handle = createPanelHandler({
    cfg,
    requireAuth(req) {
      req.panelRole = req.role || 'admin'
      if (req.panelRole === 'admin') req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      Object.assign(response, { status, body })
      return true
    },
    accountQuota: { ensure() {} },
  })
})

async function post(route, role = 'admin') {
  await handle({ method: 'POST', role }, {}, new URL(`http://localhost${route}`))
  await flushVmDbSyncAsync()
  return response
}

for (const prefix of ['/api/panel', '/admin']) {
  test(`${prefix}: clear active pointer, runtime and DB without changing scheduling`, async () => {
    const file = path.join(project, 'vms', 'vm-01.json')
    const before = fs.readFileSync(file, 'utf8')
    assert.equal(cfg.vm.id, 'vm-01')
    assert.equal(new VmsRepo().getActiveVmId(), 'vm-01')
    assert.equal((await post(`${prefix}/vms/vm-01/deactivate`)).status, 200)
    assert.equal(getActiveVmId(project), null)
    assert.equal(cfg.vm.id, null)
    assert.equal(new VmsRepo().getActiveVmId(), null)
    assert.equal(fs.readFileSync(file, 'utf8'), before)
    reconcileVms(project)
    reloadActiveVm(cfg)
    assert.equal(getActiveVmId(project), null)
    assert.equal(cfg.vm.id, null)
    assert.equal((await post(`${prefix}/vms/vm-01/deactivate`)).status, 200)
    assert.equal((await post(`${prefix}/vms/vm-02/activate`)).status, 200)
    assert.equal(getActiveVmId(project), 'vm-02')
    assert.equal(cfg.vm.id, 'vm-02')
  })

  test(`${prefix}: stale deactivate request preserves another active VM`, async () => {
    assert.equal((await post(`${prefix}/vms/vm-02/deactivate`)).status, 200)
    assert.equal(getActiveVmId(project), 'vm-01')
    assert.equal(cfg.vm.id, 'vm-01')
    assert.equal(new VmsRepo().getActiveVmId(), 'vm-01')
  })

  test(`${prefix}: nonexistent VM returns 404`, async () => {
    assert.equal((await post(`${prefix}/vms/vm-missing/deactivate`)).status, 404)
    assert.equal(getActiveVmId(project), 'vm-01')
  })
}

for (const role of ['user', 'super']) {
  test(`panel: ${role} cannot change global active pointer`, async () => {
    assert.equal((await post('/api/panel/vms/vm-01/deactivate', role)).status, 403)
    assert.equal(getActiveVmId(project), 'vm-01')
  })
}

test('POST /api/panel/vms/:id/stop re-reads vm.json after await stopSlot so concurrent hot-path fields survive', async () => {
  const vmPath = path.join(project, 'vms', 'vm-01.json')
  let stopResponse = {}
  const stopHandle = createPanelHandler({
    cfg,
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      stopResponse = { status, body }
      return true
    },
    accountQuota: { ensure() {} },
    kernelPolicyOps: {
      stopSlot: async () => {
        // Simulate hot-path cooldown & credential refresh metadata written during stopSlot await
        const onDisk = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        onDisk.cooldown_until = '2099-01-01T00:00:00.000Z'
        onDisk.claude = { ...(onDisk.claude || {}), refreshed_at: '2026-12-01T12:00:00.000Z' }
        fs.writeFileSync(vmPath, JSON.stringify(onDisk))
        return { ok: true, mode: 'test-stop' }
      },
    },
  })
  await stopHandle({ method: 'POST', role: 'admin' }, {}, new URL('http://localhost/api/panel/vms/vm-01/stop'))
  assert.equal(stopResponse.status, 200)
  const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(saved.status, 'stopped')
  assert.equal(saved.cooldown_until, '2099-01-01T00:00:00.000Z', 'hot-path cooldown field must not be clobbered')
  assert.equal(
    saved.claude?.refreshed_at,
    '2026-12-01T12:00:00.000Z',
    'hot-path credential refresh metadata must not be clobbered',
  )
})

test('GET /api/panel/billing validates since/until and GET /api/panel/request-logs/:id/attempts uses belongsToOwner without getDebug', async () => {
  let getDebugCalls = 0
  let belongsCalls = 0
  let resState = {}
  const h = createPanelHandler({
    cfg,
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = req.role || 'admin'
      req.panelUser = req.role === 'user' ? 'alice' : 'admin'
      req.panelUserId = req.userId || 'u-1'
      if (req.panelRole === 'admin') req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      resState = { status, body }
      return true
    },
    accountQuota: { ensure() {} },
    requestLog: {
      getDebug() {
        getDebugCalls += 1
        throw new Error('attempts route must not call getDebug when repo.belongsToOwner exists')
      },
      repo: {
        belongsToOwner(reqId, owner) {
          belongsCalls += 1
          return reqId === 'req-owned' && owner === 'u-1'
        },
      },
    },
    attemptsRepo: {
      list(id) {
        return [{ request_id: id, attempt_no: 1 }]
      },
    },
  })

  // Invalid since/until must return 400 invalid_range
  await h(
    { method: 'GET', url: '/api/panel/billing?since=invalid', role: 'admin' },
    {},
    new URL('http://localhost/api/panel/billing?since=invalid'),
  )
  assert.equal(resState.status, 400)
  assert.equal(resState.body?.error?.code, 'invalid_range')

  await h(
    { method: 'GET', url: '/api/panel/billing?until=not-a-date', role: 'admin' },
    {},
    new URL('http://localhost/api/panel/billing?until=not-a-date'),
  )
  assert.equal(resState.status, 400)
  assert.equal(resState.body?.error?.code, 'invalid_range')

  // Tenant attempts route must use belongsToOwner without parsing full debug JSON
  await h(
    { method: 'GET', url: '/api/panel/request-logs/req-owned/attempts', role: 'user', userId: 'u-1' },
    {},
    new URL('http://localhost/api/panel/request-logs/req-owned/attempts'),
  )
  assert.equal(resState.status, 200)
  assert.equal(resState.body?.data?.attempts?.length, 1)

  await h(
    { method: 'GET', url: '/api/panel/request-logs/req-other/attempts', role: 'user', userId: 'u-1' },
    {},
    new URL('http://localhost/api/panel/request-logs/req-other/attempts'),
  )
  assert.equal(resState.status, 404)
  assert.equal(belongsCalls, 2)
  assert.equal(getDebugCalls, 0)
})

test('GET /api/panel/vms updates total to filteredItems.length when filtering by owner_user_id', async () => {
  fs.writeFileSync(
    path.join(project, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', name: 'vm-01', status: 'running', owner_user_id: 'u-owner-1' }),
  )
  fs.writeFileSync(
    path.join(project, 'vms', 'vm-02.json'),
    JSON.stringify({ id: 'vm-02', name: 'vm-02', status: 'running', owner_user_id: 'u-owner-2' }),
  )
  let resState = {}
  const h = createPanelHandler({
    cfg,
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      resState = { status, body }
      return true
    },
    accountQuota: { ensure() {}, snapshot: () => ({ accounts: [] }) },
    requestLog: {
      repo: { db: null },
      billingStatsAsync: async () => ({ accounts: [], totals: {} }),
    },
    proxyPool: { list: () => [] },
  })
  await h(
    { method: 'GET', url: '/api/panel/vms?owner_user_id=u-owner-1&refresh=1', headers: {} },
    { setHeader() {}, getHeader() {} },
    new URL('http://localhost/api/panel/vms?owner_user_id=u-owner-1&refresh=1'),
  )
  assert.equal(resState.status, 200)
  assert.equal(resState.body?.data?.items?.length, 1)
  assert.equal(resState.body?.data?.total, 1, 'filtered VM list must update total to filteredItems.length')
  assert.equal(resState.body?.data?.items?.[0]?.id, 'vm-01')
})

test('POST /api/panel/vms/:id/stop persists stopped runtime so renaming the stopped slot succeeds', async () => {
  const vmPath = path.join(project, 'vms', 'vm-01.json')
  const initial = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  initial.runtime = {
    type: 'docker',
    container: 'kin-01',
    stopped: false,
    pid: 4242,
    ip: '10.0.0.10',
    worker: 'rust',
  }
  fs.writeFileSync(vmPath, JSON.stringify(initial))

  let stopResponse = {}
  const stopHandle = createPanelHandler({
    cfg,
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      stopResponse = { status, body }
      return true
    },
    accountQuota: { ensure() {} },
    kernelPolicyOps: {
      stopSlot: async (vm) => {
        // Simulate hot-path cooldown write during stopSlot await, plus stopVmRuntime mutating in-memory vm.runtime
        const onDisk = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        onDisk.cooldown_until = '2099-01-01T00:00:00.000Z'
        fs.writeFileSync(vmPath, JSON.stringify(onDisk))
        vm.runtime = { ...vm.runtime, stopped: true, pid: null }
        return { ok: true, action: 'stopped', runtime: vm.runtime }
      },
    },
  })

  await stopHandle({ method: 'POST', role: 'admin' }, {}, new URL('http://localhost/api/panel/vms/vm-01/stop'))
  assert.equal(stopResponse.status, 200)
  const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(saved.status, 'stopped')
  assert.equal(saved.cooldown_until, '2099-01-01T00:00:00.000Z')
  assert.equal(saved.runtime?.stopped, true)
  assert.equal(saved.runtime?.pid, null)
  assert.equal(saved.runtime?.ip, null)
  assert.equal(saved.runtime?.container, 'kin-01')

  const renamed = renameVmId(project, 'vm-01', 'vm-99')
  assert.equal(renamed.ok, true, `stopped slot must be renamable, got: ${JSON.stringify(renamed)}`)
  assert.equal(renamed.id, 'vm-99')
})

test('POST /api/panel/vms/:id/stop clears stale runtime.stopped=false even when stopSlot omits halt.runtime', async () => {
  const vmPath = path.join(project, 'vms', 'vm-02.json')
  const initial = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  initial.runtime = { type: 'docker', container: 'kin-02', stopped: false, pid: 9999, ip: '10.0.0.11' }
  fs.writeFileSync(vmPath, JSON.stringify(initial))

  let stopResponse = {}
  const stopHandle = createPanelHandler({
    cfg,
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.apiKeyKind = 'master'
      return true
    },
    json(_res, status, body) {
      stopResponse = { status, body }
      return true
    },
    accountQuota: { ensure() {} },
    kernelPolicyOps: {
      stopSlot: async () => ({ ok: true, action: 'stopped' }),
    },
  })

  await stopHandle({ method: 'POST', role: 'admin' }, {}, new URL('http://localhost/api/panel/vms/vm-02/stop'))
  assert.equal(stopResponse.status, 200)
  const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(saved.status, 'stopped')
  assert.equal(saved.runtime?.stopped, true)
  assert.equal(saved.runtime?.pid, null)
  assert.equal(saved.runtime?.ip, null)
})

test('AFO POST /api/panel/vms/:id/restart persists runtime.stopped=true after stop even when power-on fails', async () => {
  const vmPath = path.join(project, 'vms', 'vm-02.json')
  const initial = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  initial.runtime = { type: 'docker', container: 'kin-02', stopped: false, pid: 7777, ip: '10.0.0.12' }
  fs.writeFileSync(vmPath, JSON.stringify(initial))

  let seenStoppedRuntimeBeforePowerOn = null
  let afoResponse = {}
  const handled = await handleAfoPanelRoute(
    { method: 'POST', apiKeyKind: 'master' },
    {},
    '/api/panel/vms/vm-02/restart',
    {
      backendModeStore: { getConfig: () => ({ auto_bind_crag_subscription: false }) },
      supplierTagStore: { get: () => null },
      cfg,
      routingConfig: {},
      proxyPool: null,
      panelUsers: null,
      fillTimezoneFromExit: null,
      kernelWatchdog: null,
      listGeminiEnvs: null,
      panel: {},
      json(_res, status, body) {
        afoResponse = { status, body }
        return true
      },
      readBody: async () => ({}),
      stopSlotImpl: async () => ({ ok: true, action: 'stopped' }),
      powerOnSlotImpl: async () => {
        const mid = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        seenStoppedRuntimeBeforePowerOn = { status: mid.status, runtime: mid.runtime }
        return { ok: false, status: 500, code: 'runtime_start_failed', error: 'boot failed' }
      },
    },
  )

  assert.equal(handled, true)
  assert.equal(afoResponse.status, 500)
  assert.equal(seenStoppedRuntimeBeforePowerOn?.status, 'stopped')
  assert.equal(seenStoppedRuntimeBeforePowerOn?.runtime?.stopped, true)
  assert.equal(seenStoppedRuntimeBeforePowerOn?.runtime?.pid, null)
  assert.equal(seenStoppedRuntimeBeforePowerOn?.runtime?.ip, null)

  const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(saved.status, 'stopped')
  assert.equal(saved.runtime?.stopped, true)
  assert.equal(saved.runtime?.pid, null)
  assert.equal(saved.runtime?.ip, null)

  // Stopped slot left behind by failed AFO restart must be renamable without fallback
  const renamed = renameVmId(project, 'vm-02', 'vm-22')
  assert.equal(renamed.ok, true, `expected failed-restart stopped slot to rename, got: ${JSON.stringify(renamed)}`)
  assert.equal(renamed.id, 'vm-22')
})
