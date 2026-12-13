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
  ensureSharedCodexKernel,
  finishCodexRecycle,
  getCodexKernelMode,
  getSharedCodexAccountGen,
  getSharedCodexKernelInfo,
  reconcileSharedCodexAccounts,
  recycleStaleCodexKernels,
  removeSharedCodexAccount,
  resetCodexKernelSupervisorCachesForTests,
  stopCodexKernel,
  stopSharedCodexKernel,
  upsertSharedCodexAccount,
  writeCodexKernelConfig,
  shouldRecycleCodexKernel,
} from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import {
  nodeEgressProxyUrl,
  startNodeEgressSocks,
  stopNodeEgressSocks,
} from '../../src/lib/cluster/node-egress-socks.mjs'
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

// #4019: the startup reconcile submits whole batches without a per-slot proxy
// override. Without the node forwarder a node slot on local egress is built as
// `proxy_required: true, proxy_url: ''` and the kernel rejects the whole batch
// with `invalid_request: proxy required`, so the host slots in that batch never
// register either and 404 with `account_unknown` when serving.
test('a node slot on local egress without an explicit override takes that node forwarder', async (t) => {
  setEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await startNodeEgressSocks({
    clientFor: () => {
      throw new Error('node link not used in this test')
    },
  })
  t.after(() => stopNodeEgressSocks())
  const written = writeCodexKernelConfig(root, { ...LOCAL_CODEX, node_id: 'node-a' }, { token: 'secret' })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_url, nodeEgressProxyUrl('node-a'))
  assert.match(cfg.proxy_url, /^socks5h:\/\/node-a:/)
  assert.equal(cfg.proxy_required, true)

  // The host slot in the same batch keeps the deployment proxy, not a forwarder.
  const hostWritten = writeCodexKernelConfig(root, { ...LOCAL_CODEX, id: 'vm-codex-host' }, { token: 'secret' })
  const hostCfg = JSON.parse(fs.readFileSync(hostWritten.configPath, 'utf8'))
  assert.equal(hostCfg.proxy_url, 'http://proxy.test:8443')
  assert.equal(hostCfg.proxy_required, true)
})

