import { test } from 'node:test'
import assert from 'node:assert/strict'
import path from 'node:path'
import { spawn } from 'node:child_process'
import {
  acquireCodexKernelInFlight,
  codexKernelDescribe,
  codexKernelPaths,
  getCodexKernelInFlight,
  invalidateCodexKernelHealthCache,
  withCodexKernelExec,
} from '../../src/lib/transport/codex-kernel-client.mjs'
import {
  codexKernelBinDigest,
  codexKernelRequestOptions,
  codexKernelSupervisorStats,
  ensureCodexKernel,
  finishCodexRecycle,
  recycleStaleCodexKernels,
  resetCodexKernelSupervisorCachesForTests,
  stopCodexKernel,
  writeCodexKernelConfig,
  shouldRecycleCodexKernel,
} from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'

const PROXY_ENV_KEYS = [
  'HTTPS_PROXY',
  'https_proxy',
  'HTTP_PROXY',
  'http_proxy',
  'ALL_PROXY',
  'all_proxy',
  'NO_PROXY',
  'no_proxy',
]
const LOCAL_CODEX = {
  id: 'vm-codex',
  platform: 'openai',
  proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
}

function setEnv(t, values) {
  const keys = [...new Set([...PROXY_ENV_KEYS, ...Object.keys(values)])]
  const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]))
  for (const k of PROXY_ENV_KEYS) delete process.env[k]
  Object.assign(process.env, values)
  t.after(() => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
  })
}
test('codex kernel socket is not worker.sock', () => {
  const exec = {
    homeDir: '/tmp/vms/vm-codex/cli-home',
    vm: { id: 'vm-codex', runtime: {} },
  }
  const paths = codexKernelPaths(exec)
  assert.equal(paths.socketPath, path.join('/tmp/vms/vm-codex/run', 'codex-kernel.sock'))
  const remapped = withCodexKernelExec(exec)
  assert.match(remapped.vm.runtime.worker_socket, /codex-kernel\.sock$/)
})

test('writeCodexKernelConfig writes bound SOCKS proxy', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  const vm = { id: 'vm-codex', proxy: { url: 'socks5://127.0.0.1:1080' } }
  const written = writeCodexKernelConfig(root, vm, {
    token: 'secret',
    proxyUrl: 'socks5h://127.0.0.1:1080',
    proxyRequired: true,
  })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_required, true)
  assert.equal(cfg.proxy_url, 'socks5h://127.0.0.1:1080')
  assert.equal(cfg.socket_path, written.socketPath)
  assert.equal(cfg.internal_token, 'secret')
  assert.equal(cfg.max_request_bytes, 32 * 1024 * 1024)
  fs.rmSync(root, { recursive: true, force: true })
})

test('writeCodexKernelConfig follows the panel request body limit', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-body-'))
  const vm = { id: 'vm-codex', proxy: { url: 'socks5://127.0.0.1:1080' } }
  const written = writeCodexKernelConfig(root, vm, {
    token: 'secret',
    proxyUrl: 'socks5h://127.0.0.1:1080',
    proxyRequired: true,
    routing: { failover: { max_request_mib: 64 } },
  })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.max_request_bytes, 64 * 1024 * 1024)
  fs.rmSync(root, { recursive: true, force: true })
})

test('codex kernel recycles a body-limit or binary change only when the slot is alone', () => {
  assert.equal(shouldRecycleCodexKernel({ wanted: 64 << 20, stamped: 32 << 20, inFlight: 1 }), true)
  assert.equal(shouldRecycleCodexKernel({ wanted: 64 << 20, stamped: 32 << 20, inFlight: 0 }), true)
  assert.equal(shouldRecycleCodexKernel({ wanted: 64 << 20, stamped: 32 << 20, inFlight: 2 }), false)
  assert.equal(shouldRecycleCodexKernel({ wanted: 32 << 20, stamped: 32 << 20, inFlight: 1 }), false)
  assert.equal(shouldRecycleCodexKernel({ wanted: 64 << 20, stamped: 0, inFlight: 1 }), false)
  assert.equal(
    shouldRecycleCodexKernel({
      wanted: 32 << 20,
      stamped: 32 << 20,
      inFlight: 0,
      binDigest: 'b2',
      stampedBinDigest: 'b1',
    }),
    true,
  )
  assert.equal(
    shouldRecycleCodexKernel({
      wanted: 32 << 20,
      stamped: 32 << 20,
      inFlight: 1,
      binDigest: 'b2',
      stampedBinDigest: 'b1',
    }),
    true,
  )
  assert.equal(
    shouldRecycleCodexKernel({
      wanted: 32 << 20,
      stamped: 32 << 20,
      inFlight: 2,
      binDigest: 'b2',
      stampedBinDigest: 'b1',
    }),
    false,
  )
  assert.equal(
    shouldRecycleCodexKernel({
      wanted: 32 << 20,
      stamped: 32 << 20,
      inFlight: 0,
      binDigest: 'b1',
      stampedBinDigest: 'b1',
    }),
    false,
  )
})

