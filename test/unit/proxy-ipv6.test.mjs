import test from 'node:test'
import assert from 'node:assert/strict'
import net from 'node:net'
import { once } from 'node:events'
import { ProxyPool, parseSocks5Fields, parseSocks5Line } from '../../src/lib/vm/proxy-pool.mjs'
import { getDb } from '../../src/lib/db/database.mjs'
import { useGlobalTestDatabase } from '../lib/pg-test-db.mjs'
import { socksProxyUrl } from '../../src/lib/vm/socks-address.mjs'
import { boundProxyUrl } from '../../src/lib/vm/egress.mjs'
import { resolveImportProxy } from '../../src/lib/vm/proxy-resolve.mjs'
import { evaluateSlotGate } from '../../src/lib/pool/schedule-eligibility.mjs'
import { isCodexSlotReady, pickCodexSlots } from '../../src/lib/pool/codex-slot-pool.mjs'

useGlobalTestDatabase()

function makePool(t) {
  const pool = new ProxyPool({ db: getDb() })
  pool.updateConfig({ enabled: false })
  t.after(() => {
    pool.stopScheduler()
  })
  return pool
}

test('IPv6 aliases normalize and deduplicate after loading bracketed historical hosts', async (t) => {
  const pool = makePool(t)
  const first = pool.importLines('socks5h://a%3Ab:p%40%3A%2F%25@[2001:0db8:0:0:0:0:0:1]:1080')
  const id = first.items[0].id
  const full = pool.getProxyByIdWithAuth(id)
  assert.equal(full.host, '2001:db8::1')
  assert.equal(full.username, 'a:b')
  assert.equal(full.password, 'p@:/%')
  assert.equal(full.url, 'socks5://a%3Ab:p%40%3A%2F%25@[2001:db8::1]:1080')
  assert.equal(parseSocks5Line(full.url).password, full.password)
  await pool.flush()
  pool.db.prepare('UPDATE proxies SET host = ? WHERE id = ?').run('[2001:0db8::1]', id)
  pool.reload()
  assert.equal(pool.state.proxies[0].host, '2001:db8::1')
  const result = pool.importLines('', {
    fields: [{ host: '2001:db8::1', port: 1080, username: 'a:b', password: 'p@:/%' }],
  })
  assert.equal(result.added, 0)
  assert.equal(result.skip_details[0].reason, 'duplicate')
  assert.equal(socksProxyUrl(parseSocks5Fields({ host: '[::1]', port: '1080' })), 'socks5h://[::1]:1080')
})

test('bracketed IPv6 input works without changing hostname vendor credentials', () => {
  assert.equal(parseSocks5Line('[2001:db8::1]:1080:user:p:a').password, 'p:a')
  assert.equal(parseSocks5Line('user:pass@[::1]:1080').host, '::1')
  assert.equal(parseSocks5Line('abc:1080:def:abcdef').password, 'abcdef')
  assert.equal(parseSocks5Line('proxy.example:1080:user:p:a').password, 'p:a')
  for (const value of [
    '2001:db8::1:1080',
    '2001:db8:0:0:0:0:0:1:1080',
    '[::1:1080',
    '::1]:1080',
    '[127.0.0.1]:1080',
    'user:pass@::1:1080',
  ]) {
    assert.equal(parseSocks5Line(value), null, value)
  }
})

