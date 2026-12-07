// Proxy latency probes must not be inflated by other work on the event loop.
// - local forwarder rows are probed one at a time (probeAll)
// - the probe path's egress check runs without spawning child processes on the main thread
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { ProxyPool, isRemoteSocksProbeRow } from '../../src/lib/vm/proxy-pool.mjs'
import { egressListeningAsync, egressRunDir, proxyEgressReadyAsync } from '../../src/lib/vm/egress.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

async function makePool(t, opts = {}) {
  const pg = await openTestDatabase({ global: true, prefix: 'kin_proxy_egress_async' })
  const pool = new ProxyPool({ db: pg.db, ...opts })
  pool.updateConfig({ enabled: false })
  t.after(async () => {
    pool.stopScheduler()
    await pool.flush()
    await pg.close()
  })
  return pool
}

test('probeAll probes local forwarder rows one at a time', async (t) => {
  const pool = await makePool(t)
  const lines = Array.from({ length: 6 }, (_, i) => `socks5h://127.0.0.1:${10801 + i}`).join('\n')
  pool.importLines(lines)
  let active = 0
  let peak = 0
  let probed = 0
  pool._probeAndApply = async (p) => {
    assert.equal(isRemoteSocksProbeRow(p), false)
    active++
    peak = Math.max(peak, active)
    await new Promise((r) => setTimeout(r, 5))
    active--
    probed++
    p.status = 'ok'
    p.last_error = null
    return { ok: true, scope: 'socks', latency_ms: 250 }
  }
  const res = await pool.probeAll({ onlyEnabled: true })
  assert.equal(res.ok, true)
  assert.equal(probed, 6)
  assert.equal(peak, 1)
})

test('probeOne awaits an async egress check and keeps its verdict', async (t) => {
  const pool = await makePool(t, {
    egressCheck: async () => ({ ok: false, reason: 'not_listening' }),
  })
  const row = pool.importLines('socks5h://127.0.0.1:10899').items[0]
  const p = pool.state.proxies.find((x) => x.id === row.id)
  pool._probeSocks = async () => ({ ok: true, latency_ms: 3 })
  pool._hostEgressVmIds = () => ['vm-x']
  const r = await pool.probeOne(p)
  assert.equal(r.ok, false)
  assert.equal(r.scope, 'egress')
  assert.equal(r.error, 'not_listening')
})

function fakeHelper(t, { exeDeleted = false, cmdlineConfig = null, listen = '127.0.0.1:12345' } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-egress-async-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const proxyId = 'px-abc123'
  const dir = egressRunDir(root, proxyId)
  fs.mkdirSync(dir, { recursive: true })
  const pid = process.pid
  fs.writeFileSync(path.join(dir, 'egress.pid'), `${pid}\n`)
  const config = path.join(dir, 'egress.json')
  fs.writeFileSync(config, JSON.stringify({ listen_tcp: listen }))
  const procRoot = path.join(root, 'proc')
  fs.mkdirSync(path.join(procRoot, String(pid)), { recursive: true })
  fs.writeFileSync(
    path.join(procRoot, String(pid), 'cmdline'),
    ['/opt/vm2api/bin/kin-egress', '-config', cmdlineConfig || config].join('\0') + '\0',
  )
  fs.symlinkSync(
    exeDeleted ? '/opt/vm2api/bin/kin-egress (deleted)' : '/opt/vm2api/bin/kin-egress',
    path.join(procRoot, String(pid), 'exe'),
  )
  return { root, proxyId, pid, procRoot }
}

const ssLine = (addr, pid) => `LISTEN 0 4096 ${addr} 0.0.0.0:* users:(("kin-egress",pid=${pid},fd=7))`

test('egressListeningAsync: owned, listening helper is ready, with no child process for the /proc checks', async (t) => {
  const h = fakeHelper(t)
  const calls = []
  const run = async (argv) => (calls.push(argv), { ok: true, stdout: ssLine('127.0.0.1:12345', h.pid) })
  const r = await egressListeningAsync(h.root, h.proxyId, 400, { runtime: 'process', procRoot: h.procRoot, run })
  assert.equal(r.ok, true)
  assert.equal(r.pid, h.pid)
  assert.equal(calls.length, 1)
  assert.deepEqual(calls[0], ['ss', '-H', '-ltnp', 'sport = :12345'])
})

test('egressListeningAsync: a helper that is not listening is not_listening', async (t) => {
  const h = fakeHelper(t)
  const run = async () => ({ ok: true, stdout: '' })
  const r = await egressListeningAsync(h.root, h.proxyId, 150, { runtime: 'process', procRoot: h.procRoot, run })
  assert.deepEqual([r.ok, r.reason], [false, 'not_listening'])
})

test('egressListeningAsync: a listener owned by another pid does not count', async (t) => {
  const h = fakeHelper(t)
  const run = async () => ({ ok: true, stdout: ssLine('127.0.0.1:12345', h.pid + 100000) })
  const r = await egressListeningAsync(h.root, h.proxyId, 150, { runtime: 'process', procRoot: h.procRoot, run })
  assert.deepEqual([r.ok, r.reason], [false, 'not_listening'])
})

test('egressListeningAsync: ss unavailable is no verdict (pending)', async (t) => {
  const h = fakeHelper(t)
  const run = async () => ({ ok: false, stdout: '', stderr: 'ss: not found' })
  const r = await egressListeningAsync(h.root, h.proxyId, 150, { runtime: 'process', procRoot: h.procRoot, run })
  assert.deepEqual([r.ok, r.pending, r.reason], [false, true, 'egress_listener_probe_unavailable'])
})

test('egressListeningAsync: a replaced binary or a foreign config is not_running', async (t) => {
  const run = async () => ({ ok: true, stdout: '' })
  const deleted = fakeHelper(t, { exeDeleted: true })
  let r = await egressListeningAsync(deleted.root, deleted.proxyId, 100, {
    runtime: 'process',
    procRoot: deleted.procRoot,
    run,
  })
  assert.deepEqual([r.ok, r.reason], [false, 'not_running'])
  const foreign = fakeHelper(t, { cmdlineConfig: '/tmp/other/egress.json' })
  r = await egressListeningAsync(foreign.root, foreign.proxyId, 100, {
    runtime: 'process',
    procRoot: foreign.procRoot,
    run,
  })
  assert.deepEqual([r.ok, r.reason], [false, 'not_running'])
  const dead = fakeHelper(t)
  r = await egressListeningAsync(dead.root, dead.proxyId, 100, {
    runtime: 'process',
    procRoot: dead.procRoot,
    run,
    alive: () => false,
  })
  assert.deepEqual([r.ok, r.reason], [false, 'not_running'])
})

test('proxyEgressReadyAsync: the local direct exit needs no helper', async () => {
  const r = await proxyEgressReadyAsync({ id: 'local', scheme: 'local', host: '', port: 0 }, '/nonexistent')
  assert.equal(r.ok, true)
})
