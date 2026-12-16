// Proxy latency probes must not be inflated by other work on the event loop.
// - local forwarder rows are probed one at a time (probeAll)
// - the probe path's egress check runs without spawning child processes on the main thread
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { ANTHROPIC_AUTO_MAX_AGE_MS, ProxyPool, isRemoteSocksProbeRow } from '../../src/lib/vm/proxy-pool.mjs'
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

// The proxy page's Anthropic column showed "—" on every row after a restart because answers live in
// memory only and were refreshed by hand. The scheduler now re-checks rows whose answer is missing or
// stale, one at a time.
function stubAnthropicProbe(pool, calls, at) {
  pool._probeAnthropicOnce = async (p) => {
    calls.push(p.id)
    const answer = { ok: true, latency_ms: 420, mode: 'proxy', checked_at: new Date(at()).toISOString() }
    pool._anthropicResults.set(p.id, { ...answer, endpoint: pool._anthropicEndpointKey(p) })
    return answer
  }
}

test('Anthropic stale sweep checks enabled rows without a fresh answer, once, and skips disabled rows', async (t) => {
  const pool = await makePool(t)
  const {
    items: [a, b, off],
  } = pool.importLines(
    ['socks5h://127.0.0.1:10901', 'socks5h://127.0.0.1:10902', 'socks5h://127.0.0.1:10903'].join('\n'),
  )
  pool.state.proxies.find((p) => p.id === off.id).enabled = false
  let clock = Date.parse('2026-12-09T13:00:00Z')
  const calls = []
  stubAnthropicProbe(pool, calls, () => clock)

  const first = await pool.probeAnthropicStale({ now: () => clock })
  assert.deepEqual(first, { ok: true, probed: 2 })
  assert.deepEqual(calls.sort(), [a.id, b.id].sort())
  assert.equal(pool.publicProxy(pool.state.proxies.find((p) => p.id === a.id)).anthropic.latency_ms, 420)

  calls.length = 0
  clock += ANTHROPIC_AUTO_MAX_AGE_MS - 1
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 0 })
  assert.deepEqual(calls, [])

  // Exactly at the limit counts as stale.
  clock += 1
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 2 })
})

test('Anthropic stale sweep does not overlap itself', async (t) => {
  const pool = await makePool(t)
  pool.importLines('socks5h://127.0.0.1:10911')
  let release
  pool._probeAnthropicOnce = () => new Promise((resolve) => (release = resolve))
  const running = pool.probeAnthropicStale()
  assert.deepEqual(await pool.probeAnthropicStale(), { ok: false, error: 'probe_in_progress' })
  await new Promise((resolve) => setImmediate(resolve))
  release(null)
  assert.deepEqual(await running, { ok: true, probed: 1 })
})

test('Anthropic stale sweep skips a row the IPv6 policy blocks and a row removed mid-sweep', async (t) => {
  const pool = await makePool(t)
  pool.updateConfig({ ipv6_enabled: true })
  const {
    items: [v4, v6, gone],
  } = pool.importLines(
    ['socks5h://127.0.0.1:10921', 'socks5h://[2001:db8::7]:10922', 'socks5h://127.0.0.1:10923'].join('\n'),
  )
  assert.ok(v6, 'the IPv6 row was imported while the policy allowed it')
  pool.updateConfig({ ipv6_enabled: false })
  const calls = []
  stubAnthropicProbe(pool, calls, () => Date.now())
  // The last row disappears while the first one is being checked.
  const realProbe = pool._probeAnthropicOnce
  pool._probeAnthropicOnce = async (p) => {
    const out = await realProbe(p)
    pool.state.proxies = pool.state.proxies.filter((x) => x.id !== gone.id)
    return out
  }
  assert.deepEqual(await pool.probeAnthropicStale(), { ok: true, probed: 1 })
  assert.deepEqual(calls, [v4.id])
})

test('Anthropic stale sweep goes on to the next row when one check throws', async (t) => {
  const pool = await makePool(t)
  const {
    items: [bad, good],
  } = pool.importLines(['socks5h://127.0.0.1:10941', 'socks5h://127.0.0.1:10942'].join('\n'))
  const calls = []
  const clock = Date.parse('2026-12-09T13:00:00Z')
  stubAnthropicProbe(pool, calls, () => clock)
  const ok = pool._probeAnthropicOnce
  pool._probeAnthropicOnce = async (p) => {
    if (p.id === bad.id) {
      calls.push(p.id)
      throw new Error('probe blew up')
    }
    return ok(p)
  }
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 2 })
  assert.deepEqual(calls, [bad.id, good.id])
})

test('an edited endpoint invalidates a fresh Anthropic answer, so the sweep checks it again', async (t) => {
  const pool = await makePool(t)
  const {
    items: [row],
  } = pool.importLines('socks5h://127.0.0.1:10931')
  const clock = Date.parse('2026-12-09T13:00:00Z')
  const calls = []
  stubAnthropicProbe(pool, calls, () => clock)
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 1 })
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 0 })
  // Same row id, different exit: the stored answer no longer describes it.
  pool.state.proxies.find((p) => p.id === row.id).port = 10932
  assert.deepEqual(await pool.probeAnthropicStale({ now: () => clock }), { ok: true, probed: 1 })
  assert.deepEqual(calls, [row.id, row.id])
})

test('scheduler tick runs the health probe first, then the Anthropic sweep, and still sweeps when health fails', async (t) => {
  const pool = await makePool(t)
  const order = []
  let finishHealth
  pool.probeAll = () => {
    order.push('health:start')
    return new Promise((resolve, reject) => {
      finishHealth = (fail) => {
        order.push('health:end')
        return fail ? reject(new Error('boom')) : resolve({ ok: true })
      }
    })
  }
  pool.probeAnthropicStale = async () => {
    order.push('anthropic')
    return { ok: true, probed: 0 }
  }
  pool.state.config.enabled = true
  pool.startScheduler()
  await new Promise((resolve) => setImmediate(resolve))
  assert.deepEqual(order, ['health:start'], 'the sweep waits for the health probe')
  finishHealth(false)
  await new Promise((resolve) => setImmediate(resolve))
  assert.deepEqual(order, ['health:start', 'health:end', 'anthropic'])

  // A failing health round must not starve the informational refresh.
  order.length = 0
  pool.startScheduler()
  await new Promise((resolve) => setImmediate(resolve))
  finishHealth(true)
  await new Promise((resolve) => setImmediate(resolve))
  assert.deepEqual(order, ['health:start', 'health:end', 'anthropic'])
})