test('codexKernelRequestOptions and writeCodexKernelConfig default to built-in auto UA and honor manual override', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-ua-'))
  try {
    assert.equal(codexKernelRequestOptions({}).user_agent, 'auto')
    assert.equal(codexKernelRequestOptions({ codex: { user_agent: '  ' } }).user_agent, 'auto')
    assert.equal(
      codexKernelRequestOptions({ codex: { user_agent: 'codex_cli_rs/0.160.0 (linux x86_64)' } }).user_agent,
      'codex_cli_rs/0.160.0 (linux x86_64)',
    )
    const defWritten = writeCodexKernelConfig(root, { id: 'vm-ua-default' }, { token: 'secret' })
    assert.equal(JSON.parse(fs.readFileSync(defWritten.configPath, 'utf8')).user_agent, 'auto')
    const customWritten = writeCodexKernelConfig(
      root,
      { id: 'vm-ua-custom' },
      { token: 'secret', routing: { codex: { user_agent: 'custom-codex/0.160.0 (linux x86_64)' } } },
    )
    assert.equal(
      JSON.parse(fs.readFileSync(customWritten.configPath, 'utf8')).user_agent,
      'custom-codex/0.160.0 (linux x86_64)',
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

function holdProcess(exitOnTerm) {
  const script = exitOnTerm
    ? 'process.on("SIGTERM",()=>process.exit(0)); process.stdout.write("ready"); setInterval(()=>{},1e6)'
    : 'process.on("SIGTERM",()=>{}); process.stdout.write("ready"); setInterval(()=>{},1e6)'
  const child = spawn(process.execPath, ['-e', script], { stdio: ['ignore', 'pipe', 'ignore'] })
  if (!child.pid) throw new Error('failed to spawn hold process')
  return new Promise((resolve, reject) => {
    child.once('error', reject)
    child.stdout.once('data', () => resolve(child))
  })
}

test('a child that ignores SIGTERM keeps the live socket', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-recycle-'))
  const socket = path.join(dir, 'codex-kernel.sock')
  fs.writeFileSync(socket, 'busy')
  const child = await holdProcess(false)
  try {
    const gone = await finishCodexRecycle(child, socket, { termMs: 150, killMs: 0 })
    assert.equal(gone.exited, false)
    assert.equal(fs.readFileSync(socket, 'utf8'), 'busy')
    assert.equal(child.exitCode, null)
    assert.equal(child.signalCode, null)
  } finally {
    if (child.exitCode == null && child.signalCode == null) {
      child.kill('SIGKILL')
      await new Promise((resolve) => child.once('exit', resolve))
    }
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('the socket is removed only after the child exits', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-recycle-'))
  const socket = path.join(dir, 'codex-kernel.sock')
  fs.writeFileSync(socket, 'busy')
  const child = await holdProcess(true)
  try {
    const gone = await finishCodexRecycle(child, socket, { termMs: 1000, killMs: 200 })
    assert.equal(gone.exited, true)
    assert.equal(fs.existsSync(socket), false)
  } finally {
    if (child.exitCode == null && child.signalCode == null) child.kill('SIGKILL')
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('writeCodexKernelConfig fail-closes proxy_required without a URL', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  const written = writeCodexKernelConfig(
    root,
    { id: 'vm-codex' },
    { token: 'secret', proxyUrl: '', proxyRequired: true },
  )
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_required, true)
  assert.equal(cfg.proxy_url, '')
  fs.rmSync(root, { recursive: true, force: true })
})

test('local egress without a deployment proxy is a direct exit', (t) => {
  setEnv(t, {})
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const written = writeCodexKernelConfig(root, LOCAL_CODEX, {
    token: 'secret',
    proxyUrl: 'socks5h://127.0.0.1:1080',
    proxyRequired: true,
  })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_required, false)
  assert.equal(cfg.proxy_url, '')
})

test('local egress hands the kernel the deployment proxy and fails closed on it', (t) => {
  setEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443', HTTP_PROXY: 'http://other.test:3128' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const written = writeCodexKernelConfig(root, LOCAL_CODEX, { token: 'secret', proxyUrl: '', proxyRequired: false })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_url, 'http://proxy.test:8443')
  assert.equal(cfg.proxy_required, true)
})
test('a node slot on local egress keeps the node forwarder instead of this host proxy', (t) => {
  setEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const written = writeCodexKernelConfig(
    root,
    { ...LOCAL_CODEX, node_id: 'node-a' },
    { token: 'secret', proxyUrl: 'socks5h://127.0.0.1:19001', proxyRequired: true },
  )
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_url, 'socks5h://127.0.0.1:19001')
  assert.equal(cfg.proxy_required, true)
})

test('codex kernel starts without inherited proxy variables', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const out = path.join(root, 'env.txt')
  const bin = path.join(root, 'fake-kernel')
  fs.writeFileSync(bin, `#!/bin/sh\nenv > "${out}.tmp" && mv "${out}.tmp" "${out}"\n`, { mode: 0o755 })
  setEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443', no_proxy: 'chatgpt.com', KIN_CODEX_KERNEL_BIN: bin })
  const exec = {
    vmId: 'vm-codex',
    homeDir: path.join(root, 'vm-codex', 'cli-home'),
    vm: { id: 'vm-codex', runtime: {} },
  }
  t.after(() => stopCodexKernel('vm-codex'))
  await ensureCodexKernel(exec, { timeoutMs: 300 })
  for (let i = 0; i < 40 && !fs.existsSync(out); i++) await new Promise((r) => setTimeout(r, 50))
  const keys = fs
    .readFileSync(out, 'utf8')
    .split('\n')
    .map((line) => line.split('=')[0])
  assert.ok(keys.includes('KIN_CODEX_KERNEL_BIN'))
  assert.deepEqual(
    keys.filter((k) => /_proxy$/i.test(k)),
    [],
  )
})

function writeFakeUdsKernel(binPath, version, udsPacked) {
  const payload = JSON.stringify({
    ok: true,
    engine: 'codex',
    worker_version: version,
    version,
    reachable: true,
    accounts: 1,
    ...(udsPacked ? { uds_packed_v1: true } : {}),
  })
  const script = `#!/usr/bin/env node
const fs = require('node:fs')
const http = require('node:http')
const cfg = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'))
try { fs.unlinkSync(cfg.socket_path) } catch {}
const server = http.createServer((req, res) => {
  if (req.url === '/hold') { res.writeHead(200); res.write('active'); return }
  if (req.url === '/internal/health') {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(${JSON.stringify(payload)})
    return
  }
  res.writeHead(404)
  res.end()
})
server.listen(cfg.socket_path)
process.on('SIGTERM', () => server.close(() => process.exit(0)))
`
  const tmp = `${binPath}.new`
  fs.writeFileSync(tmp, script, { mode: 0o755 })
  fs.renameSync(tmp, binPath)
}

test('codex kernel recycles stale binary when idle (proactive and lazy) without cutting busy slots', async (t) => {
  if (process.platform === 'win32') {
    t.skip('Unix domain socket fake kernel requires POSIX')
    return
  }
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-upgrade-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-codex-upgrade'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, '0.1.2', false)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  writeCodexKernelConfig(root, { id: vmId }, { token: 'tok-upg', proxyUrl: '', proxyRequired: false })
  const exec = {
    vmId,
    homeDir: path.join(root, 'vms', vmId, 'cli-home'),
    vm: { id: vmId, runtime: {} },
  }
  t.after(() => stopCodexKernel(vmId))

  const r1 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r1.ok, true)
  assert.equal(r1.health?.worker_version, '0.1.2')

  // Replace binary on disk (simulating blue/green SIGHUP ensure_bin sync).
  writeFakeUdsKernel(bin, '0.4.10', true)

  // Busy slot must be deferred rather than interrupted.
  const busy = await recycleStaleCodexKernels({ getInFlight: () => 1 })
  assert.deepEqual(busy.recycled, [])
  assert.deepEqual(busy.deferred, [vmId])

  // Once idle, proactive recycle stops the old kernel cleanly.
  const idle = await recycleStaleCodexKernels({ getInFlight: () => 0 })
  assert.deepEqual(idle.recycled, [vmId])
  assert.deepEqual(idle.failed, [])

  // Next ensure spawns the new binary and observes updated capabilities.
  const r2 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r2.ok, true)
  assert.equal(r2.health?.worker_version, '0.4.10')
  assert.equal(r2.health?.uds_packed_v1, true)

  // Lazy recycle inside ensureCodexKernel also swaps when binary changes on disk.
  writeFakeUdsKernel(bin, '0.4.11', true)
  const r3 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r3.ok, true)
  assert.equal(r3.health?.worker_version, '0.4.11')
})

