import { test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  acquireCodexKernelInFlight,
  codexKernelHealth,
  listSharedCodexAccounts,
  resetCodexKernelClientCachesForTests,
} from '../../src/lib/transport/codex-kernel-client.mjs'
import {
  ensureSharedCodexKernel,
  reconcileSharedCodexAccounts,
  resetCodexKernelSupervisorCachesForTests,
  stopPerSlotCodexKernel,
  stopSharedCodexKernel,
} from '../../src/lib/transport/codex-kernel-supervisor.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../../../..')

function resolveKernelBin() {
  const fromEnv = String(process.env.KIN_CODEX_KERNEL_BIN || '').trim()
  if (fromEnv && fs.existsSync(fromEnv)) return fromEnv
  const candidate = path.join(REPO_ROOT, 'bin', 'kin-codex-kernel')
  return fs.existsSync(candidate) ? candidate : null
}

const KERNEL_BIN = resolveKernelBin()
const CAN_RUN_KERNEL = process.platform === 'linux' && Boolean(KERNEL_BIN)
const skipNoKernel = CAN_RUN_KERNEL ? false : 'Linux + kin-codex-kernel binary (KIN_CODEX_KERNEL_BIN or bin/) required'

function writeFakeVm(root, id) {
  const runDir = path.join(root, 'vms', id, 'run')
  fs.mkdirSync(runDir, { recursive: true })
  fs.mkdirSync(path.join(root, 'vms', id, 'cli-home'), { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), `tok-${id}`)
  fs.writeFileSync(
    path.join(root, 'vms', `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      platform: 'openai',
      family: 'codex',
      schedulable: true,
      status: 'running',
      has_token: true,
    }),
  )
  fs.writeFileSync(
    path.join(root, 'vms', id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: `${id}-acc`, access_token: 'loopback-at', refresh_token: 'loopback-rt', chatgpt_account_id: id }],
    }),
  )
  return {
    runDir,
    socketPath: path.join(runDir, 'codex-kernel.sock'),
    configPath: path.join(runDir, 'codex-kernel.json'),
    exec: { vmId: id, homeDir: path.join(root, 'vms', id, 'cli-home'), vm: { id } },
  }
}

const TEST_IDENTITY = {
  deviceId: '11111111-2222-4333-8444-555555555555',
  clientEnvironment: { os_release: { id: 'ubuntu', version_id: '24.04' }, machine: 'x86_64', term: 'xterm-256color' },
  telemetryRuntime: { runtime_os: 'linux', runtime_os_version: '24.04', runtime_arch: 'x86_64' },
}

async function waitUntilHealthy(exec, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs
  let last = null
  while (Date.now() < deadline) {
    last = await codexKernelHealth(exec, { timeoutMs: 500 }).catch((error) => ({ ok: false, error }))
    if (last?.ok && Number(last.accounts) >= 1) return last
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  return last
}

function spawnPerSlotKernel(slot, { token }) {
  fs.writeFileSync(
    slot.configPath,
    JSON.stringify({
      vm_id: slot.exec.vmId,
      device_id: TEST_IDENTITY.deviceId,
      socket_path: slot.socketPath,
      credential_path: path.join(slot.runDir, '..', 'codex-credentials.json'),
      proxy_url: '',
      proxy_required: false,
      internal_token: token,
      upstream_transport: 'http',
      max_request_bytes: 33554432,
      test_endpoints: true,
    }),
  )
  return spawn(KERNEL_BIN, [slot.configPath], { stdio: 'ignore' })
}

test('stopPerSlotCodexKernel removes a listener-less stale codex-kernel.sock', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-stale-sock-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const slot = writeFakeVm(root, 'gpt-stale')
  // On Linux a connect() to this path answers ECONNREFUSED — the exact signal a
  // crashed ABI 1 kernel's leftover socket file produces.
  fs.writeFileSync(slot.socketPath, 'leftover-from-crashed-abi1-kernel')

  const res = await stopPerSlotCodexKernel(slot.exec)
  assert.equal(res.ok, true)
  assert.equal(res.stopped, false)
  assert.equal(res.cleanedStaleSocket, true)
  // The stale file is gone: hasResidualPerSlotKernel stops tripping per_slot_busy.
  assert.equal(fs.existsSync(slot.socketPath), false)
})

test('a listener-less stale socket does not block registration of a busy slot (no live kernel to drain)', {
  skip: skipNoKernel,
}, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-stale-busy-'))
  const prevBin = process.env.KIN_CODEX_KERNEL_BIN
  const prevMode = process.env.KIN_CODEX_KERNEL_MODE
  process.env.KIN_CODEX_KERNEL_BIN = KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_MODE = 'shared'
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    resetCodexKernelClientCachesForTests()
    resetCodexKernelSupervisorCachesForTests()
    if (prevBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = prevBin
    if (prevMode === undefined) delete process.env.KIN_CODEX_KERNEL_MODE
    else process.env.KIN_CODEX_KERNEL_MODE = prevMode
    fs.rmSync(root, { recursive: true, force: true })
  })

  const slot = writeFakeVm(root, 'sh-stale-busy')
  // Dead socket file + in-flight traffic: previously per_slot_busy aborted the
  // whole reconcile; now the stale file is removed and the slot registers.
  fs.writeFileSync(slot.socketPath, 'leftover-from-crashed-abi1-kernel')
  const releaseSeat = acquireCodexKernelInFlight('sh-stale-busy')
  t.after(() => releaseSeat())

  const vm = { id: 'sh-stale-busy', platform: 'openai', proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 } }
  const res = await reconcileSharedCodexAccounts([vm], { projectRoot: root, codexIdentity: TEST_IDENTITY })
  assert.equal(res.ok, true, JSON.stringify(res))
  assert.deepEqual(res.skipped, [])
  assert.equal(fs.existsSync(slot.socketPath), false)
})

test('reconcileSharedCodexAccounts skips a live busy residual slot instead of aborting the fleet', {
  skip: skipNoKernel,
}, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-busy-skip-'))
  const prevBin = process.env.KIN_CODEX_KERNEL_BIN
  const prevMode = process.env.KIN_CODEX_KERNEL_MODE
  process.env.KIN_CODEX_KERNEL_BIN = KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_MODE = 'shared'
  let residual = null
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    resetCodexKernelClientCachesForTests()
    resetCodexKernelSupervisorCachesForTests()
    if (residual && residual.exitCode === null) {
      residual.kill('SIGKILL')
      await new Promise((resolve) => residual.once('exit', resolve))
    }
    if (prevBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = prevBin
    if (prevMode === undefined) delete process.env.KIN_CODEX_KERNEL_MODE
    else process.env.KIN_CODEX_KERNEL_MODE = prevMode
    fs.rmSync(root, { recursive: true, force: true })
  })

  const healthy = writeFakeVm(root, 'sh-busy-a')
  const busy = writeFakeVm(root, 'sh-busy-b')
  void healthy

  // Real untracked residual ABI 1 kernel actually serving the busy slot.
  residual = spawnPerSlotKernel(busy, { token: 'tok-sh-busy-b' })
  const live = await waitUntilHealthy(busy.exec)
  assert.equal(live?.ok, true, `residual kernel failed to start: ${JSON.stringify(live)}`)

  const vmA = { id: 'sh-busy-a', platform: 'openai', proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 } }
  const vmB = { id: 'sh-busy-b', platform: 'openai', proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 } }

  const started = await ensureSharedCodexKernel({ projectRoot: root, timeoutMs: 8000 })
  assert.equal(started.ok, true, JSON.stringify(started))

  const releases = [acquireCodexKernelInFlight('sh-busy-b'), acquireCodexKernelInFlight('sh-busy-b')]
  t.after(() => releases.forEach((release) => release()))

  const res = await reconcileSharedCodexAccounts([vmA, vmB], { projectRoot: root, codexIdentity: TEST_IDENTITY })
  assert.equal(res.ok, true, JSON.stringify(res))
  assert.equal(res.accounts, 1)
  assert.deepEqual(res.skipped, [{ ref: 'sh-busy-b', reason: 'per_slot_busy' }])

  const target = { mode: 'shared', socketPath: started.socketPath, tokenPath: started.tokenPath, token: started.token }
  const listed = await listSharedCodexAccounts(target)
  assert.equal(listed.ok, true)
  const refs = listed.accounts.map((row) => row.ref)
  assert.ok(refs.includes('sh-busy-a'), `healthy slot must be registered, got ${JSON.stringify(refs)}`)
  assert.ok(!refs.includes('sh-busy-b'), `busy slot must stay unregistered, got ${JSON.stringify(refs)}`)

  // The residual kernel was skipped, not killed: its socket is still live.
  const stillAlive = await codexKernelHealth(busy.exec, { timeoutMs: 500 }).catch(() => null)
  assert.equal(stillAlive?.ok, true)
})

test('a busy slot that is already registered keeps its registration across reconcile (no eviction)', {
  skip: skipNoKernel,
}, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-busy-keep-'))
  const prevBin = process.env.KIN_CODEX_KERNEL_BIN
  const prevMode = process.env.KIN_CODEX_KERNEL_MODE
  process.env.KIN_CODEX_KERNEL_BIN = KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_MODE = 'shared'
  let residual = null
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    resetCodexKernelClientCachesForTests()
    resetCodexKernelSupervisorCachesForTests()
    if (residual && residual.exitCode === null) {
      residual.kill('SIGKILL')
      await new Promise((resolve) => residual.once('exit', resolve))
    }
    if (prevBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = prevBin
    if (prevMode === undefined) delete process.env.KIN_CODEX_KERNEL_MODE
    else process.env.KIN_CODEX_KERNEL_MODE = prevMode
    fs.rmSync(root, { recursive: true, force: true })
  })

  const keeper = writeFakeVm(root, 'sh-keep-b')
  const fresh = writeFakeVm(root, 'sh-keep-c')
  const vmB = { id: 'sh-keep-b', platform: 'openai', proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 } }
  const vmC = { id: 'sh-keep-c', platform: 'openai', proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 } }

  const started = await ensureSharedCodexKernel({ projectRoot: root, timeoutMs: 8000 })
  assert.equal(started.ok, true, JSON.stringify(started))

  const first = await reconcileSharedCodexAccounts([vmB, vmC], { projectRoot: root, codexIdentity: TEST_IDENTITY })
  assert.equal(first.ok, true, JSON.stringify(first))
  assert.deepEqual(first.skipped, [])

  // Reconcile replaces the registry with the submitted set — the busy registered
  // slot must therefore stay IN the payload, or a later reconcile would evict it.
  residual = spawnPerSlotKernel(keeper, { token: 'tok-sh-keep-b' })
  const live = await waitUntilHealthy(keeper.exec)
  assert.equal(live?.ok, true, `residual kernel failed to start: ${JSON.stringify(live)}`)
  const releases = [acquireCodexKernelInFlight('sh-keep-b'), acquireCodexKernelInFlight('sh-keep-b')]
  t.after(() => releases.forEach((release) => release()))

  const again = await reconcileSharedCodexAccounts([vmB, vmC], { projectRoot: root, codexIdentity: TEST_IDENTITY })
  assert.equal(again.ok, true, JSON.stringify(again))
  assert.deepEqual(again.skipped, [])

  const target = { mode: 'shared', socketPath: started.socketPath, tokenPath: started.tokenPath, token: started.token }
  const listed = await listSharedCodexAccounts(target)
  assert.equal(listed.ok, true)
  const refs = listed.accounts.map((row) => row.ref).sort()
  assert.deepEqual(refs, ['sh-keep-b', 'sh-keep-c'])
  void fresh
})
