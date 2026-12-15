import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { applyRunPlacement, newCragSlotRunPaths, recordedRunPlacement, removeRecordedRunPlacement } from '../../src/lib/vm/new-slot-run-dir.mjs'

test('new local CRAG slots on a Windows share use the dedicated Linux run mount', {
  skip: process.platform !== 'linux',
}, (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-new-slot-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const prev = process.env.KIN_SLOT_RUN_ROOT
  delete process.env.KIN_SLOT_RUN_ROOT
  t.after(() => {
    if (prev === undefined) delete process.env.KIN_SLOT_RUN_ROOT
    else process.env.KIN_SLOT_RUN_ROOT = prev
  })
  const vms = path.join(root, 'vms'),
    run = path.join(root, 'run')
  fs.mkdirSync(vms)
  fs.mkdirSync(run, { mode: 0o700 })
  const vm = { id: 'sample', dataplane: 'crag', runtime: { type: 'docker' } }
  const io = {
    statfs: (dir) => ({ type: dir === vms ? 0x01021997 : 0xef53 }),
    mounts: () => [{ destination: run, source: '/host/volume' }],
  }
  const pick = (slot = vm, opts = io) => newCragSlotRunPaths(root, slot, opts)
  const dir = path.join(run, 'slots', vm.id)
  assert.deepEqual(pick(), {
    worker_run_dir: dir,
    worker_socket: path.join(dir, 'worker.sock'),
    worker_token_file: path.join(dir, 'internal.token'),
    kernel_socket: path.join(dir, 'kernel.sock'),
  })
  assert.equal(fs.existsSync(dir), false)
  for (const slot of [
    { ...vm, node_id: 'remote' },
    { ...vm, dataplane: 'wrap' },
    { ...vm, runtime: { type: 'kvm' } },
    { ...vm, runtime: { type: 'docker', kernel_socket: '/custom/kernel.sock' } },
  ]) {
    assert.deepEqual(pick(slot), {})
  }
  assert.deepEqual(pick(vm, { ...io, statfs: () => ({ type: 0xef53 }) }), {})
  assert.deepEqual(pick(vm, { ...io, mounts: () => [] }), {})
  assert.deepEqual(pick(vm, { ...io, statfs: () => ({ type: 0x01021997 }) }), {})
  process.env.KIN_SLOT_RUN_ROOT = '/configured'
  assert.deepEqual(pick(), {})
  delete process.env.KIN_SLOT_RUN_ROOT
  fs.symlinkSync(vms, path.join(run, 'slots'))
  assert.deepEqual(pick(), {})
  fs.unlinkSync(path.join(run, 'slots'))
  fs.mkdirSync(path.join(run, 'slots'), { mode: 0o700 })
  const slot = structuredClone(vm)
  applyRunPlacement(slot, pick())
  assert.equal(slot.kernel_socket, path.join(dir, 'kernel.sock'))
  fs.mkdirSync(dir)
  assert.deepEqual(pick(), {})
  const reset = structuredClone(vm)
  applyRunPlacement(reset, recordedRunPlacement(root, slot))
  assert.deepEqual(reset, slot)
  removeRecordedRunPlacement(root, vm)
  assert.equal(fs.existsSync(dir), true)
  removeRecordedRunPlacement(root, reset)
  assert.equal(pick().worker_run_dir, dir)
})