test('a node slot on local egress fails closed when the node forwarder is not up', (t) => {
  setEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  // No startNodeEgressSocks(): an unavailable forwarder must raise, never fall
  // back to this host's own route.
  assert.throws(() => writeCodexKernelConfig(root, { ...LOCAL_CODEX, node_id: 'node-a' }, { token: 'secret' }), {
    code: 'node_egress_unavailable',
  })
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

function writeFakeSharedUdsKernel(binPath, { version = '0.5.0', abi = 2, capabilities = null } = {}) {
  const caps = capabilities || [
    'responses',
    'responses_websocket',
    'cancel',
    'uds_packed_v1',
    'multi_account',
    'account_ops',
    'account_management_generation',
  ]
  const script = `#!/usr/bin/env node
const fs = require('node:fs')
const http = require('node:http')
const isShared = process.argv[2] === '--shared'
const cfgPath = isShared ? process.argv[3] : process.argv[2]
const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'))
try { fs.unlinkSync(cfg.socket_path) } catch {}
let registryState = 'empty'
let revision = 1
const accounts = new Map()
const server = http.createServer((req, res) => {
  const chunks = []
  req.on('data', (c) => chunks.push(c))
  req.on('end', () => {
    const raw = Buffer.concat(chunks).toString('utf8')
    const body = raw ? (() => { try { return JSON.parse(raw) } catch { return {} } })() : {}
    const url = req.url.split('?')[0]
    if (req.method === 'GET' && url === '/internal/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      if (isShared) {
        res.end(JSON.stringify({
          uds_packed_v1: true, ok: true, engine: 'codex', provider: 'kin-codex-kernel',
          version: ${JSON.stringify(version)}, worker_version: ${JSON.stringify(version)},
          build_sha: 'fake', abi: ${JSON.stringify(abi)}, registry_state: registryState,
          accounts: { total: accounts.size, ready: accounts.size, failing: 0 },
        }))
      } else {
        res.end(JSON.stringify({
          uds_packed_v1: true, ok: true, engine: 'codex', provider: 'kin-codex-kernel',
          version: ${JSON.stringify(version)}, worker_version: ${JSON.stringify(version)},
          abi: 1, accounts: 1, reachable: true,
        }))
      }
      return
    }
    if (req.method === 'GET' && url === '/internal/v1/describe') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({
        abi: isShared ? ${JSON.stringify(abi)} : 1,
        kernel: 'kin-codex-kernel',
        kernel_version: ${JSON.stringify(version)},
        build_sha: 'fake',
        capabilities: isShared ? ${JSON.stringify(caps)} : ['responses', 'uds_packed_v1'],
      }))
      return
    }
    if (req.method === 'GET' && url === '/internal/v1/accounts') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({
        registry_revision: String(revision),
        registry_state: registryState,
        accounts: [...accounts.values()].map((a) => ({ ref: a.ref, env_generation: a.env_generation, credential_generation: 1, state: 'ready' })),
      }))
      return
    }
    if (req.method === 'POST' && url === '/internal/v1/accounts/reconcile') {
      if (body.expected_registry_revision && body.expected_registry_revision !== String(revision)) {
        res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(JSON.stringify({ error: { code: 'generation_conflict', message: 'revision mismatch' } }))
        return
      }
      accounts.clear()
      for (const acc of body.accounts || []) accounts.set(acc.ref, acc)
      registryState = 'ready'
      revision += 1
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, registry_state: registryState, accounts: accounts.size }))
      return
    }
    const m = url.match(/^\\/internal\\/v1\\/accounts\\/([^/]+)$/)
    if (m && req.method === 'PUT') {
      if (registryState !== 'ready') {
        res.writeHead(503, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(JSON.stringify({ error: { code: 'registry_not_ready', message: 'not ready' } }))
        return
      }
      const ref = decodeURIComponent(m[1])
      const prev = accounts.get(ref)
      const status = prev ? 200 : 201
      accounts.set(ref, body)
      revision += 1
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref, env_generation: body.env_generation }))
      return
    }
    if (m && req.method === 'DELETE') {
      const ref = decodeURIComponent(m[1])
      accounts.delete(ref)
      revision += 1
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref, tombstone_generation: body.env_generation, inflight: 0 }))
      return
    }
    res.writeHead(404)
    res.end()
  })
})
server.listen(cfg.socket_path)
process.on('SIGTERM', () => server.close(() => process.exit(0)))
`
  const tmp = `${binPath}.new`
  fs.writeFileSync(tmp, script, { mode: 0o755 })
  fs.renameSync(tmp, binPath)
}

test('getCodexKernelMode defaults to shared and honors KIN_CODEX_KERNEL_MODE=per-slot', (t) => {
  setEnv(t, {})
  delete process.env.KIN_CODEX_KERNEL_MODE
  assert.equal(getCodexKernelMode(), 'shared')
  setEnv(t, { KIN_CODEX_KERNEL_MODE: 'per-slot' })
  assert.equal(getCodexKernelMode(), 'per-slot')
  setEnv(t, { KIN_CODEX_KERNEL_MODE: 'shared' })
  assert.equal(getCodexKernelMode(), 'shared')
})

test('ABI 2 shared daemon: describe gate, single-writer per-slot shutdown, physical identity, reconcile/upsert/remove, and stale recycle', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  resetCodexKernelSupervisorCachesForTests()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-shared-'))
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeSharedUdsKernel(bin, { version: '0.5.0', abi: 2 })
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin, KIN_CODEX_KERNEL_MODE: 'shared' })
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    stopCodexKernel('vm-cutover')
    resetCodexKernelSupervisorCachesForTests()
    fs.rmSync(root, { recursive: true, force: true })
  })

  // 1. Write a Codex computer-profile.json (Strategy 2A) and verify identity extraction via deriveCodexIdentityFromComputerProfile.
  const expectedDeviceId = '22222222-3333-4444-8555-666666666666'
  const computerDir = path.join(root, 'data', 'computers', 'vm-cutover')
  fs.mkdirSync(computerDir, { recursive: true })
  fs.writeFileSync(
    path.join(computerDir, 'computer-profile.json'),
    JSON.stringify({
      schema_version: 1,
      provider: 'codex',
      env_id: 'vm-cutover',
      platform: 'linux',
      device: {
        installation_id: expectedDeviceId,
        os_id: 'ubuntu',
        os_version: '24.04',
        os_release: { id: 'ubuntu', version_id: '24.04' },
        machine: 'x86_64',
        term: 'xterm-256color',
      },
    }),
  )

  // 2. Start a residual ABI 1 per-slot process first to verify single-writer cutover stops it.
  const vm = {
    id: 'vm-cutover',
    platform: 'openai',
    proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
  }
  const written = writeCodexKernelConfig(root, vm, { token: 'tok-abi1', proxyRequired: false })
  const exec = { vmId: 'vm-cutover', homeDir: path.join(root, 'vms', 'vm-cutover', 'cli-home'), vm }
  const abi1Res = await ensureCodexKernel(exec, { mode: 'per-slot', timeoutMs: 3000 })
  assert.equal(abi1Res.ok, true)
  assert.equal(abi1Res.mode, 'per-slot')
  assert.equal(fs.existsSync(written.socketPath), true)

  // 3. Cut over to ABI 2 shared via ensureCodexKernel -> must stop ABI 1 process & register on shared daemon.
  const sharedRes = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(sharedRes.ok, true)
  assert.equal(sharedRes.mode, 'shared')
  assert.equal(sharedRes.accountRef, 'vm-cutover')
  assert.equal(sharedRes.envGeneration, 1)
  assert.equal(sharedRes.deviceId, expectedDeviceId)
  assert.equal(sharedRes.clientEnvironment?.machine, 'x86_64')
  assert.equal(sharedRes.telemetryRuntime?.runtime_os, 'linux')
  assert.equal(fs.existsSync(written.socketPath), false, 'old ABI 1 per-slot socket must be stopped before ABI 2')
  assert.equal(getSharedCodexAccountGen('vm-cutover'), 1)

  const info = getSharedCodexKernelInfo({ projectRoot: root })
  assert.equal(info.running, true)
  assert.equal(info.abi, 2)
  assert.equal(info.accountsCount, 1)

  // 4. Reconcile two active accounts while filtering out stopped/dead/error/disabled slots.
  const vm2 = {
    id: 'vm-second',
    platform: 'openai',
    proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
  }
  const vmStopped = {
    id: 'vm-stopped-codex',
    status: 'stopped',
    platform: 'openai',
    proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
  }
  const rec = await reconcileSharedCodexAccounts([vm, vm2, vmStopped], { projectRoot: root })
  assert.equal(rec.ok, true)
  assert.equal(rec.registryState, 'ready')
  assert.equal(rec.accounts, 2)
  assert.equal(getSharedCodexAccountGen('vm-second'), 1)
  assert.equal(getSharedCodexAccountGen('vm-stopped-codex'), null)

  const up2 = await upsertSharedCodexAccount(vm2, { projectRoot: root, maxConcurrency: 12 })
  assert.equal(up2.ok, true)
  assert.equal(up2.envGeneration, 2)
  assert.equal(getSharedCodexAccountGen('vm-second'), 2)

  // 5. Remove account clears generation cache.
  const del = await removeSharedCodexAccount('vm-second', { projectRoot: root })
  assert.equal(del.ok, true)
  assert.equal(getSharedCodexAccountGen('vm-second'), null)

  // 6. Binary digest upgrade on disk: deferred while busy, recycled when idle.
  writeFakeSharedUdsKernel(bin, { version: '0.5.1', abi: 2 })
  const rel = acquireCodexKernelInFlight('vm-cutover')
  try {
    const busy = await recycleStaleCodexKernels({ projectRoot: root })
    assert.ok(busy.deferred.includes('shared'))
    assert.deepEqual(busy.recycled, [])
  } finally {
    rel()
  }
  const idle = await recycleStaleCodexKernels({ projectRoot: root })
  assert.ok(idle.recycled.includes('shared'))
  const restarted = await ensureSharedCodexKernel({ projectRoot: root, timeoutMs: 3000 })
  assert.equal(restarted.ok, true)
  assert.equal(restarted.health?.version, '0.5.1')
})