test('steady-state writeCodexKernelConfig & ensureCodexKernel skip redundant disk writes and health UDS probes, and real inFlight protects busy kernels from recycle', async (t) => {
  if (process.platform === 'win32') {
    t.skip('Unix domain socket fake kernel requires POSIX')
    return
  }
  resetCodexKernelSupervisorCachesForTests()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-hot-'))
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true })
    resetCodexKernelSupervisorCachesForTests()
  })
  const vmId = 'vm-codex-hot'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, '0.4.10', true)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  const vm = { id: vmId, platform: 'openai' }
  const exec = {
    vmId,
    homeDir: path.join(root, 'vms', vmId, 'cli-home'),
    vm: { id: vmId, runtime: {} },
  }
  t.after(() => stopCodexKernel(vmId))

  const w1 = writeCodexKernelConfig(root, vm, { token: 'tok-hot', proxyUrl: '', proxyRequired: false })
  const r1 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r1.ok, true)
  const statsAfterCold = codexKernelSupervisorStats()
  assert.equal(statsAfterCold.configWrites, 1)

  // Steady-state second hop: 0 config writes, 0 extra UDS health probes.
  const w2 = writeCodexKernelConfig(root, vm, { token: 'tok-hot', proxyUrl: '', proxyRequired: false })
  assert.equal(w2.installationId, w1.installationId)
  const r2 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r2.ok, true)
  assert.equal(r2.cachedHealth, true)
  const statsAfterHot = codexKernelSupervisorStats()
  assert.equal(statsAfterHot.configWrites, statsAfterCold.configWrites)
  assert.equal(statsAfterHot.configCacheHits, statsAfterCold.configCacheHits + 1)
  assert.equal(statsAfterHot.healthProbes, statsAfterCold.healthProbes)
  assert.equal(statsAfterHot.healthCacheHits, statsAfterCold.healthCacheHits + 1)

  // Invalidating health cache forces a real probe again.
  invalidateCodexKernelHealthCache(vmId)
  const r3 = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(r3.ok, true)
  assert.equal(r3.cachedHealth, undefined)
  assert.ok(codexKernelSupervisorStats().healthProbes > statsAfterHot.healthProbes)

  // Real inFlight tracking blocks both proactive and lazy recycle while a stream is active.
  writeFakeUdsKernel(bin, '0.4.11', true)
  const release1 = acquireCodexKernelInFlight(vmId)
  assert.equal(getCodexKernelInFlight(vmId), 1)
  try {
    const busyProactive = await recycleStaleCodexKernels()
    assert.deepEqual(busyProactive.recycled, [])
    assert.deepEqual(busyProactive.deferred, [vmId])

    // Second concurrent request (inFlight === 2) must NOT kill the active kernel.
    const release2 = acquireCodexKernelInFlight(vmId)
    try {
      const rBusy = await ensureCodexKernel(exec, { timeoutMs: 3000 })
      assert.equal(rBusy.ok, true)
      assert.equal(rBusy.health?.worker_version, '0.4.10')
    } finally {
      release2()
    }
  } finally {
    release1()
  }
  assert.equal(getCodexKernelInFlight(vmId), 0)

  // Once idle (inFlight === 0), default recycleStaleCodexKernels() recycles cleanly.
  const idleProactive = await recycleStaleCodexKernels()
  assert.deepEqual(idleProactive.recycled, [vmId])
  const rAfter = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(rAfter.ok, true)
  assert.equal(rAfter.health?.worker_version, '0.4.11')
})

