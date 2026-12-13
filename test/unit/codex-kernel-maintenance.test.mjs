import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import { once } from 'node:events'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createCodexKernelMaintenance, eligibleCodexReleases } from '../../src/lib/admin/codex-kernel-maintenance.mjs'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { setOverlap, setHandoverRole } from '../../src/lib/core/handover.mjs'
import { bundledCodexKernelPath, codexKernelBinPath } from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import { callCodexAccountOp, getTotalCodexKernelInFlight } from '../../src/lib/transport/codex-kernel-client.mjs'

const hash = (bytes) => createHash('sha256').update(bytes).digest('hex')
const item = {
  controller: '2.0.186',
  bundle: hash('original'),
  sha256: hash('updated'),
  size: 7,
  platform: 'linux-amd64',
  abi: 2,
  version: '0.5.9',
  tag: 'payload-2026.12.12-codex-kernel-0.5.9',
}
const action = { action: 'install', sha256: item.sha256, expected: item.bundle }

test('only administrators can check or select a Codex kernel', () => {
  for (const method of ['GET', 'POST']) {
    for (const role of ['viewer', 'operator', 'admin']) {
      assert.equal(authorizePanelRoute(method, '/api/panel/kernels/codex', role).ok, role === 'admin')
    }
  }
})

test('reject a different bundle, incompatible platform or ABI, unsafe tag and unbounded size', () => {
  for (const diff of [
    { bundle: hash('other') },
    { controller: '2.0.187' },
    { platform: 'linux-arm64' },
    { abi: 1 },
    { tag: '../../other' },
    { size: 100_000_000 },
    { sha256: 'a' },
  ]) {
    assert.deepEqual(eligibleCodexReleases({ schema: 1, releases: [{ ...item, ...diff }] }, item), [])
  }
})

const linux = { skip: process.platform !== 'linux' || process.arch !== 'x64' }
function fixture(t, { bytes = 'updated', probe = async () => true } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-update-'))
  const bin = path.join(root, 'bin', 'kin-codex-kernel')
  fs.mkdirSync(path.dirname(bin))
  fs.writeFileSync(bin, 'original', { mode: 0o755 })
  fs.writeFileSync(path.join(root, 'VERSION'), item.controller)
  const old = process.env
  process.env = {
    ...old,
    KIN_DATA_DIR: path.join(root, 'data'),
    KIN_PROJECT_ROOT: root,
    KIN_CODEX_KERNEL_BIN: bin,
    KIN_CODEX_KERNEL_MODE: 'shared',
  }
  t.after(() => {
    process.env = old
    setOverlap(false)
    setHandoverRole('leader')
    fs.rmSync(root, { recursive: true, force: true })
  })
  const fetchImpl = async (url) => {
    if (url.endsWith('.json')) return Response.json({ schema: 1, releases: [item] })
    assert.equal(url, 'https://github.com/dofastted/vm2api/releases/download/' + item.tag + '/kin-codex-kernel')
    return new Response(bytes)
  }
  return { root, bin, service: createCodexKernelMaintenance({ fetchImpl, probe }) }
}

test('selection persists across instances, rolls back offline and expires on controller upgrade', linux, async (t) => {
  const { root, bin, service } = fixture(t)
  await service.select(root, action)
  const offline = createCodexKernelMaintenance({ fetchImpl: async () => assert.fail('no download during rollback') })
  assert.equal(offline.status(root).active, item.sha256)
  assert.equal(fs.readFileSync(codexKernelBinPath(), 'utf8'), 'updated')
  assert.equal(fs.readFileSync(bin, 'utf8'), 'original')
  await assert.rejects(service.select(root, action), { status: 409 })
  await offline.select(root, { action: 'rollback', expected: item.sha256 })
  assert.equal(codexKernelBinPath(), bin)
  await service.select(root, action)
  fs.writeFileSync(path.join(root, 'VERSION'), '2.0.187')
  assert.equal(codexKernelBinPath(), bin)
})

for (const [name, opts] of [
  ['wrong hash', { bytes: 'invalid' }],
  ['oversized', { bytes: 'updated!' }],
  ['failed ABI', { probe: async () => false }],
]) {
  test(name + ' leaves the original executable selected', linux, async (t) => {
    const { root, bin, service } = fixture(t, opts)
    await assert.rejects(service.select(root, action), { code: 'codex_kernel_validation_failed' })
    assert.equal(codexKernelBinPath(), bin)
    assert.equal(service.status(root).busy, false)
  })
}

test('overlap during verification, parallel selection and standby block publication', linux, async (t) => {
  let resolve
  const gate = new Promise((done) => {
    resolve = done
  })
  const { root, bin, service } = fixture(t, { probe: () => gate })
  const pending = service.select(root, action)
  await assert.rejects(service.select(root, action), { status: 409 })
  setOverlap(true)
  resolve(true)
  await assert.rejects(pending, { status: 409 })
  setOverlap(false)
  setHandoverRole('standby')
  await assert.rejects(service.select(root, action), { status: 409 })
  assert.equal(codexKernelBinPath(), bin)
})

test('custom executables and per-slot deployments are left alone', linux, async (t) => {
  const { root, bin, service } = fixture(t)
  await service.select(root, action)
  process.env.KIN_CODEX_KERNEL_MODE = 'per-slot'
  assert.equal(codexKernelBinPath(), bin)
  assert.equal(service.status(root).supported, false)
  process.env.KIN_CODEX_KERNEL_MODE = 'shared'
  process.env.KIN_CODEX_KERNEL_BIN = process.execPath
  assert.equal(codexKernelBinPath(), process.execPath)
  await assert.rejects(service.select(root, action), { code: 'codex_kernel_unsupported' })
})

test('shared account operations block recycling until completion or cancellation', linux, async (t) => {
  const { root } = fixture(t)
  const target = { mode: 'shared', socketPath: path.join(root, 'test.sock'), token: 'fixture' }
  const server = http.createServer()
  t.after(() => {
    server.closeAllConnections()
    server.close()
  })
  server.listen(target.socketPath)
  await once(server, 'listening')
  for (const op of ['images_generate', 'images_edit', 'search']) {
    const controller = new AbortController()
    const received = once(server, 'request')
    const pending = callCodexAccountOp(target, 'slot', op, {}, {
      env_generation: 1,
      signal: controller.signal,
      timeoutMs: 2000,
    })
    const [, response] = await received
    assert.equal(getTotalCodexKernelInFlight(), 1)
    if (op === 'images_edit') controller.abort()
    else response.end('{}')
    assert.equal((await pending).ok, op !== 'images_edit')
    assert.equal(getTotalCodexKernelInFlight(), 0)
  }
})

test('a launcher working directory cannot replace the project bundle', linux, (t) => {
  const { root, bin } = fixture(t)
  const cwd = process.cwd()
  try {
    process.chdir(root)
    delete process.env.KIN_PROJECT_ROOT
    delete process.env.KIN_CODEX_KERNEL_BIN
    delete process.env.KIN_KERNEL_BIN
    delete process.env.KIN_API_KERNEL_BIN
    assert.notEqual(bundledCodexKernelPath(), bin)
  } finally {
    process.chdir(cwd)
  }
})