test('ensureCodexKernel cleanly downgrades to ABI 1 per-slot when binary lacks abi >= 2 / multi_account', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  resetCodexKernelSupervisorCachesForTests()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-downgrade-'))
  const bin = path.join(root, 'kin-codex-kernel')
  // Binary accepts --shared flag, answers health, but describe reports abi: 1 without multi_account.
  writeFakeSharedUdsKernel(bin, { version: '0.4.0', abi: 1, capabilities: ['responses', 'uds_packed_v1'] })
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin, KIN_CODEX_KERNEL_MODE: 'shared' })
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    stopCodexKernel('vm-legacy-abi1')
    resetCodexKernelSupervisorCachesForTests()
    fs.rmSync(root, { recursive: true, force: true })
  })

  const vm = {
    id: 'vm-legacy-abi1',
    platform: 'openai',
    proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
  }
  writeCodexKernelConfig(root, vm, { token: 'tok-down', proxyRequired: false })
  const exec = { vmId: 'vm-legacy-abi1', homeDir: path.join(root, 'vms', 'vm-legacy-abi1', 'cli-home'), vm }
  const res = await ensureCodexKernel(exec, { timeoutMs: 3000 })
  assert.equal(res.ok, true)
  assert.equal(res.mode, 'per-slot')
  assert.equal(res.health?.abi, 1)
})

