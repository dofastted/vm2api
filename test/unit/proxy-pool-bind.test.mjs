import test, { beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import net from 'node:net'
import { ProxyPool, MAX_VMS_PER_PROXY, clampBindLimit } from '../../src/lib/vm/proxy-pool.mjs'
import { reconcileProxyScheduleHold, bindVmProxy, persistVmTimezone } from '../../src/lib/vm/vm-registry.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

// ProxyPool persists to PostgreSQL; each test gets its own migrated store as the process-global one.
let testDb = null
beforeEach(async () => {
  testDb = await openTestDatabase({ global: true, prefix: 'proxy_pool_bind' })
})
afterEach(async () => {
  await testDb?.close()
  testDb = null
})

function tmpDir(prefix = 'kin-px-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

function makePool() {
  const pool = new ProxyPool({ dataDir: tmpDir() })
  pool.stopScheduler()
  return pool
}

test('proxy pool persists custom dns_primary and rejects invalid URLs without changing it', async (t) => {
  const dir = tmpDir()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const pool = new ProxyPool({ dataDir: dir })
  pool.stopScheduler()
  assert.equal(pool.updateConfig({ dns_primary: '8.8.8.8:53' }).ok, true)
  const primary = 'https://cloudflare-dns.com:8443/dns-query?key=a%2Cb'
  assert.equal(pool.updateConfig({ dns_primary: primary }).ok, true)
  for (const invalid of [
    '9.9.9.9:53',
    'http://cloudflare-dns.com/dns-query',
    'https://user@cloudflare-dns.com/dns-query',
    'https://cloudflare-dns.com/dns-query#fragment',
    'https://cloudflare-dns.com/dns-query?key=a,b',
    'https://cloudflare-dns.com:65536/dns-query',
  ]) {
    const result = pool.updateConfig({ dns_primary: invalid })
    assert.equal(result.ok, false, invalid)
    assert.equal(result.error, 'invalid_dns_primary', invalid)
    assert.equal(pool.snapshot().config.dns_primary, primary)
  }
  // Saves go to PostgreSQL asynchronously: wait for them before reading the store back.
  await pool.flush()
  const reopened = new ProxyPool({ dataDir: dir })
  reopened.stopScheduler()
  assert.equal(reopened.snapshot().config.dns_primary, primary)
})

test('DNS type suppression persists both toggle states and rejects non-booleans', async (t) => {
  const dir = tmpDir()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const pool = new ProxyPool({ dataDir: dir })
  pool.stopScheduler()
  assert.equal(pool.snapshot().config.dns_disable_svcb_https, false)
  assert.equal(pool.updateConfig({ dns_disable_svcb_https: true }).ok, true)
  for (const value of ['false', 1, null, [], {}]) {
    const result = pool.updateConfig({ dns_disable_svcb_https: value, dns_primary: '8.8.8.8:53' })
    assert.equal(result.error, 'invalid_dns_disable_svcb_https')
    assert.equal(pool.snapshot().config.dns_disable_svcb_https, true)
    assert.equal(pool.snapshot().config.dns_primary, 'auto')
  }
  await pool.flush()
  const reopened = new ProxyPool({ dataDir: dir })
  reopened.stopScheduler()
  assert.equal(reopened.snapshot().config.dns_disable_svcb_https, true)
  assert.equal(reopened.updateConfig({ dns_disable_svcb_https: false }).ok, true)
  await reopened.flush()
  const disabled = new ProxyPool({ dataDir: dir })
  disabled.stopScheduler()
  assert.equal(disabled.snapshot().config.dns_disable_svcb_https, false)
})

test('clampBindLimit defaults to 5 and stays in 1..32', () => {
  assert.equal(clampBindLimit(undefined), MAX_VMS_PER_PROXY)
  assert.equal(clampBindLimit(5), 5)
  assert.equal(clampBindLimit(1), 1)
  assert.equal(clampBindLimit(32), 32)
  assert.equal(clampBindLimit(0), 1)
  assert.equal(clampBindLimit(99), 32)
  assert.equal(clampBindLimit('x'), MAX_VMS_PER_PROXY)
})

test('bind_limit defaults to 5 and is configurable', () => {
  const pool = makePool()
  pool.importLines('10.0.0.1:1080')
  const id = pool.snapshot().proxies[0].id
  assert.equal(pool.bindLimit(), 5)
  assert.equal(pool.snapshot().config.bind_limit, 5)
  for (let i = 1; i <= 5; i++) {
    const r = pool.bind(id, `vm-0${i}`)
    assert.equal(r.ok, true, `bind vm-0${i}`)
  }
  const full = pool.bind(id, 'vm-06')
  assert.equal(full.ok, false)
  assert.equal(full.error, 'proxy_bind_limit')
  assert.equal(full.max, 5)

  const cfg = pool.updateConfig({ bind_limit: 2 })
  pool.stopScheduler()
  assert.equal(cfg.ok, true)
  assert.equal(pool.bindLimit(), 2)
  assert.equal(pool.snapshot().proxies[0].bind_limit, 2)
  assert.equal(pool.snapshot().totals.bind_limit, 2)
  // existing binds stay; new binds still rejected at the new cap
  assert.equal(pool.snapshot().proxies[0].bound_count, 5)
  assert.equal(pool.bind(id, 'vm-07').ok, false)

  pool.unbind(id)
  assert.equal(pool.bind(id, 'vm-01').ok, true)
  assert.equal(pool.bind(id, 'vm-02').ok, true)
  assert.equal(pool.bind(id, 'vm-03').ok, false)
  assert.equal(pool.bind(id, 'vm-03').max, 2)
})

test('remove deletes a proxy and updateConfig rejects bad bind_limit', () => {
  const pool = makePool()
  pool.importLines('10.0.0.2:1080')
  const id = pool.snapshot().proxies[0].id
  const removed = pool.remove(id)
  assert.equal(removed.ok, true)
  assert.equal(pool.snapshot().proxies.length, 0)
  assert.equal(pool.updateConfig({ bind_limit: 0 }).ok, false)
  assert.equal(pool.updateConfig({ bind_limit: 33 }).ok, false)
  pool.stopScheduler()
})

// A 127.0.0.1 row is a local forwarder: the probe sends CONNECT after the
// greeting and needs a bound-address reply, not just 0x05 0x00. Greeting and
// CONNECT can arrive in one chunk, so parse by length instead of per write.
function answerSocks(socket) {
  let buf = Buffer.alloc(0)
  let phase = 'greeting'
  socket.on('error', () => {})
  socket.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk])
    while (true) {
      if (phase === 'greeting') {
        if (buf.length < 2) return
        const need = 2 + buf[1]
        if (buf.length < need) return
        buf = buf.subarray(need)
        socket.write(Buffer.from([0x05, 0x00]))
        phase = 'request'
        continue
      }
      if (phase === 'request') {
        if (buf.length < 10) return
        const port = (buf[8] << 8) | buf[9]
        buf = buf.subarray(10)
        socket.write(Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
        if (port === 53) {
          phase = 'tunnel'
          continue
        }
        phase = 'closed'
        socket.end()
        return
      }
      if (phase === 'tunnel') {
        if (buf.length < 2) return
        const need = 2 + buf.readUInt16BE(0)
        if (buf.length < need) return
        const query = buf.subarray(2, need)
        buf = buf.subarray(need)
        const response = Buffer.from(query)
        response[2] |= 0x80
        const frame = Buffer.alloc(2 + response.length)
        frame.writeUInt16BE(response.length, 0)
        response.copy(frame, 2)
        socket.write(frame)
        continue
      }
      return
    }
  })
}

