import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openDatabase, closeDatabase } from '../../src/lib/db/database.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { AFO_BACKEND_MODE_KEY, AfoBackendModeStore } from '../../src/lib/afo/backend-mode.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { powerOnSlot } from '../../src/lib/vm/slot-recovery.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'

function fixture(t, { fallback }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-owned-proxy-'))
  const db = openDatabase({ dbPath: ':memory:' })
  new SettingsRepo(db).set(AFO_BACKEND_MODE_KEY, { allow_platform_proxy_fallback: fallback })
  const pool = new ProxyPool({ db, geoLookup: async () => ({ ok: false, error: 'offline' }) })
  pool.updateConfig({ enabled: false })
  t.after(() => {
    pool.stopScheduler()
    closeDatabase()
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const start = (id, owner) => {
    fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify({ id, owner_user_id: owner, proxy: null }))
    return powerOnSlot({
      projectRoot: root,
      id,
      proxyPool: pool,
      fillTimezone: async () => null,
      ops: { startSlotReady: async () => ({ ok: true }) },
    })
  }
  return { root, pool, start }
}

test('starting an owned slot without an exit never takes a platform proxy', async (t) => {
  const { pool, start } = fixture(t, { fallback: false })
  pool.importLines('192.0.2.1:1080')

  const refused = await start('vm-owned', 'supplier-1')
  assert.equal(refused.status, 409)
  assert.equal(refused.code, 'proxy_required')
  assert.equal(pool.getProxyForVm('vm-owned'), null)

  const own = pool.importLines('192.0.2.2:1080', { ownerUserId: 'supplier-1' }).items[0].id
  assert.equal((await start('vm-owned', 'supplier-1')).ok, true)
  assert.equal(pool.getProxyForVm('vm-owned').id, own)
})

test('platform slots and an enabled fallback still draw from the platform pool', async (t) => {
  const { pool, start } = fixture(t, { fallback: true })
  const platform = pool.importLines('192.0.2.1:1080').items[0].id
  assert.equal((await start('vm-platform', null)).ok, true)
  assert.equal((await start('vm-owned', 'supplier-1')).ok, true)
  assert.equal(pool.getProxyForVm('vm-platform').id, platform)
  assert.equal(pool.getProxyForVm('vm-owned').id, platform)
})

test('resetting an owned slot without an exit never takes a platform proxy', async (t) => {
  const { root, pool } = fixture(t, { fallback: false })
  pool.importLines('192.0.2.1:1080')
  const id = 'vm-owned'
  fs.writeFileSync(
    path.join(root, 'vms', `${id}.json`),
    JSON.stringify({ id, name: id, owner_user_id: 'supplier-1', proxy: null }),
  )
  let response
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root } },
    proxyPool: pool,
    cragSubscription: { teardown: async () => ({ ok: true, action: 'removed' }) },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response = { status, body }
      return true
    },
    readBody: async () => ({ mode: 'keep' }),
  })
  await handlePanel({ method: 'POST' }, {}, new URL(`http://localhost/api/panel/vms/${id}/reset`))
  assert.equal(response.status, 409, JSON.stringify(response.body))
  assert.equal(response.body.error.code, 'proxy_required')
  assert.equal(pool.getProxyForVm(id), null)
})

test('start and recover follow the fallback policy configured on the panel handler', async (t) => {
  // The process-wide setting allows the fallback; the handler's own store does not.
  const { root, pool } = fixture(t, { fallback: true })
  pool.importLines('192.0.2.1:1080')
  const id = 'vm-owned'
  fs.writeFileSync(
    path.join(root, 'vms', `${id}.json`),
    JSON.stringify({ id, name: id, owner_user_id: 'supplier-1', proxy: null }),
  )
  let response
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root } },
    proxyPool: pool,
    afoBackendModeStore: new AfoBackendModeStore({
      settings: { get: () => ({ allow_platform_proxy_fallback: false }), set() {} },
      env: {},
    }),
    kernelRecoveryOps: {
      stopSlot: async () => ({ ok: true }),
      diagnose: async () => ({ ok: true, checks: [] }),
      settleMs: 0,
    },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response = { status, body }
      return true
    },
    readBody: async () => ({}),
  })

  await handlePanel({ method: 'POST' }, {}, new URL(`http://localhost/api/panel/vms/${id}/start`))
  assert.equal(response.status, 409, JSON.stringify(response.body))
  assert.equal(response.body.error.code, 'proxy_required')

  await handlePanel({ method: 'POST' }, {}, new URL(`http://localhost/api/panel/vms/${id}/recover`))
  const report = response.body.data
  assert.equal(report.steps.find((s) => s.id === 'start')?.code, 'proxy_required', JSON.stringify(response.body))
  assert.equal(pool.getProxyForVm(id), null)
})