test('importCodexAccountCredential normalizes expires_at (ISO / s / ms / invalid) to Unix epoch milliseconds integer', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  const { importCodexAccountCredential } = await import('../../src/lib/transport/codex-kernel-client.mjs')
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-imp-exp-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  const seen = []
  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url?.endsWith('/health')) {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, credential_generation: seen.length }))
      return
    }
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      seen.push(JSON.parse(raw))
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, credential_generation: seen.length }))
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(async () => {
    server.closeAllConnections?.()
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(sockDir, { recursive: true, force: true })
  })

  const target = { mode: 'shared', socketPath, token: 'tok-exp' }
  const iso = '2026-12-03T10:00:00.000Z'
  const expectedMs = Date.parse(iso)
  for (const [label, input, expected] of [
    ['iso', iso, expectedMs],
    ['epoch_sec_num', Math.floor(expectedMs / 1000), expectedMs],
    ['epoch_ms_num', expectedMs, expectedMs],
    ['epoch_sec_str', String(Math.floor(expectedMs / 1000)), expectedMs],
    ['invalid_str', 'not-a-date', undefined],
  ]) {
    const out = await importCodexAccountCredential(target, 'acc-1', {
      env_generation: 1,
      credential: { access_token: `at-${label}`, expires_at: input },
    })
    assert.equal(out.ok, true, `case ${label} failed`)
    const sentCred = seen.at(-1).credential
    if (expected === undefined) {
      assert.equal(Object.hasOwn(sentCred, 'expires_at'), false, `case ${label} should omit invalid expires_at`)
    } else {
      assert.equal(sentCred.expires_at, expected, `case ${label} must normalize to epoch ms integer`)
      assert.equal(Number.isInteger(sentCred.expires_at), true)
    }
  }
})