test('malformed historical IPv6 hosts cannot silently probe localhost', async (t) => {
  const pool = makePool(t)
  let connections = 0
  const sockets = new Set()
  const server = net.createServer((socket) => {
    connections += 1
    sockets.add(socket)
    socket.once('data', () => socket.write(Buffer.from([5, 0])))
    socket.on('close', () => sockets.delete(socket))
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(async () => {
    for (const socket of sockets) socket.destroy()
    await new Promise((resolve) => server.close(resolve))
  })
  const {
    items: [proxy],
  } = pool.importLines(`127.0.0.1:${server.address().port}`)
  await pool.flush()
  pool.db.prepare('UPDATE proxies SET host = ? WHERE id = ?').run('[::1', proxy.id)
  pool.reload()
  const result = await pool.probeById(proxy.id)
  assert.equal(result.probe.error, 'invalid_proxy_host')
  assert.equal(connections, 0)
})

test('IPv6 policy survives reload and preserves binding and health instead of reallocating', async (t) => {
  const pool = makePool(t)
  const {
    items: [ipv6],
  } = pool.importLines('[2001:db8::1]:1080\n127.0.0.1:1080')
  assert.equal(pool.bind(ipv6.id, 'vm-01').error, 'ipv6_disabled')
  assert.equal(pool.allocateForVm('vm-02').host, '127.0.0.1')
  assert.equal((await pool.detectGeo(ipv6.id)).error, 'ipv6_disabled')
  assert.throws(() => boundProxyUrl({ host: '::1', port: 1080 }), { code: 'ipv6_disabled' })
  pool.updateConfig({ ipv6_enabled: true })
  assert.equal(pool.bind(ipv6.id, 'vm-01').ok, true)
  const proxy = pool.state.proxies.find((p) => p.id === ipv6.id)
  Object.assign(proxy, { status: 'ok', latency_ms: 20, last_probe_at: '2026-10-01T00:00:00Z', consecutive_failures: 2 })
  const history = { status: proxy.status, last_probe_at: proxy.last_probe_at, failures: proxy.consecutive_failures }
  pool.updateConfig({ ipv6_enabled: false, disconnect_on_error: true })
  await pool.flush()
  pool.reload()
  assert.equal(pool.snapshot().config.ipv6_enabled, false)
  assert.equal(pool.getProxyForVm('vm-01'), null)
  assert.equal(pool.ensureBoundToVm('vm-01', ipv6.id), null)
  assert.equal(pool.ensureBoundToVm('vm-03', ipv6.id), null)
  assert.equal(pool.allocateForVm('vm-01'), null)
  assert.equal(pool.reportRuntimeFailure('vm-01', 'connection_closed').reason, 'ipv6_disabled')
  const result = await pool.probeById(ipv6.id)
  assert.equal(result.probe.scope, 'policy')
  assert.equal(result.proxy.blocked_reason, 'ipv6_disabled')
  assert.deepEqual(result.proxy.bound_vm_ids, ['vm-01'])
  assert.deepEqual(
    {
      status: result.proxy.status,
      last_probe_at: result.proxy.last_probe_at,
      failures: result.proxy.consecutive_failures,
    },
    history,
  )
  const vm = { id: 'vm-01', proxy: pool.getProxyByIdWithAuth(ipv6.id) }
  assert.equal(
    resolveImportProxy({ vm, proxyPool: pool, overrideUrl: 'socks5h://127.0.0.1:1080' }).reason,
    'ipv6_disabled',
  )
  assert.equal(evaluateSlotGate(vm).reason, 'ipv6_disabled')
  const codex = { ...vm, platform: 'openai', has_token: true, status: 'running' }
  assert.equal(isCodexSlotReady(codex), false)
  assert.equal(pickCodexSlots([codex], { pin: codex.id }).error, 'ipv6_disabled')
  pool.updateConfig({ ipv6_enabled: true })
  await pool.flush()
  pool.reload()
  assert.equal(pool.getProxyForVm('vm-01').id, ipv6.id)
  assert.equal(boundProxyUrl(vm.proxy), 'socks5h://[2001:db8::1]:1080')
})

test('URL-imported IPv6 probes connect only when enabled and closing cancels in-flight sockets', async (t) => {
  const pool = makePool(t)
  const sockets = new Set()
  let connections = 0
  const server = net.createServer((socket) => {
    sockets.add(socket)
    connections += 1
    socket.on('close', () => sockets.delete(socket))
    // The first probe now opens one connection for TLS and one for the DNS
    // fallback; the third connection is the intentionally pending probe.
    const respond = connections <= 2
    let buf = Buffer.alloc(0)
    let phase = 'greeting'
    socket.on('data', (chunk) => {
      if (!respond) return
      buf = Buffer.concat([buf, chunk])
      while (true) {
        if (phase === 'greeting') {
          if (buf.length < 2) return
          const need = 2 + buf[1]
          if (buf.length < need) return
          buf = buf.subarray(need)
          phase = 'request'
          socket.write(Buffer.from([5, 0]))
          continue
        }
        if (phase === 'request') {
          // ::1 is a loopback (forwarder) row, so the probe also sends CONNECT.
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
  server.listen({ host: '::1', port: 0 })
  await once(server, 'listening')
  t.after(async () => {
    for (const socket of sockets) socket.destroy()
    await new Promise((resolve) => server.close(resolve))
  })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://[::1]:${server.address().port}`)
  assert.equal((await pool.probeById(proxy.id)).probe.error, 'ipv6_disabled')
  assert.equal((await pool.probeAll()).total, 0)
  assert.equal(connections, 0)
  pool.updateConfig({ ipv6_enabled: true })
  assert.equal((await pool.probeById(proxy.id)).probe.ok, true)
  const history = pool.state.proxies[0].last_probe_at
  const connected = once(server, 'connection')
  const pending = pool.probeById(proxy.id)
  const [socket] = await connected
  const closed = once(socket, 'close')
  pool.updateConfig({ ipv6_enabled: false })
  assert.equal((await pending).probe.error, 'ipv6_disabled')
  await closed
  assert.equal(pool.state.proxies[0].status, 'ok')
  assert.equal(pool.state.proxies[0].last_probe_at, history)
  assert.equal(pool.state.proxies[0].consecutive_failures, 0)
})