test('successor recycles a legacy detached kernel only after overlap and busy seats drain', async (t) => {
  if (process.platform !== 'linux') return t.skip('Linux pidfd migration')
  const { setOverlap, markExclusive, resetHandoverForTests } = await import('../../src/lib/core/handover.mjs')
  const successor = await import(`../../src/lib/transport/codex-kernel-supervisor.mjs?successor=${Date.now()}`)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-orphan-'))
  const vmId = 'vm-codex-orphan'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, '0.1.2', false)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  const paths = writeCodexKernelConfig(root, { id: vmId }, { token: 'tok', proxyRequired: false })
  const exec = { vmId, homeDir: path.join(root, 'vms', vmId, 'cli-home'), vm: { id: vmId, runtime: {} } }
  t.after(async () => {
    resetHandoverForTests()
    await successor.stopCodexKernelAndWait(exec)
    stopCodexKernel(vmId)
    fs.rmSync(root, { recursive: true, force: true })
  })
  assert.equal((await ensureCodexKernel(exec)).health.worker_version, '0.1.2')
  // Pre-digest-stamp kernels have neither a PID record nor a binary stamp.
  fs.unlinkSync(path.join(paths.runDir, 'codex-kernel.bin'))
  writeFakeUdsKernel(bin, '0.4.10', true)
  setOverlap(true)
  assert.equal((await successor.ensureCodexKernel(exec)).health.worker_version, '0.1.2')
  const overlap = await successor.recycleStaleCodexKernels({ projectRoot: root, getInFlight: () => 1 })
  assert.deepEqual(overlap.recycled, [])
  await markExclusive()
  assert.equal(
    (await successor.recycleStaleCodexKernels({ projectRoot: root, getInFlight: () => 1 })).deferred.includes(vmId),
    true,
  )
  assert.equal(
    (await successor.recycleStaleCodexKernels({ projectRoot: root, getInFlight: () => 0 })).recycled.includes(vmId),
    true,
  )
  assert.equal((await successor.ensureCodexKernel(exec)).health.worker_version, '0.4.10')
})