test('upsertSharedCodexAccount after writeCodexKernelConfig picks up proxy rebind and fresh computer-profile.json device_id', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  resetCodexKernelSupervisorCachesForTests()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-rebind-'))
  const bin = path.join(root, 'kin-codex-kernel')
  writeFakeSharedUdsKernel(bin, { version: '0.5.0', abi: 2 })
  setEnv(t, { KIN_CODEX_KERNEL_BIN: bin, KIN_CODEX_KERNEL_MODE: 'shared' })
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    resetCodexKernelSupervisorCachesForTests()
    fs.rmSync(root, { recursive: true, force: true })
  })

  const id1 = '11111111-1111-4111-8111-111111111111'
  const id2 = '99999999-9999-4999-8999-999999999999'
  const compDir = path.join(root, 'data', 'computers', 'vm-rebind')
  fs.mkdirSync(compDir, { recursive: true })
  const writeProfile = (installId) =>
    fs.writeFileSync(
      path.join(compDir, 'computer-profile.json'),
      JSON.stringify({
        schema_version: 1,
        provider: 'codex',
        env_id: 'vm-rebind',
        platform: 'linux',
        device: {
          installation_id: installId,
          os_id: 'ubuntu',
          os_version: '24.04',
          os_release: { id: 'ubuntu', version_id: '24.04' },
          machine: 'x86_64',
          term: 'xterm-256color',
        },
      }),
    )
  writeProfile(id1)

  const vm1 = {
    id: 'vm-rebind',
    platform: 'openai',
    proxy: { scheme: 'socks5', host: '127.0.0.1', port: 56659 },
  }
  // Simulate inference path calling writeCodexKernelConfig first (which caches latestSlotConfigMeta).
  writeCodexKernelConfig(root, vm1, {
    codexIdentity: {
      deviceId: id1,
      clientEnvironment: {
        os_release: { id: 'ubuntu', version_id: '24.04' },
        machine: 'x86_64',
        term: 'xterm-256color',
      },
      telemetryRuntime: { runtime_os: 'linux', runtime_os_version: '24.04', runtime_arch: 'x86_64' },
    },
  })
  const first = await upsertSharedCodexAccount(vm1, { projectRoot: root, timeoutMs: 3000 })
  assert.equal(first.ok, true)
  assert.equal(first.accountEnv.proxy_url, 'socks5h://127.0.0.1:56659')
  assert.equal(first.accountEnv.device_id, id1)

  // Now rebind proxy on vm2 AND reset computer-profile.json on disk, then call upsertSharedCodexAccount without opts.codexIdentity/proxyUrl.
  writeProfile(id2)
  const vm2 = {
    id: 'vm-rebind',
    platform: 'openai',
    proxy: { scheme: 'socks5', host: '127.0.0.1', port: 56660 },
  }
  const updated = await upsertSharedCodexAccount(vm2, { projectRoot: root, force: true, timeoutMs: 3000 })
  assert.equal(updated.ok, true)
  assert.equal(updated.envGeneration, 2)
  assert.equal(updated.accountEnv.proxy_url, 'socks5h://127.0.0.1:56660')
  assert.equal(updated.accountEnv.device_id, id2)
})

