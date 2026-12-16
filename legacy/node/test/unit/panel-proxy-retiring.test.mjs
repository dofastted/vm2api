import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { getVm } from '../../src/lib/vm/vm-registry.mjs'
import { invalidateReadCache } from '../../src/lib/vm/vm-file.mjs'

const HOLD = { reason: 'maintenance', detail: { tag: 'retire:r1' }, at: '2026-12-09T00:00:00Z' }

function setup(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-proxy-retiring-'))
  const savedMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  t.after(() => {
    if (savedMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = savedMock
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'cf-r.json'),
    JSON.stringify({
      id: 'cf-r',
      status: 'running',
      claude: { email: 'r@x.z' },
      proxy: { id: 'px-1' },
      schedule_hold: HOLD,
      lifecycle: { state: 'retiring', since: HOLD.at, retire: { run_id: 'r1', step: 'drain', done: ['lock'] } },
    }),
  )
  invalidateReadCache()
  const calls = []
  const response = {}
  let body = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, vm: { id: null } },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
    proxyPool: {
      unbindVm() {},
      bind: (...a) => calls.push(['bind', ...a]) && { ok: true, proxy: { id: 'px-1' } },
      importLines: (...a) => calls.push(['import', ...a]) && { ok: true, items: [{ id: 'px-2' }] },
      update: () => ({ ok: true, connection_changed: true, proxy: { id: 'px-1', bound_vm_ids: ['cf-r'] } }),
      getProxyByIdWithAuth: () => ({ id: 'px-1', url: 'socks5://new' }),
      getProxyForVm: () => ({ id: 'px-1' }),
    },
  })
  const call = async (method, url, b = {}) => {
    body = b
    delete response.status
    await handlePanel({ method }, {}, new URL(`http://localhost${url}`))
    return response
  }
  return { root, call, calls }
}

test('proxy bind, import-and-bind and edit never touch a retiring slot or lift its retire hold', async (t) => {
  const { root, call, calls } = setup(t)

  const bind = await call('POST', '/api/panel/proxies/px-1/bind', { vm_id: 'cf-r' })
  assert.equal(bind.status, 409)
  assert.equal(bind.body.error.code, 'slot_retiring')

  const imported = await call('POST', '/api/panel/proxies/import', { text: '10.0.0.9:1080', bind_vm_id: 'cf-r' })
  assert.equal(imported.status, 409)
  assert.deepEqual(calls, [], 'nothing bound or imported for a retiring slot')

  const edit = await call('PUT', '/api/panel/proxies/px-1', { host: '10.0.0.8' })
  assert.equal(edit.status, 200, JSON.stringify(edit.body))
  assert.deepEqual(edit.body.data.workers, [{ vm_id: 'cf-r', ok: false, error: 'slot_retiring' }])

  invalidateReadCache()
  const vm = getVm(root, 'cf-r')
  assert.deepEqual(vm.schedule_hold, HOLD, 'the retire hold is still the one the run set')
  assert.equal(vm.proxy.url, undefined, 'the slot record is not rebound')
})