test('a successor refuses an unverified socket owner and preserves its live socket', async (t) => {
  if (process.platform !== 'linux') return t.skip('Linux pidfd migration')
  const successor = await import(`../../src/lib/transport/codex-kernel-supervisor.mjs?unknown=${Date.now()}`)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-unknown-'))
  const vmId = 'vm-codex-unknown'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, 'unknown', false)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  const paths = writeCodexKernelConfig(root, { id: vmId }, { token: 'tok', proxyRequired: false })
  const otherConfig = path.join(root, 'unrelated.json')
  fs.copyFileSync(paths.configPath, otherConfig)
  const child = spawn(bin, [otherConfig], { stdio: 'ignore' })
  t.after(async () => {
    await finishCodexRecycle(child, paths.socketPath)
    fs.rmSync(root, { recursive: true, force: true })
  })
  for (let i = 0; i < 100 && !fs.existsSync(paths.socketPath); i++) await new Promise((r) => setTimeout(r, 10))
  const inode = fs.statSync(paths.socketPath).ino
  const exec = { vmId, homeDir: path.join(root, 'vms', vmId, 'cli-home'), vm: { id: vmId, runtime: {} } }
  const result = await successor.ensureCodexKernel(exec)
  assert.equal(result.ok, false)
  assert.equal(result.reason, 'untracked_kernel')
  assert.equal(child.exitCode, null)
  assert.equal(fs.statSync(paths.socketPath).ino, inode)
})