test('importCodexAccountCredential reads current credential_generation when omitted, retries bounded on concurrent conflict, and preserves explicit CAS', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  const { importCodexAccountCredential } = await import('../../src/lib/transport/codex-kernel-client.mjs')
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-imp-cas-'))
  const socketPath = path.join(sockDir, 'shared.sock')

  let generation = 0
  let healthCalls = 0
  let putCalls = 0
  let bumpAfterNextHealth = 0
  let forceHealthResponse = null
  const seenExpected = []

  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url === '/internal/v1/accounts/acc-cas/health') {
      healthCalls += 1
      if (forceHealthResponse) {
        res.writeHead(forceHealthResponse.status, { 'content-type': 'application/json' })
        res.end(JSON.stringify(forceHealthResponse.body))
        return
      }
      const reported = generation
      if (bumpAfterNextHealth > 0) {
        bumpAfterNextHealth -= 1
        generation += 1
      }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-cas', credential_generation: reported }))
      return
    }
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      putCalls += 1
      const payload = JSON.parse(raw)
      seenExpected.push(payload.expected_credential_generation)
      if (payload.expected_credential_generation !== generation) {
        res.writeHead(409, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'generation_conflict', message: 'generation conflict' } }))
        return
      }
      generation += 1
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-cas', credential_generation: generation }))
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(async () => {
    server.closeAllConnections?.()
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(sockDir, { recursive: true, force: true })
  })

  const target = { mode: 'shared', socketPath, token: 'tok-cas' }
  const basePayload = {
    env_generation: 1,
    credential: { access_token: 'at-1', refresh_token: 'rt-1' },
  }

  // 1. First import (gen 0 -> 1) and second re-OAuth import (gen 1 -> 2)
  const first = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(first.ok, true)
  assert.equal(first.credential_generation, 1)

  const second = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(second.ok, true)
  assert.equal(second.credential_generation, 2)
  assert.deepEqual(seenExpected, [0, 1])

  // 2. Concurrent refresh bumps generation once between GET /health and PUT -> retries and succeeds (gen 2 -> 3 -> 4)
  bumpAfterNextHealth = 1
  const concurrent = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(concurrent.ok, true)
  assert.equal(concurrent.credential_generation, 4)
  assert.deepEqual(seenExpected.slice(-2), [2, 3])

  // 3. Bounded retry stops after 3 attempts on continuous generation_conflict
  bumpAfterNextHealth = 5
  const exhausted = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(exhausted.ok, false)
  assert.equal(exhausted.status, 409)
  assert.equal(exhausted.code, 'generation_conflict')
  assert.equal(seenExpected.slice(-3).length, 3)

  // 4. Explicit expected_credential_generation skips health preflight and does not retry on 409
  const healthBeforeExplicit = healthCalls
  const putBeforeExplicit = putCalls
  const explicitConflict = await importCodexAccountCredential(target, 'acc-cas', {
    ...basePayload,
    expected_credential_generation: 0,
  })
  assert.equal(explicitConflict.ok, false)
  assert.equal(explicitConflict.status, 409)
  assert.equal(explicitConflict.code, 'generation_conflict')
  assert.equal(healthCalls, healthBeforeExplicit)
  assert.equal(putCalls, putBeforeExplicit + 1)

  // 5. Invalid explicit expected_credential_generation fails fast with 400
  const invalidExplicit = await importCodexAccountCredential(target, 'acc-cas', {
    ...basePayload,
    expected_credential_generation: -1,
  })
  assert.equal(invalidExplicit.ok, false)
  assert.equal(invalidExplicit.status, 400)
  assert.equal(invalidExplicit.code, 'invalid_request')

  // 6. Health failure or missing credential_generation never silently falls back to 0
  const putBeforeHealthFail = putCalls
  forceHealthResponse = { status: 503, body: { error: { code: 'kernel_busy', message: 'busy' } } }
  const healthErr = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(healthErr.ok, false)
  assert.equal(healthErr.status, 503)
  assert.equal(healthErr.code, 'kernel_busy')
  assert.equal(putCalls, putBeforeHealthFail)

  forceHealthResponse = { status: 200, body: { ok: true, ref: 'acc-cas' } }
  const missingGen = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(missingGen.ok, false)
  assert.equal(missingGen.status, 502)
  assert.equal(missingGen.code, 'invalid_health_response')
  assert.equal(putCalls, putBeforeHealthFail)
  forceHealthResponse = null

  // 6c. The kernel's health body carries its own `ok` flag, spread over the transport result: it is false for
  // an account with no credential file yet (`credential_generation: null`, compared as generation 0) and for one
  // that needs re-auth. Neither may stop the import: those are the accounts that get a credential imported.
  const putsBeforeNoCredential = putCalls
  generation = 0
  forceHealthResponse = {
    status: 200,
    body: { ok: false, ref: 'acc-cas', credential: 'missing', credential_generation: null },
  }
  const noCredential = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(noCredential.ok, true)
  assert.equal(putCalls, putsBeforeNoCredential + 1)
  assert.equal(seenExpected.at(-1), 0)
  generation = 3
  forceHealthResponse = {
    status: 200,
    body: { ok: false, ref: 'acc-cas', credential: 'reauth_required', credential_generation: 3 },
  }
  const needsReauth = await importCodexAccountCredential(target, 'acc-cas', basePayload)
  assert.equal(needsReauth.ok, true)
  assert.equal(seenExpected.at(-1), 3)
  assert.equal(needsReauth.credential_generation, 4)
  forceHealthResponse = null

  // 7. Pre-aborted signal returns immediately without hitting the socket
  const ac = new AbortController()
  ac.abort()
  const healthBeforeAbort = healthCalls
  const aborted = await importCodexAccountCredential(target, 'acc-cas', basePayload, { signal: ac.signal })
  assert.equal(aborted.ok, false)
  assert.equal(healthCalls, healthBeforeAbort)
})