async function listenSocks() {
  const server = net.createServer((socket) => answerSocks(socket))
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  return { server, host: addr.address, port: addr.port }
}

test('unbound proxy probes do not check or repair unused egress networks', async (t) => {
  const socks = await listenSocks()
  const dir = tmpDir()
  let checks = 0
  let repairs = 0
  const pool = new ProxyPool({
    dataDir: dir,
    egressCheck: () => {
      checks += 1
      return { ok: false, reason: 'not_running' }
    },
    repairEgress: () => {
      repairs += 1
      throw new Error('all predefined address pools have been fully subnetted')
    },
  })
  pool.stopScheduler()
  t.after(() => {
    pool.stopScheduler()
    socks.server.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  pool.importLines(`${socks.host}:${socks.port}`)
  const id = pool.snapshot().proxies[0].id

  for (let i = 0; i < 2; i++) {
    const batch = await pool.probeAll()
    assert.equal(batch.results[0].ok, true)
    const { probe } = await pool.probeById(id)
    assert.equal(probe.ok, true)
    assert.equal(probe.scope, 'socks')
  }
  assert.equal(checks, 0)
  assert.equal(repairs, 0)
  assert.equal(pool.snapshot().proxies[0].last_error, null)
})

test('probeOne marks egress_down after SOCKS greeting if helper is dead', async () => {
  const socks = await listenSocks()
  const pool = new ProxyPool({
    dataDir: tmpDir(),
    egressCheck: () => ({ ok: false, reason: 'not_running' }),
  })
  pool.stopScheduler()
  try {
    pool.importLines(`${socks.host}:${socks.port}`)
    pool.bind(pool.snapshot().proxies[0].id, 'vm-01')
    const result = await pool.probeOne(pool.state.proxies[0])
    assert.equal(result.ok, false)
    assert.equal(result.error, 'not_running')
  } finally {
    pool.stopScheduler()
    socks.server.close()
  }
})

test('probeOne repairs egress then passes', async () => {
  const socks = await listenSocks()
  let healthy = false
  const pool = new ProxyPool({
    dataDir: tmpDir(),
    egressCheck: () => ({ ok: healthy }),
    repairEgress: () => {
      healthy = true
    },
  })
  pool.stopScheduler()
  try {
    pool.importLines(`${socks.host}:${socks.port}`)
    pool.bind(pool.snapshot().proxies[0].id, 'vm-01')
    const result = await pool.probeOne(pool.state.proxies[0])
    assert.equal(result.ok, true)
    assert.equal(healthy, true)

    // Legacy records may only carry the single-slot field.
    pool.state.proxies[0].bound_vm_ids = []
    healthy = false
    const legacy = await pool.probeOne(pool.state.proxies[0])
    assert.equal(legacy.ok, true)
    assert.equal(healthy, true)
  } finally {
    pool.stopScheduler()
    socks.server.close()
  }
})

test('startScheduler immediately repairs enabled egress', async () => {
  const socks = await listenSocks()
  let healthy = false
  let repairs = 0
  const pool = new ProxyPool({
    dataDir: tmpDir(),
    egressCheck: () => ({ ok: healthy, reason: healthy ? null : 'not_running' }),
    repairEgress: () => {
      repairs += 1
      healthy = true
    },
  })
  try {
    pool.importLines(`${socks.host}:${socks.port}`)
    pool.bind(pool.snapshot().proxies[0].id, 'vm-01')
    pool.startScheduler()
    const deadline = Date.now() + 1000
    while (!healthy && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 10))
    assert.equal(healthy, true)
    assert.equal(repairs, 1)
  } finally {
    pool.stopScheduler()
    socks.server.close()
  }
})

test('egress_down does not mark a live SOCKS proxy dead', async () => {
  const socks = await listenSocks()
  const pool = new ProxyPool({
    dataDir: tmpDir(),
    egressCheck: () => ({ ok: false, reason: 'not_running' }),
  })
  pool.stopScheduler()
  try {
    pool.importLines(`${socks.host}:${socks.port}`)
    const id = pool.snapshot().proxies[0].id
    pool.bind(id, 'vm-01')
    await pool.probeById(id)
    await pool.probeById(id)
    const p = pool.snapshot().proxies[0]
    assert.equal(p.enabled, true)
    assert.equal(p.status, 'ok')
    assert.match(String(p.last_error), /egress_down/)
  } finally {
    pool.stopScheduler()
    socks.server.close()
  }
})

function holdFixture(t) {
  const root = tmpDir()
  const vms = path.join(root, 'vms')
  fs.mkdirSync(vms)
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  return {
    root,
    save: (record) => fs.writeFileSync(path.join(vms, `${record.id}.json`), JSON.stringify(record)),
    get: (id) => JSON.parse(fs.readFileSync(path.join(vms, `${id}.json`), 'utf8')),
    held: (id, detail) => ({
      id,
      status: 'running',
      schedulable: false,
      proxy: { id: 'proxy-b' },
      schedule_hold: { reason: 'proxy_cooldown', detail, at: new Date().toISOString() },
    }),
  }
}

for (const [label, message] of [
  ['a probe failure', 'proxy_probe_failed:proxy_auth_failed'],
  ['an egress outage', 'egress_down'],
  ['a legacy marker', 'slot stopped |proxy=proxy-a'],
]) {
  test(`a stale ${label} hold from a previous binding is lifted by the current proxy (#1395)`, (t) => {
    const f = holdFixture(t)
    // The hold was written while the slot was bound to proxy-a; it is on proxy-b now.
    f.save(f.held('vm-rebound', { tag: 'proxy-a', message }))
    reconcileProxyScheduleHold(f.root, 'vm-rebound', 'proxy-b')
    const after = f.get('vm-rebound')
    assert.equal(after.schedule_hold, undefined, `${message} must not outlive its proxy`)
    assert.equal(after.schedulable, true)
  })
}

test('a stale proxy hold survives when it was manual or belongs to another reason (#1395)', (t) => {
  const f = holdFixture(t)
  // Manual intent is not a probe verdict, so no probe may lift it.
  f.save(f.held('vm-manual', { tag: 'proxy-a', message: 'proxy_manually_disabled' }))
  reconcileProxyScheduleHold(f.root, 'vm-manual', 'proxy-b')
  assert.equal(f.get('vm-manual').schedule_hold?.detail.message, 'proxy_manually_disabled')
  assert.equal(f.get('vm-manual').schedulable, false)

  // A hold owned by another subsystem stays untouched.
  f.save({
    id: 'vm-maint',
    status: 'running',
    schedulable: false,
    proxy: { id: 'proxy-b' },
    schedule_hold: { reason: 'maintenance', detail: { tag: 'migration:1' }, at: new Date().toISOString() },
  })
  reconcileProxyScheduleHold(f.root, 'vm-maint', 'proxy-b')
  assert.equal(f.get('vm-maint').schedule_hold?.reason, 'maintenance')

  // An unrecognised automatic message is not assumed liftable either.
  f.save(f.held('vm-opaque', { tag: 'proxy-a', message: 'something_else' }))
  reconcileProxyScheduleHold(f.root, 'vm-opaque', 'proxy-b')
  assert.equal(f.get('vm-opaque').schedule_hold?.detail.message, 'something_else')
})

test('a hold left by a previous proxy is retagged when the current one also fails (#1395)', (t) => {
  const f = holdFixture(t)
  f.save(f.held('vm-failing', { tag: 'proxy-a', message: 'proxy_probe_failed:proxy_auth_failed' }))
  reconcileProxyScheduleHold(f.root, 'vm-failing', 'proxy-b', 'proxy_probe_failed:not_listening')
  const hold = f.get('vm-failing').schedule_hold
  assert.equal(hold.detail.tag, 'proxy-b', 'the hold must describe the binding it now applies to')
  assert.equal(hold.detail.message, 'proxy_probe_failed:not_listening')
  assert.equal(f.get('vm-failing').schedulable, false)
})

test('a failed host helper only restricts its local consumers and healthy probes clear persisted holds', async (t) => {
  const a = await listenSocks()
  const b = await listenSocks()
  const root = tmpDir()
  const vms = path.join(root, 'vms')
  fs.mkdirSync(vms)
  t.after(() => {
    a.server.close()
    b.server.close()
    fs.rmSync(root, { recursive: true, force: true })
  })
  let aHealthy = false
  let observationPending = false
  const pool = new ProxyPool({
    dataDir: path.join(root, 'data'),
    usesHostEgress: (vmId) => vmId !== 'vm-remote' && vmId !== 'vm-codex',
    egressCheck: (p) => ({
      ok: p.port !== a.port || aHealthy,
      pending: p.port === a.port && observationPending,
      reason: observationPending ? 'egress_listener_probe_unavailable' : 'not_listening',
    }),
    onDisableVm: (id, reason, proxyId) => reconcileProxyScheduleHold(root, id, proxyId, reason),
    onEnableVm: (id, _reason, proxyId) => reconcileProxyScheduleHold(root, id, proxyId),
  })
  const tracked = ['vm-local', 'vm-remote', 'vm-codex', 'vm-off', 'vm-maintenance', 'vm-healthy']
  const [broken, healthy] = pool.importLines(`${a.host}:${a.port}\n${b.host}:${b.port}`).items.map((p) => p.id)
  const save = (id, record) => fs.writeFileSync(path.join(vms, `${id}.json`), JSON.stringify(record))
  const get = (id) => JSON.parse(fs.readFileSync(path.join(vms, `${id}.json`), 'utf8'))
  for (const id of tracked) {
    const proxyId = id === 'vm-healthy' ? healthy : broken
    assert.equal(pool.bind(proxyId, id).ok, true)
    save(id, {
      id,
      status: 'running',
      schedulable: true,
      proxy: { id: proxyId },
      ...(id === 'vm-off' ? { schedulable: false, schedule_off: true } : {}),
      ...(id === 'vm-maintenance' ? { schedulable: false, schedule_hold: { reason: 'maintenance' } } : {}),
    })
  }
  const outage = await pool.probeAll()
  assert.equal(outage.results.find((p) => p.id === broken).scope, 'egress')
  assert.equal(outage.results.find((p) => p.id === healthy).ok, true)
  assert.equal(get('vm-local').schedule_hold?.detail.tag, broken)
  assert.equal(get('vm-local').schedulable, false)
  for (const id of ['vm-healthy', 'vm-remote', 'vm-codex']) assert.equal(get(id).schedulable, true, id)
  assert.equal(get('vm-maintenance').schedule_hold.reason, 'maintenance')

  // SOCKS recovered, but a broken host helper must not leave independent slots parked.
  const row = pool.state.proxies.find((p) => p.id === broken)
  pool._applyProbeResult(row, { ok: false, scope: 'socks', error: 'connection_refused' })
  pool._applyProbeResult(row, { ok: false, scope: 'socks', error: 'connection_refused' })
  assert.equal(get('vm-remote').schedulable, false)
  assert.equal((await pool.probeById(broken)).probe.scope, 'egress')
  assert.equal(row.enabled, true)
  assert.equal(get('vm-local').schedulable, false)
  for (const id of ['vm-remote', 'vm-codex']) assert.equal(get(id).schedulable, true, id)

  observationPending = true
  const hold = get('vm-local').schedule_hold
  assert.equal((await pool.probeById(broken)).probe.scope, 'pending')
  assert.deepEqual(get('vm-local').schedule_hold, hold)
  observationPending = false

  aHealthy = true
  // Reproduce the production mismatch: proxy healthy, restriction persisted on disk.
  row.last_error = null
  assert.equal(row.status, 'ok')
  for (let i = 0; i < 2; i += 1) assert.equal((await pool.probeById(broken)).probe.ok, true)
  assert.equal(get('vm-local').schedule_hold, undefined)
  assert.equal(get('vm-local').schedulable, true)
  assert.equal(get('vm-off').schedule_hold, undefined)
  assert.equal(get('vm-off').schedulable, false)
  assert.equal(get('vm-maintenance').schedule_hold.reason, 'maintenance')
})

test('a probe fault does not abort healthy exits or manufacture a failed observation', async (t) => {
  const a = await listenSocks()
  const b = await listenSocks()
  const dir = tmpDir()
  t.after(() => {
    a.server.close()
    b.server.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const pool = new ProxyPool({
    dataDir: dir,
    egressCheck: (p) => {
      if (p.port === a.port) throw new Error('internal probe failure')
      return { ok: true }
    },
  })
  const [faulted, healthy] = pool.importLines(`${a.host}:${a.port}\n${b.host}:${b.port}`).items.map((p) => p.id)
  pool.bind(faulted, 'vm-a')
  pool.bind(healthy, 'vm-b')
  const { results } = await pool.probeAll()
  const failed = results.find((p) => p.id === faulted)
  assert.equal(failed.scope, 'pending')
  assert.equal(failed.error, 'proxy_probe_internal_error')
  assert.equal(pool.snapshot().proxies.find((p) => p.id === faulted).consecutive_failures, 0)
  assert.equal(results.find((p) => p.id === healthy).ok, true)
})

test('a manual disable wins against an in-flight successful probe', async (t) => {
  const dir = tmpDir()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  let resumeCount = 0
  const pool = new ProxyPool({
    dataDir: dir,
    onEnableVm: () => {
      resumeCount += 1
    },
  })
  const [{ id }] = pool.importLines('192.0.2.5:1080').items
  pool.bind(id, 'vm-a')
  const result = Promise.withResolvers()
  pool.probeOne = () => result.promise
  const probing = pool.probeById(id)
  pool.setEnabled(id, false)
  result.resolve({ ok: true, scope: 'socks', latency_ms: 1 })
  assert.equal((await probing).probe.error, 'probe_superseded')
  await pool.probeById(id)
  assert.equal(resumeCount, 0)
  assert.equal(pool.snapshot().proxies[0].enabled, false)
  assert.equal(pool.snapshot().proxies[0].status, 'dead')
})

test('TCP connect without a SOCKS5 reply is not healthy', async () => {
  const server = net.createServer((socket) => socket.destroy())
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  const pool = new ProxyPool({ dataDir: tmpDir() })
  pool.stopScheduler()
  try {
    pool.importLines(`${addr.address}:${addr.port}`)
    const row = pool.state.proxies[0]
    const result = await pool._probeSocks(row)
    assert.equal(result.ok, false)
    assert.equal(result.error, 'not_socks5：请填写 SOCKS5 端口')
    pool._applyProbeResult(row, { ...result, scope: 'socks' })
    assert.equal(row.status, 'fail')
    assert.equal(row.last_error, 'not_socks5：请填写 SOCKS5 端口')
  } finally {
    pool.stopScheduler()
    server.close()
  }
})

test('silent TCP accept is not_socks5 instead of a healthy timeout', async () => {
  const server = net.createServer(() => {})
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  const pool = new ProxyPool({ dataDir: tmpDir() })
  pool.stopScheduler()
  pool.state.config.probe_timeout_ms = 200
  try {
    pool.importLines(`${addr.address}:${addr.port}`)
    const started = Date.now()
    const result = await pool.probeOne(pool.state.proxies[0])
    assert.equal(result.ok, false)
    assert.equal(result.scope, 'socks')
    assert.equal(result.error, 'not_socks5：请填写 SOCKS5 端口')
    assert.ok(Date.now() - started < 1500)
  } finally {
    pool.stopScheduler()
    server.close()
  }
})

test('HTTP banner is not_socks5', async () => {
  const server = net.createServer((socket) => {
    socket.write('HTTP/1.1 400 Bad Request\r\n\r\n')
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  const pool = new ProxyPool({ dataDir: tmpDir() })
  pool.stopScheduler()
  try {
    pool.importLines(`${addr.address}:${addr.port}`)
    const result = await pool._probeSocks(pool.state.proxies[0])
    assert.equal(result.ok, false)
    assert.equal(result.error, 'not_socks5：请填写 SOCKS5 端口')
  } finally {
    pool.stopScheduler()
    server.close()
  }
})

test('a SOCKS reply with a wrong version byte or an unsupported method is not_socks5, each rule on its own', async () => {
  // One byte pair per rule: [0x04, 0x00] breaks only the version check
  // (the method byte alone would be acceptable), [0x05, 0x01] breaks only the
  // method check (the version byte alone would be acceptable).
  for (const reply of [Buffer.from([0x04, 0x00]), Buffer.from([0x05, 0x01])]) {
    const server = net.createServer((socket) => {
      socket.on('error', () => {})
      socket.on('data', () => socket.write(reply))
    })
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    const addr = server.address()
    const pool = new ProxyPool({ dataDir: tmpDir() })
    pool.stopScheduler()
    pool.state.config.probe_timeout_ms = 300
    try {
      pool.importLines(`${addr.address}:${addr.port}`)
      const result = await pool._probeSocks(pool.state.proxies[0])
      assert.equal(result.ok, false, `reply ${reply.toString('hex')}`)
      assert.equal(result.error, 'not_socks5：请填写 SOCKS5 端口', `reply ${reply.toString('hex')}`)
    } finally {
      pool.stopScheduler()
      server.close()
    }
  }
})

test('split SOCKS5 method reply still counts as healthy', async () => {
  let releaseSecond
  const firstHandled = new Promise((resolve) => {
    releaseSecond = resolve
  })
  const server = net.createServer((socket) => {
    let buf = Buffer.alloc(0)
    let phase = 'greeting'
    socket.on('error', () => {})
    socket.write(Buffer.from([0x05]))
    firstHandled.then(() => {
      if (!socket.destroyed) socket.write(Buffer.from([0x00]))
    })
    socket.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk])
      while (true) {
        if (phase === 'greeting') {
          if (buf.length < 2) return
          const need = 2 + buf[1]
          if (buf.length < need) return
          buf = buf.subarray(need)
          phase = 'request'
          continue
        }
        if (phase === 'request') {
          if (buf.length < 10) return
          const port = (buf[8] << 8) | buf[9]
          buf = buf.subarray(10)
          socket.write(Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
          if (port === 53) {
            phase = 'tunnel'
            continue
          }
          phase = 'closed'
          socket.end()
          return
        }
        if (phase === 'tunnel') {
          if (buf.length < 2) return
          const need = 2 + buf.readUInt16BE(0)
          if (buf.length < need) return
          const query = buf.subarray(2, need)
          buf = buf.subarray(need)
          const response = Buffer.from(query)
          response[2] |= 0x80
          const frame = Buffer.alloc(2 + response.length)
          frame.writeUInt16BE(response.length, 0)
          response.copy(frame, 2)
          socket.write(frame)
          continue
        }
        return
      }
    })
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  const chunks = []
  const pool = new ProxyPool({ dataDir: tmpDir() })
  const connect = net.connect
  net.connect = (...args) => {
    const socket = connect.apply(net, args)
    const on = socket.on.bind(socket)
    socket.on = (event, listener) => {
      if (event !== 'data') return on(event, listener)
      return on(event, (data) => {
        chunks.push(data.length)
        const result = listener(data)
        if (chunks.length === 1) releaseSecond()
        return result
      })
    }
    return socket
  }
  pool.stopScheduler()
  try {
    pool.importLines(`${addr.address}:${addr.port}`)
    const result = await pool._probeSocks(pool.state.proxies[0])
    // 0x05 and 0x00 arrive as two 1-byte reads and must be merged before the
    // method is decided.
    assert.deepEqual(chunks.slice(0, 2), [1, 1])
    assert.equal(result.ok, true)
    assert.equal(result.error, null)
  } finally {
    net.connect = connect
    pool.stopScheduler()
    server.close()
  }
})
test('probeAll resurrects a probe-killed proxy', async () => {
  const socks = await listenSocks()
  const pool = new ProxyPool({ dataDir: tmpDir() })
  pool.stopScheduler()
  try {
    pool.importLines(`${socks.host}:${socks.port}`)
    const p = pool.state.proxies[0]
    p.enabled = false
    p.status = 'dead'
    p.last_error = 'connection_closed'
    p.consecutive_failures = 2
    const report = await pool.probeAll()
    assert.equal(report.ok, true)
    assert.equal(pool.state.proxies[0].enabled, true)
    assert.equal(pool.state.proxies[0].status, 'ok')
  } finally {
    pool.stopScheduler()
    socks.server.close()
  }
})

test('ensureLocal adds a single local egress row', () => {
  const pool = makePool()
  const first = pool.ensureLocal()
  const second = pool.ensureLocal()
  assert.equal(first.ok, true)
  assert.equal(first.created, true)
  assert.equal(first.proxy.kind, 'local')
  assert.equal(first.proxy.id, 'px-local')
  assert.equal(second.created, false)
  assert.equal(pool.snapshot().proxies.filter((p) => p.kind === 'local').length, 1)
  const bound = pool.bind('px-local', 'vm-01')
  assert.equal(bound.ok, true)
  const auth = pool.getProxyForVm('vm-01')
  assert.equal(auth.scheme, 'local')
  assert.equal(auth.url, '')
})

test('local egress probe stays direct when kin-egress is down', async () => {
  const disabled = []
  const pool = new ProxyPool({
    dataDir: tmpDir(),
    egressCheck: () => ({ ok: false, reason: 'local_network_missing' }),
    onDisableVm: (vmId) => disabled.push(vmId),
  })
  pool.stopScheduler()
  pool.ensureLocal()
  pool.bind('px-local', 'vm-01')
  const row = pool.state.proxies.find((p) => p.id === 'px-local')
  const result = await pool.probeOne(row)
  assert.equal(result.ok, true)
  assert.equal(result.scope, 'local')
  assert.equal(result.mode, 'direct')
  pool._applyProbeResult(row, result)
  assert.equal(row.status, 'ok')
  assert.equal(row.enabled, true)
  assert.equal(disabled.length, 0)
})

test('the SVCB/HTTPS override lives on each proxy and the pool switch applies it in bulk', async (t) => {
  const dir = tmpDir()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const pool = new ProxyPool({ dataDir: dir })
  pool.stopScheduler()
  pool.ensureLocal()
  pool.importLines('10.0.0.1:1080\n10.0.0.2:1080')
  const [a, b] = pool.snapshot().proxies.filter((p) => p.id !== 'px-local')

  // Default is off, and the pool switch writes through to every eligible row.
  assert.equal(a.dns_disable_svcb_https, false)
  const on = pool.setDnsDisableSvcbHttpsAll(true)
  assert.equal(on.ok, true)
  assert.deepEqual(on.changed.sort(), [a.id, b.id].sort())
  // The local row has no helper of its own, so it is not eligible.
  assert.equal(on.eligible, 2)
  assert.equal(pool.state.proxies.find((p) => p.id === 'px-local').dns_disable_svcb_https, undefined)
  for (const p of pool.snapshot().proxies.filter((p) => p.id !== 'px-local')) {
    assert.equal(p.dns_disable_svcb_https, true)
  }

  // A second apply of the same value flips nothing: the caller must not reload
  // helpers that already carry it.
  assert.deepEqual(pool.setDnsDisableSvcbHttpsAll(true).changed, [])
  assert.equal(pool.setDnsDisableSvcbHttpsAll('true').error, 'invalid_dns_disable_svcb_https')

  // startProxyEgress reads the trimmed shape, so the field has to survive it.
  assert.equal(pool.getProxyByIdWithAuth(a.id).dns_disable_svcb_https, true)

  // One proxy can differ from the pool.
  const off = pool.update(a.id, { dns_disable_svcb_https: false })
  assert.equal(off.ok, true)
  assert.equal(off.dns_disable_svcb_https_changed, true)
  assert.equal(off.connection_changed, false)
  assert.equal(off.proxy.dns_disable_svcb_https, false)
  assert.equal(pool.getProxyByIdWithAuth(a.id).dns_disable_svcb_https, false)
  assert.equal(pool.getProxyByIdWithAuth(b.id).dns_disable_svcb_https, true)
  // Setting the value it already has is still ok, just not a change.
  assert.equal(pool.update(a.id, { dns_disable_svcb_https: false }).dns_disable_svcb_https_changed, false)
  assert.equal(pool.update(a.id, { dns_disable_svcb_https: 1 }).error, 'invalid_dns_disable_svcb_https')
  assert.equal(pool.update('px-local', { dns_disable_svcb_https: true }).error, 'dns_disable_svcb_https_unsupported')

  // A connection edit must carry the switch through the rebuilt record.
  const moved = pool.update(b.id, { host: '10.0.0.9', port: 1081 })
  assert.equal(moved.ok, true)
  assert.equal(moved.connection_changed, true)
  assert.equal(moved.proxy.dns_disable_svcb_https, true)

  // The pool key is the default for rows added later.
  pool.importLines('10.0.0.3:1080')
  const added = pool.snapshot().proxies.find((p) => p.host === '10.0.0.3')
  assert.equal(added.dns_disable_svcb_https, true)

  await pool.flush()
  const reopened = new ProxyPool({ dataDir: dir })
  reopened.stopScheduler()
  assert.equal(reopened.getProxyByIdWithAuth(a.id).dns_disable_svcb_https, false)
  assert.equal(reopened.getProxyByIdWithAuth(b.id).dns_disable_svcb_https, true)
})

test('the pool-level config switch reports which proxies it flipped', (t) => {
  const dir = tmpDir()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const pool = new ProxyPool({ dataDir: dir })
  pool.stopScheduler()
  pool.importLines('10.0.0.1:1080\n10.0.0.2:1080')
  const ids = pool
    .snapshot()
    .proxies.map((p) => p.id)
    .sort()

  const result = pool.updateConfig({ dns_disable_svcb_https: true })
  assert.equal(result.ok, true)
  assert.equal(result.config.dns_disable_svcb_https, true)
  assert.deepEqual([...result.dns_disable_svcb_https_changed].sort(), ids)
  for (const p of pool.snapshot().proxies) assert.equal(p.dns_disable_svcb_https, true)

  // An unrelated config key touches no proxy.
  const other = pool.updateConfig({ probe_interval_min: 30 })
  assert.deepEqual(other.dns_disable_svcb_https_changed, [])
})

test('re-binding lifts a stale hold without waiting for the next probe (#1395)', (t) => {
  const f = holdFixture(t)
  // Held while bound to proxy-a and still bound to it. The operator now moves
  // the slot onto a proxy that was already healthy, so no probe transition is
  // coming to notice the hold -- only the next scheduled probe would, up to a
  // full probe interval later.
  f.save({
    id: 'vm-rebind',
    status: 'running',
    schedulable: false,
    proxy: { id: 'proxy-a' },
    schedule_hold: {
      reason: 'proxy_cooldown',
      detail: { tag: 'proxy-a', message: 'proxy_probe_failed:proxy_auth_failed' },
      at: new Date().toISOString(),
    },
  })
  const summary = bindVmProxy(f.root, 'vm-rebind', { id: 'proxy-b', host: '10.0.0.2', port: 1080 })
  const after = f.get('vm-rebind')
  assert.equal(after.proxy.id, 'proxy-b')
  assert.equal(after.schedule_hold, undefined, 'the previous proxy must not keep holding the slot')
  assert.equal(after.schedulable, true)
  assert.equal(summary.schedulable, true, 'the summary the bind returns must already reflect the lift')
})

test('re-binding preserves a manual proxy hold and another subsystem hold (#1395)', (t) => {
  const f = holdFixture(t)
  const bind = (id) => bindVmProxy(f.root, id, { id: 'proxy-b', host: '10.0.0.2', port: 1080 })

  // Manual intent is an operator decision, not a stale probe verdict.
  f.save({
    id: 'vm-manual',
    status: 'running',
    schedulable: false,
    proxy: { id: 'proxy-a' },
    schedule_hold: {
      reason: 'proxy_cooldown',
      detail: { tag: 'proxy-a', message: 'proxy_manually_disabled' },
      at: new Date().toISOString(),
    },
  })
  bind('vm-manual')
  assert.equal(f.get('vm-manual').schedule_hold?.detail.message, 'proxy_manually_disabled')
  assert.equal(f.get('vm-manual').schedulable, false)

  // A hold owned by another subsystem is not a proxy verdict either.
  f.save({
    id: 'vm-maint',
    status: 'running',
    schedulable: false,
    proxy: { id: 'proxy-a' },
    schedule_hold: { reason: 'maintenance', detail: { tag: 'migration:1' }, at: new Date().toISOString() },
  })
  bind('vm-maint')
  assert.equal(f.get('vm-maint').schedule_hold?.reason, 'maintenance')
  assert.equal(f.get('vm-maint').schedulable, false)
})

test('bindVmProxy and persistVmTimezone preserve 0600 file permissions (A3)', (t) => {
  const f = holdFixture(t)
  f.save({ id: 'vm-perm', status: 'running', schedulable: true })
  const file = path.join(f.root, 'vms', 'vm-perm.json')
  fs.chmodSync(file, 0o644)

  bindVmProxy(f.root, 'vm-perm', {
    id: 'proxy-sec',
    host: '10.0.0.9',
    port: 1080,
    username: 'u',
    password: 'secret-proxy-password',
  })
  if (process.platform !== 'win32') {
    assert.equal(fs.statSync(file).mode & 0o777, 0o600, 'bindVmProxy must write vm.json with 0600 mode')
  }

  fs.chmodSync(file, 0o644)
  persistVmTimezone(f.root, 'vm-perm', 'UTC', { source: 'manual' })
  if (process.platform !== 'win32') {
    assert.equal(fs.statSync(file).mode & 0o777, 0o600, 'persistVmTimezone must write vm.json with 0600 mode')
  }
})