test('admin ensure and proactive recycle preserve a detached kernel stream until its request lease ends', async (t) => {
  if (process.platform !== 'linux') return t.skip('Linux pidfd migration')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-active-'))
  const vmId = 'vm-active-stream'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, 'legacy', false)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  const paths = writeCodexKernelConfig(root, { id: vmId }, { token: 'tok', proxyRequired: false })
  const exec = { vmId, homeDir: path.join(root, 'vms', vmId, 'cli-home'), vm: { id: vmId } }
  const child = spawn(bin, [paths.configPath], { stdio: 'ignore' })
  const lease = acquireCodexKernelInFlight(vmId)
  let req
  let aborted = false
  t.after(async () => {
    req?.destroy()
    lease()
    stopCodexKernel(vmId)
    await finishCodexRecycle(child, paths.socketPath)
    fs.rmSync(root, { recursive: true, force: true })
  })
  for (let i = 0; i < 100 && !fs.existsSync(paths.socketPath); i++) await new Promise((r) => setTimeout(r, 10))
  await new Promise((resolve, reject) => {
    req = http.get({ socketPath: paths.socketPath, path: '/hold' }, (res) => {
      res.once('data', resolve)
      res.on('aborted', () => {
        aborted = true
      })
      res.on('error', () => {})
    })
    req.on('error', reject)
  })
  writeFakeUdsKernel(bin, 'updated', true)
  assert.equal((await ensureCodexKernel(exec)).health.worker_version, 'legacy')
  const releasedLease = acquireCodexKernelInFlight(vmId)
  releasedLease()
  assert.equal((await ensureCodexKernel(exec, { requestLease: releasedLease })).health.worker_version, 'legacy')
  const foreignLease = acquireCodexKernelInFlight('another-vm')
  try {
    assert.equal((await ensureCodexKernel(exec, { requestLease: foreignLease })).health.worker_version, 'legacy')
  } finally {
    foreignLease()
  }
  assert.equal(aborted, false)
  const queuedLease = acquireCodexKernelInFlight(vmId)
  try {
    const [admin, queued] = await Promise.all([
      ensureCodexKernel(exec),
      ensureCodexKernel(exec, { requestLease: queuedLease }),
    ])
    assert.equal(admin.health.worker_version, 'legacy')
    assert.equal(queued.health.worker_version, 'legacy')
    assert.deepEqual((await recycleStaleCodexKernels({ projectRoot: root })).deferred, [vmId])
    assert.equal(aborted, false)
    assert.equal(child.exitCode, null)
    assert.equal(child.signalCode, null)
  } finally {
    queuedLease()
  }
  req.destroy()
  lease()
  const nextLease = acquireCodexKernelInFlight(vmId)
  try {
    const upgraded = await ensureCodexKernel(exec, { requestLease: nextLease })
    assert.equal(upgraded.health.worker_version, 'updated')
  } finally {
    nextLease()
  }
})

test('an unhealthy untracked listener keeps its socket rather than being replaced', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix sockets')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-unhealthy-'))
  const vmId = 'vm-unhealthy'
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeUdsKernel(bin, 'replacement', true)
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin })
  const paths = writeCodexKernelConfig(root, { id: vmId }, { token: 'tok', proxyRequired: false })
  fs.writeFileSync(path.join(paths.runDir, 'codex-kernel.bin'), codexKernelBinDigest(bin))
  const server = http.createServer((_req, res) => {
    res.writeHead(503, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: false, error: 'temporarily unhealthy' }))
  })
  await new Promise((resolve) => server.listen(paths.socketPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })
  const inode = fs.statSync(paths.socketPath).ino
  const result = await ensureCodexKernel(
    { vmId, homeDir: path.join(root, 'vms', vmId, 'cli-home') },
    { timeoutMs: 200 },
  )
  assert.equal(result.ok, false)
  assert.equal(result.reason, 'health_timeout')
  assert.equal(fs.statSync(paths.socketPath).ino, inode)
})

test('codexKernelDescribe fails promptly on truncated response body instead of hanging', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix sockets')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-trunc-'))
  const vmId = 'vm-trunc'
  const runDir = path.join(root, 'vms', vmId, 'run')
  fs.mkdirSync(runDir, { recursive: true })
  const socketPath = path.join(runDir, 'codex-kernel.sock')
  const tokenPath = path.join(runDir, 'internal.token')
  fs.writeFileSync(tokenPath, 'tok')
  const server = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-length': '2000', 'content-type': 'application/json' })
    res.write('{"abi":1')
    res.socket.end()
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })
  const started = Date.now()
  const described = await codexKernelDescribe(
    { vmId, homeDir: path.join(root, 'vms', vmId, 'cli-home') },
    { timeoutMs: 5000 },
  )
  assert.equal(described.ok, false)
  assert.ok(Date.now() - started < 1500, 'truncated describe response must settle without waiting for timeout')
})
