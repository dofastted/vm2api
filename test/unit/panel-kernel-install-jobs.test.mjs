import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { getVm } from '../../src/lib/vm/vm-registry.mjs'

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'panel-kernel-install-jobs-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vm = { id: 'vm-13', status: 'running', dataplane: 'wrap', owner_user_id: 'owner-a' }
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  const stop = Promise.withResolvers()
  const stopCalls = []
  const handle = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    requireAuth(req) {
      req.panelUser = 'fixture'
      req.panelRole = req.role
      req.panelUserId = vm.owner_user_id
      return true
    },
    json(res, status, payload) {
      res.status = status
      res.body = payload
      return true
    },
    readBody: async (req) => req.body,
    kernelInstallOps: {
      describeKernelCatalog: () => [{ id: 'cli-node', ready: true }],
      stopSlot(current) {
        stopCalls.push(current.id)
        return stop.promise
      },
    },
  })
  return {
    root,
    vm,
    stop,
    stopCalls,
    async request(method, query = '', { body, role = 'admin' } = {}) {
      const response = {}
      await handle({ method, body, role }, response, new URL(`http://localhost/api/panel/kernels/install${query}`))
      return response
    },
  }
}

test('background install retains the final per-slot result after the POST returns', async (t) => {
  const { root, vm, stop, stopCalls, request } = fixture(t)
  const target = { id: vm.id, kernel: 'cli-node' }
  const receipt = await request('POST', '', { body: { background: true, targets: [target] } })
  assert.equal(receipt.status, 202)
  const query = `?job_id=${receipt.body.data.job_id}`
  assert.deepEqual((await request('GET', query)).body.data, { state: 'running' })
  assert.equal((await request('GET', '?job_id=missing')).status, 404)
  for (const role of ['user', 'super']) {
    assert.equal((await request('GET', query, { role })).status, 403)
  }
  stop.resolve({ ok: false, code: 'fixture_stop_failed', error: 'fixture refused to stop' })
  await new Promise((resolve) => setImmediate(resolve))
  const result = (await request('GET', query)).body.data
  assert.equal(result.state, 'completed')
  assert.deepEqual(result.report.items, [
    { ...target, ok: false, code: 'fixture_stop_failed', error: 'fixture refused to stop', stopped: false },
  ])
  assert.deepEqual(stopCalls, [vm.id])
  assert.equal(getVm(root, vm.id).status, 'running')
  assert.deepEqual((await request('GET', query)).body.data, result)
})

test('separate panel POSTs: cancelling the queued job finishes it before the first stop returns', async (context) => {
  const previous = process.env.KIN_KERNEL_INSTALL_CONCURRENCY
  process.env.KIN_KERNEL_INSTALL_CONCURRENCY = '1'
  context.after(() => {
    if (previous === undefined) delete process.env.KIN_KERNEL_INSTALL_CONCURRENCY
    else process.env.KIN_KERNEL_INSTALL_CONCURRENCY = previous
  })
  const { root, vm, stop, stopCalls, request } = fixture(context)
  const second = { ...vm, id: 'vm-14' }
  fs.writeFileSync(path.join(root, 'vms', `${second.id}.json`), JSON.stringify(second))
  const submit = (id) => request('POST', '', { body: { background: true, targets: [{ id, kernel: 'cli-node' }] } })
  const first = await submit(vm.id)
  try {
    assert.equal(first.status, 202)
    await new Promise((resolve) => setImmediate(resolve))
    assert.deepEqual(stopCalls, [vm.id])
    const queued = await submit(second.id)
    assert.equal(queued.status, 202)
    const cancelled = await request('POST', '/cancel', { body: { id: second.id } })
    assert.equal(cancelled.status, 200)
    assert.equal(cancelled.body.data.phase, 'waiting_permit')
    await new Promise((resolve) => setImmediate(resolve))
    const result = (await request('GET', `?job_id=${queued.body.data.job_id}`)).body.data
    assert.equal(result.state, 'completed')
    assert.equal(result.report.items[0].code, 'kernel_install_cancelled')
    assert.equal(result.report.items[0].stopped, false)
  } finally {
    stop.resolve({ ok: false, code: 'fixture_stop_failed', error: 'fixture refused to stop' })
    await new Promise((resolve) => setImmediate(resolve))
  }
  assert.deepEqual(stopCalls, [vm.id])
  assert.deepEqual(getVm(root, second.id, { mergeRuntime: false }).kernel_operation, undefined)
})
