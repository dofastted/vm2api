import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import { once } from 'node:events'
import tls from 'node:tls'
import { fileURLToPath } from 'node:url'
import { ProxyPool, isLocalForwarderHost } from '../../src/lib/vm/proxy-pool.mjs'
import { createNodeEgressSocks } from '../../src/lib/cluster/node-egress-socks.mjs'
import { ANTHROPIC_PROBE_TARGET, probeAnthropicThroughProxy } from '../../src/lib/vm/proxy-anthropic-probe.mjs'
import { openDatabase, closeDatabase } from '../../src/lib/db/database.mjs'

/**
 * A row on 127.0.0.1 is a local forwarder: its listener stays up while the node
 * behind it dies, so the probe must CONNECT a real target instead of stopping
 * at the SOCKS5 greeting.
 */
const CONNECT_OK = Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
const CONNECT_REFUSED = Buffer.from([5, 5, 0, 1, 0, 0, 0, 0, 0, 0])
const TLS_FIXTURE_DIR = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  '../../../..',
  'test',
  'fixtures',
  'tls',
)
const TLS_CERT = fs.readFileSync(path.join(TLS_FIXTURE_DIR, 'localhost-cert.pem'))

function closeServer(t, server) {
  const sockets = new Set()
  server.on('connection', (socket) => {
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
  })
  t.after(() => {
    for (const socket of sockets) socket.destroy()
    return new Promise((resolve) => server.close(resolve))
  })
}

function makePool(t, options = {}) {
  const pool = new ProxyPool({ db: openDatabase({ dbPath: ':memory:' }), ...options })
  pool.updateConfig({ enabled: false })
  t.after(() => {
    pool.stopScheduler()
    closeDatabase()
  })
  return pool
}

/** One SOCKS5 request: IPv4 (ATYP 1) or domain (ATYP 3). null until the whole frame is buffered. */
function parseSocksRequest(buf) {
  if (buf.length < 5) return null
  const atyp = buf[3]
  let hostEnd
  let host
  if (atyp === 0x01) {
    if (buf.length < 10) return null
    host = [...buf.subarray(4, 8)].join('.')
    hostEnd = 8
  } else if (atyp === 0x03) {
    const length = buf[4]
    if (buf.length < 7 + length) return null
    host = buf.subarray(5, 5 + length).toString('utf8')
    hostEnd = 5 + length
  } else {
    return null
  }
  return { atyp, host, port: buf.readUInt16BE(hostEnd), length: hostEnd + 2 }
}

/**
 * Minimal SOCKS5 server: `greeting` decides the method reply, `connect` the
 * CONNECT verdict, `authOk(user, pass)` the RFC 1929 verdict, `bridgeTo` pipes
 * an accepted tunnel to a local port, `mute` never answers. Records every
 * CONNECT target (`seen`), its address type (`atyps`) and the credentials it got.
 */
async function fakeSocks(
  t,
  {
    host = '127.0.0.1',
    greeting = [5, 0],
    connect = () => CONNECT_OK,
    tunnel = true,
    authOk = () => true,
    bridgeTo = 0,
    mute = false,
  } = {},
) {
  const seen = []
  const atyps = []
  const credentials = []
  const open = new Set()
  let connections = 0
  const server = net.createServer((socket) => {
    connections += 1
    open.add(socket)
    socket.on('close', () => open.delete(socket))
    let phase = 'greeting'
    let buf = Buffer.alloc(0)
    socket.on('error', () => {})
    socket.on('data', (chunk) => {
      if (mute) return
      buf = Buffer.concat([buf, chunk])
      while (true) {
        if (phase === 'greeting') {
          if (buf.length < 2) return
          const need = 2 + buf[1]
          if (buf.length < need) return
          buf = buf.subarray(need)
          socket.write(Buffer.from(greeting))
          phase = greeting[1] === 0x02 ? 'auth' : 'request'
          continue
        }
        if (phase === 'auth') {
          if (buf.length < 2) return
          const userLength = buf[1]
          if (buf.length < 3 + userLength) return
          const passwordLength = buf[2 + userLength]
          const need = 3 + userLength + passwordLength
          if (buf.length < need) return
          const user = buf.subarray(2, 2 + userLength).toString('utf8')
          const pass = buf.subarray(3 + userLength, need).toString('utf8')
          credentials.push(`${user}:${pass}`)
          const accepted = authOk(user, pass)
          socket.write(Buffer.from([1, accepted ? 0 : 1]))
          buf = buf.subarray(need)
          if (!accepted) {
            phase = 'closed'
            socket.end()
            return
          }
          phase = 'request'
          continue
        }
        if (phase === 'request') {
          const request = parseSocksRequest(buf)
          if (!request) return
          const { host, port } = request
          buf = buf.subarray(request.length)
          seen.push(`${host}:${port}`)
          atyps.push(request.atyp)
          const reply = connect(host, port)
          socket.write(reply)
          if (reply[1] === 0 && bridgeTo) {
            phase = 'bridged'
            const upstream = net.connect(bridgeTo, '127.0.0.1')
            upstream.on('error', () => socket.destroy())
            socket.pipe(upstream)
            upstream.pipe(socket)
          } else if (reply[1] === 0 && !tunnel) phase = 'silent'
          else if (reply[1] === 0 && port === 53) phase = 'tunnel'
          else if (reply[1] === 0) {
            phase = 'closed'
            socket.end()
          }
          continue
        }
        if (phase === 'tunnel') {
          if (buf.length < 2) return
          const need = 2 + buf.readUInt16BE(0)
          if (buf.length < need) return
          const query = buf.subarray(2, need)
          buf = buf.subarray(need)
          const response = Buffer.from(query)
          response[2] |= 0x80
          response[3] &= 0x0f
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
  server.listen({ host, port: 0 })
  await once(server, 'listening')
  closeServer(t, server)
  return {
    port: server.address().port,
    seen,
    atyps,
    credentials,
    get connections() {
      return connections
    },
    get open() {
      return open.size
    },
  }
}

/** Real TLS server on the fixture certificate; counts raw TCP connections. */
async function tlsServer(t, { handler = (socket) => socket.end() } = {}) {
  let connections = 0
  const server = tls.createServer(
    {
      key: fs.readFileSync(path.join(TLS_FIXTURE_DIR, 'localhost-key.pem')),
      cert: TLS_CERT,
    },
    handler,
  )
  server.on('connection', () => {
    connections += 1
  })
  server.listen({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  closeServer(t, server)
  return {
    port: server.address().port,
    get connections() {
      return connections
    },
  }
}

/** A TCP port that writes `banner` as soon as anyone connects (or stays silent when it is empty). */
async function plainServer(t, banner = '') {
  const server = net.createServer((socket) => {
    socket.on('error', () => {})
    if (banner) socket.write(banner)
  })
  server.listen({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  closeServer(t, server)
  return { port: server.address().port }
}

/**
 * HTTP CONNECT proxy. `status` is the verdict, `authToken` demands
 * `Proxy-Authorization: Basic <token>` (407 otherwise), `splitHead` delivers
 * the reply headers in a later packet, `bridgeTo` pipes an accepted tunnel.
 */
async function fakeHttpProxy(t, { status = 200, authToken = null, splitHead = false, bridgeTo = 0 } = {}) {
  const authorities = []
  const authorizations = []
  const server = net.createServer((socket) => {
    let buf = Buffer.alloc(0)
    socket.on('error', () => {})
    const onData = (chunk) => {
      buf = Buffer.concat([buf, chunk])
      const end = buf.indexOf('\r\n\r\n')
      if (end < 0) return
      socket.removeListener('data', onData)
      const head = buf.subarray(0, end).toString('latin1')
      const authorization = /^Proxy-Authorization: (.*)$/im.exec(head)?.[1] || null
      authorities.push(/^CONNECT (\S+) HTTP\/1\.1/.exec(head)?.[1] || null)
      authorizations.push(authorization)
      if (authToken && authorization !== `Basic ${authToken}`) {
        socket.end('HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm="fake"\r\n\r\n')
        return
      }
      if (status !== 200) {
        socket.end(`HTTP/1.1 ${status} Refused\r\n\r\n`)
        return
      }
      const upstream = net.connect(bridgeTo, '127.0.0.1')
      upstream.on('error', () => socket.destroy())
      if (splitHead) {
        // The status line alone is not the end of the reply: TLS must wait for the blank line.
        socket.write('HTTP/1.1 200 Connection established\r\n')
        setTimeout(() => {
          socket.write('Proxy-Agent: fake\r\n\r\n')
          socket.pipe(upstream)
          upstream.pipe(socket)
        }, 60)
        return
      }
      socket.write('HTTP/1.1 200 Connection established\r\n\r\n')
      socket.pipe(upstream)
      upstream.pipe(socket)
    }
    socket.on('data', onData)
  })
  server.listen({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  closeServer(t, server)
  return { port: server.address().port, authorities, authorizations }
}

/**
 * Serve a real TLS handshake behind a SOCKS5 bridge. CONNECT replies are not
 * enough for a forwarder: the client only becomes healthy after this bridge
 * carries the TLS handshake through to the local TLS server.
 */
async function fakeTlsSocks(t) {
  const seen = []
  const tlsServer = tls.createServer(
    {
      key: fs.readFileSync(path.join(TLS_FIXTURE_DIR, 'localhost-key.pem')),
      cert: fs.readFileSync(path.join(TLS_FIXTURE_DIR, 'localhost-cert.pem')),
    },
    (socket) => socket.end(),
  )
  tlsServer.listen({ host: '127.0.0.1', port: 0 })
  await once(tlsServer, 'listening')
  closeServer(t, tlsServer)

  const server = net.createServer((socket) => {
    let phase = 'greeting'
    let buf = Buffer.alloc(0)
    socket.on('error', () => {})
    const onData = (chunk) => {
      buf = Buffer.concat([buf, chunk])
      while (true) {
        if (phase === 'greeting') {
          if (buf.length < 2) return
          const need = 2 + buf[1]
          if (buf.length < need) return
          buf = buf.subarray(need)
          socket.write(Buffer.from([5, 0]))
          phase = 'request'
          continue
        }
        if (phase === 'request') {
          if (buf.length < 10) return
          const host = [...buf.subarray(4, 8)].join('.')
          const port = (buf[8] << 8) | buf[9]
          buf = buf.subarray(10)
          seen.push(`${host}:${port}`)
          if (port !== 443) {
            socket.write(CONNECT_REFUSED)
            socket.end()
            return
          }
          phase = 'bridged'
          socket.removeListener('data', onData)
          const upstream = net.connect(tlsServer.address().port, '127.0.0.1')
          upstream.once('connect', () => {
            socket.pipe(upstream)
            upstream.pipe(socket)
            socket.write(CONNECT_OK)
          })
          upstream.on('error', () => socket.destroy())
          continue
        }
        return
      }
    }
    socket.on('data', onData)
  })
  server.listen({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  closeServer(t, server)
  return { port: server.address().port, seen }
}

test('loopback rows classify as local forwarders, remote endpoints do not', () => {
  for (const host of [
    '127.0.0.1',
    'localhost',
    '::1',
    '[::1]',
    '10.1.2.3',
    '172.20.0.1',
    '192.168.1.9',
    '::ffff:127.0.0.1',
  ])
    assert.equal(isLocalForwarderHost(host), true, host)
  for (const host of ['203.0.113.10', 'proxy.example.com', '8.8.8.8', '2001:4860:4860::8888'])
    assert.equal(isLocalForwarderHost(host), false, host)
})

test('a forwarder whose upstream is dead fails the probe instead of reporting health', async (t) => {
  const pool = makePool(t)
  const socks = await fakeSocks(t, { connect: () => CONNECT_REFUSED })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, false)
  assert.match(String(probe.error), /egress_unreachable/)
  // Both probe targets were attempted, so one blocked destination cannot fail a healthy exit.
  assert.deepEqual(socks.seen, ['1.1.1.1:443', '8.8.8.8:53'])
  assert.equal(pool.state.proxies[0].status, 'fail')
  assert.equal(pool.state.proxies[0].consecutive_failures, 1)
  // Never surface a loopback handshake time as the row's latency.
  assert.equal(pool.state.proxies[0].latency_ms, null)
})

test('a forwarder without a usable TLS tunnel falls back to DNS and reports tunnel latency', async (t) => {
  const pool = makePool(t)
  const socks = await fakeSocks(t, { connect: () => CONNECT_OK })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, true)
  assert.equal(typeof probe.latency_ms, 'number')
  assert.deepEqual(socks.seen, ['1.1.1.1:443', '8.8.8.8:53'])
  assert.equal(pool.state.proxies[0].status, 'ok')
})

test('a forwarder that carries a real TLS handshake is healthy without DNS fallback', async (t) => {
  const pool = makePool(t)
  const socks = await fakeTlsSocks(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, true)
  assert.equal(typeof probe.latency_ms, 'number')
  assert.deepEqual(socks.seen, ['1.1.1.1:443'])
  assert.equal(pool.state.proxies[0].status, 'ok')
})

test('a lazy CONNECT success without tunnel data is not health', async (t) => {
  const pool = makePool(t)
  pool.updateConfig({ probe_timeout_ms: 1000 })
  const socks = await fakeSocks(t, { tunnel: false })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, false)
  assert.match(String(probe.error), /egress_(tls|dns)_timeout/)
  assert.deepEqual(socks.seen, ['1.1.1.1:443', '8.8.8.8:53'])
  assert.equal(pool.state.proxies[0].status, 'fail')
})

test('0xff is an auth mismatch, not health', async (t) => {
  const pool = makePool(t)
  const socks = await fakeSocks(t, { greeting: [5, 0xff] })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, false)
  assert.match(String(probe.error), /proxy_auth_unsupported/)
  assert.equal(pool.state.proxies[0].status, 'fail')
  assert.deepEqual(socks.seen, [])
})

test('user/pass forwarders authenticate before the CONNECT verdict', async (t) => {
  const pool = makePool(t)
  const socks = await fakeSocks(t, { greeting: [5, 2], connect: () => CONNECT_OK })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://kin:secret@127.0.0.1:${socks.port}`)

  const { probe } = await pool.probeById(proxy.id)

  assert.equal(probe.ok, true)
  assert.deepEqual(socks.seen, ['1.1.1.1:443', '8.8.8.8:53'])
})

// ---------------------------------------------------------------------------
// api.anthropic.com reachability probe: informational, never part of health.
// The fixture certificate is for `localhost`, so the tests point the probe at a
// target named `localhost` and trust the fixture CA; every other rule (domain
// CONNECT, certificate verification, health isolation) is the production path.
// ---------------------------------------------------------------------------

const PROBE_TARGET = { host: 'localhost', port: 443 }
const HEALTH_FIELDS = ['status', 'consecutive_failures', 'last_error', 'latency_ms', 'last_probe_at', 'enabled']

function anthropicPool(t, extra = {}) {
  const pool = makePool(t, { anthropicProbe: { target: PROBE_TARGET, ca: TLS_CERT }, ...extra })
  pool.updateConfig({ probe_timeout_ms: 1500 })
  return pool
}

function healthOf(pool, id) {
  const p = pool.state.proxies.find((x) => x.id === id)
  return Object.fromEntries(HEALTH_FIELDS.map((k) => [k, p[k]]))
}

test('the production probe target is api.anthropic.com:443', () => {
  assert.deepEqual({ ...ANTHROPIC_PROBE_TARGET }, { host: 'api.anthropic.com', port: 443 })
  assert.equal(Object.isFrozen(ANTHROPIC_PROBE_TARGET), true)
})

test('SOCKS5: the proxy resolves the hostname (ATYP 3) and a verified TLS handshake succeeds', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { bridgeTo: server.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const res = await pool.probeAnthropicById(proxy.id)

  assert.equal(res.ok, true)
  assert.equal(res.anthropic.ok, true, JSON.stringify(res.anthropic))
  assert.equal(typeof res.anthropic.latency_ms, 'number')
  assert.equal(res.anthropic.code, null)
  assert.equal(res.anthropic.mode, 'proxy')
  assert.match(res.anthropic.checked_at, /^\d{4}-\d\d-\d\dT/)
  // A literal address would be a different, weaker question: the proxy must do the DNS.
  assert.deepEqual(socks.seen, ['localhost:443'])
  assert.deepEqual(socks.atyps, [3])
  assert.deepEqual(res.proxy.anthropic, res.anthropic)
})

test('SOCKS5: a CONNECT the proxy refuses is target_unreachable with the reply code', async (t) => {
  const socks = await fakeSocks(t, { connect: () => CONNECT_REFUSED })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'target_unreachable')
  assert.match(anthropic.error, /0x5/)
  assert.equal(anthropic.latency_ms, null)
  // Exactly one attempt: no fallback to some other destination.
  assert.deepEqual(socks.seen, ['localhost:443'])
})

test('SOCKS5: a tunnel that never answers the handshake is tls_timeout', async (t) => {
  // The proxy accepts the CONNECT, then nothing speaks TLS on the other side.
  const idle = await plainServer(t)
  const socks = await fakeSocks(t, { bridgeTo: idle.port })
  const pool = anthropicPool(t)
  pool.updateConfig({ probe_timeout_ms: 1000 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'tls_timeout')
})

test('SOCKS5: a proxy that never answers the greeting is timeout, not tls_timeout', async (t) => {
  const socks = await fakeSocks(t, { mute: true })
  const pool = anthropicPool(t)
  pool.updateConfig({ probe_timeout_ms: 1000 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'timeout')
})

test('SOCKS5: a certificate the client does not trust is tls_cert_invalid, not a pass', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { bridgeTo: server.port })
  // Same wire, but the pool does not trust the fixture CA: what answered 443 is not Anthropic.
  const pool = makePool(t, { anthropicProbe: { target: PROBE_TARGET } })
  pool.updateConfig({ probe_timeout_ms: 1500 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'tls_cert_invalid')
  assert.equal(anthropic.latency_ms, null)
})

test('SOCKS5: a certificate for another hostname is tls_cert_invalid even when its chain is trusted', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { bridgeTo: server.port })
  // The CA is trusted this time; only the name differs (cert is for localhost / 127.0.0.1).
  const pool = makePool(t, { anthropicProbe: { target: { host: 'api.anthropic.example', port: 443 }, ca: TLS_CERT } })
  pool.updateConfig({ probe_timeout_ms: 1500 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'tls_cert_invalid')
})

test('SOCKS5: bytes that are not TLS after a good CONNECT are tls_failed', async (t) => {
  const plain = await plainServer(t, 'HTTP/1.1 400 Bad Request\r\n\r\n')
  const socks = await fakeSocks(t, { bridgeTo: plain.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'tls_failed')
})

test('SOCKS5: credentials are required, checked and then used', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, {
    greeting: [5, 2],
    bridgeTo: server.port,
    authOk: (user, pass) => user === 'kin' && pass === 'secret',
  })
  const pool = anthropicPool(t)

  // The proxy asks for user/pass and the row has none.
  const bare = pool.importLines(`socks5h://127.0.0.1:${socks.port}`).items[0]
  assert.equal((await pool.probeAnthropicById(bare.id)).anthropic.code, 'proxy_auth_required')
  assert.deepEqual(socks.credentials, [])

  // Wrong password.
  const wrong = pool.importLines(`socks5h://kin:nope@127.0.0.1:${socks.port}`).items[0]
  assert.equal((await pool.probeAnthropicById(wrong.id)).anthropic.code, 'proxy_auth_failed')
  assert.deepEqual(socks.credentials, ['kin:nope'])

  // Right password goes all the way through.
  const right = pool.importLines(`socks5h://kin:secret@127.0.0.1:${socks.port}`).items[0]
  const ok = await pool.probeAnthropicById(right.id)
  assert.equal(ok.anthropic.ok, true, JSON.stringify(ok.anthropic))
  assert.deepEqual(socks.credentials, ['kin:nope', 'kin:secret'])
})

test('SOCKS5: 0xff (no acceptable method) is an auth failure, and it is never ok', async (t) => {
  const socks = await fakeSocks(t, { greeting: [5, 0xff] })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'proxy_auth_failed')
  assert.deepEqual(socks.seen, [])
})

test('SOCKS5: the whole bound address is consumed before TLS starts, for every address type and a split reply', async (t) => {
  const server = await tlsServer(t)
  const replies = {
    ipv4: Buffer.from([5, 0, 0, 1, 1, 2, 3, 4, 0x1f, 0x90]),
    ipv6: Buffer.from([5, 0, 0, 4, ...Array(16).fill(1), 0x1f, 0x90]),
    domain: Buffer.from([5, 0, 0, 3, 3, 0x61, 0x2e, 0x62, 0x1f, 0x90]),
  }
  // Last byte on its own: a bound-address length that is one short starts TLS too early (the byte
  // lands in the handshake), one too long waits for a byte that never comes.
  const cases = Object.entries(replies).map(([name, reply]) => [name, [reply.subarray(0, -1), reply.subarray(-1)]])
  cases.push([
    'three pieces',
    [Buffer.from([5, 0, 0]), Buffer.from([4, ...Array(16).fill(1)]), Buffer.from([0x1f, 0x90])],
  ])

  for (const [name, parts] of cases) {
    const socksServer = net.createServer((socket) => {
      socket.on('error', () => {})
      let buf = Buffer.alloc(0)
      let stage = 'greeting'
      let upstream = null
      socket.on('data', (chunk) => {
        if (stage === 'bridged') return upstream.write(chunk)
        buf = Buffer.concat([buf, chunk])
        if (stage === 'greeting') {
          if (buf.length < 2 + buf[1]) return
          buf = buf.subarray(2 + buf[1])
          socket.write(Buffer.from([5, 0]))
          stage = 'request'
        }
        if (stage === 'request') {
          if (buf.length < 5 || buf.length < 7 + buf[4]) return
          stage = 'bridged'
          upstream = net.connect(server.port, '127.0.0.1')
          upstream.on('error', () => socket.destroy())
          // The handshake reply is held until the last byte of the CONNECT reply is out, so a client
          // that started TLS early sees the stray byte before the ServerHello, the way a slow proxy would.
          let replied = false
          const held = []
          upstream.on('data', (data) => (replied ? socket.write(data) : held.push(data)))
          socket.on('close', () => upstream.destroy())
          upstream.once('connect', async () => {
            for (const part of parts) {
              socket.write(part)
              await new Promise((resolve) => setTimeout(resolve, 15))
            }
            replied = true
            for (const data of held) socket.write(data)
          })
        }
      })
    })
    socksServer.listen({ host: '127.0.0.1', port: 0 })
    await once(socksServer, 'listening')
    closeServer(t, socksServer)
    const pool = anthropicPool(t)
    const {
      items: [proxy],
    } = pool.importLines(`socks5h://127.0.0.1:${socksServer.address().port}`)

    const { anthropic } = await pool.probeAnthropicById(proxy.id)

    assert.equal(anthropic.ok, true, `${name}: ${JSON.stringify(anthropic)}`)
  }
})

test('a port that answers an HTTP page to the SOCKS greeting is not_socks5', async (t) => {
  const http = await plainServer(t, 'HTTP/1.1 400 Bad Request\r\n\r\n')
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${http.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'not_socks5')
})

test('a closed proxy port is proxy_connect_failed', async (t) => {
  // Reserve a port, release it, and probe the now-closed address.
  const reserved = net.createServer()
  reserved.listen({ host: '127.0.0.1', port: 0 })
  await once(reserved, 'listening')
  const { port } = reserved.address()
  await new Promise((resolve) => reserved.close(resolve))
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'proxy_connect_failed')
})

test('HTTP proxy: CONNECT names the hostname and a verified handshake succeeds', async (t) => {
  const server = await tlsServer(t)
  const http = await fakeHttpProxy(t, { bridgeTo: server.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`http://127.0.0.1:${http.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, true, JSON.stringify(anthropic))
  assert.equal(anthropic.mode, 'proxy')
  assert.deepEqual(http.authorities, ['localhost:443'])
})

test('HTTP proxy: TLS starts after the blank line, not inside a split reply head', async (t) => {
  const server = await tlsServer(t)
  const http = await fakeHttpProxy(t, { bridgeTo: server.port, splitHead: true })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`http://127.0.0.1:${http.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, true, JSON.stringify(anthropic))
})

test('HTTP proxy: 407 without credentials is proxy_auth_required, with wrong ones proxy_auth_failed', async (t) => {
  const http = await fakeHttpProxy(t, { authToken: Buffer.from('kin:secret').toString('base64') })
  const pool = anthropicPool(t)

  const bare = pool.importLines(`http://127.0.0.1:${http.port}`).items[0]
  assert.equal((await pool.probeAnthropicById(bare.id)).anthropic.code, 'proxy_auth_required')

  const wrong = pool.importLines(`http://kin:nope@127.0.0.1:${http.port}`).items[0]
  assert.equal((await pool.probeAnthropicById(wrong.id)).anthropic.code, 'proxy_auth_failed')
})

test('HTTP proxy: a non-2xx CONNECT verdict is target_unreachable with the status', async (t) => {
  const http = await fakeHttpProxy(t, { status: 502 })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`http://127.0.0.1:${http.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'target_unreachable')
  assert.match(anthropic.error, /502/)
})

test('HTTP proxy: a port that is not an HTTP proxy is not_http_proxy', async (t) => {
  const banner = await plainServer(t, 'SSH-2.0-OpenSSH_9.6\r\n')
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`http://127.0.0.1:${banner.port}`)

  const { anthropic } = await pool.probeAnthropicById(proxy.id)

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'not_http_proxy')
})

test('a failed Anthropic probe changes nothing the health model reads and never cascades', async (t) => {
  const disconnects = []
  const disables = []
  const socks = await fakeSocks(t, { connect: () => CONNECT_REFUSED })
  const pool = anthropicPool(t, {
    onDisconnectVm: (...args) => disconnects.push(args),
    onDisableVm: (...args) => disables.push(args),
  })
  pool.updateConfig({ disconnect_on_error: true, max_failures: 1 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)
  assert.equal(pool.bind(proxy.id, 'vm-01').ok, true)
  Object.assign(pool.state.proxies[0], {
    status: 'ok',
    latency_ms: 41,
    last_probe_at: '2026-10-01T00:00:00Z',
    last_error: null,
    consecutive_failures: 0,
  })
  const before = healthOf(pool, proxy.id)
  const bindings = [...pool.state.proxies[0].bound_vm_ids]
  let saves = 0
  const originalSave = pool.save.bind(pool)
  pool.save = () => {
    saves += 1
    return originalSave()
  }

  // Three failures in a row: with max_failures=1 a real probe would already have killed the row.
  for (let i = 0; i < 3; i += 1) {
    const res = await pool.probeAnthropicById(proxy.id)
    assert.equal(res.anthropic.ok, false)
  }

  assert.deepEqual(healthOf(pool, proxy.id), before)
  assert.deepEqual(pool.state.proxies[0].bound_vm_ids, bindings)
  assert.deepEqual(disconnects, [])
  assert.deepEqual(disables, [])
  // Nothing durable changed, so nothing is written.
  assert.equal(saves, 0)
})

test('concurrent probes of one proxy share a single real connection', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { bridgeTo: server.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)

  const [a, b] = await Promise.all([pool.probeAnthropicById(proxy.id), pool.probeAnthropicById(proxy.id)])

  assert.equal(a.anthropic.ok, true)
  assert.deepEqual(a.anthropic, b.anthropic)
  assert.equal(socks.connections, 1)
  // Once settled, the next probe is a new connection (the answer is not cached forever).
  await pool.probeAnthropicById(proxy.id)
  assert.equal(socks.connections, 2)
})

test('editing the endpoint or credentials makes the old answer disappear; a label edit does not', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, {
    greeting: [5, 2],
    bridgeTo: server.port,
    authOk: (user, pass) => user === 'kin' && pass === 'secret',
  })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://kin:secret@127.0.0.1:${socks.port}`)
  const shown = () => pool.snapshot().proxies.find((p) => p.id === proxy.id).anthropic
  assert.equal(shown(), null, 'never probed in this process')

  await pool.probeAnthropicById(proxy.id)
  assert.equal(shown().ok, true)

  pool.update(proxy.id, { label: 'tokyo' })
  assert.equal(shown()?.ok, true, 'a display name is not part of the endpoint')

  pool.update(proxy.id, { password: 'changed' })
  assert.equal(shown(), null, 'new credentials, new question')

  await pool.probeAnthropicById(proxy.id)
  assert.equal(shown().ok, false, 'probing again records the answer for the new credentials')
  pool.update(proxy.id, { password: 'secret' })
  assert.equal(shown(), null)

  await pool.probeAnthropicById(proxy.id)
  assert.equal(shown().ok, true)
  pool.update(proxy.id, { port: socks.port + 1 })
  assert.equal(shown(), null, 'a different port is a different proxy')

  pool.update(proxy.id, { port: socks.port })
  await pool.probeAnthropicById(proxy.id)
  assert.equal(shown().ok, true)
  // Scheme alone: same host, port and credentials, so only the scheme can invalidate the answer.
  pool.update(proxy.id, { scheme: 'http' })
  assert.equal(shown(), null, 'a different scheme is a different proxy')
})

test('removing a proxy drops its stored answer', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { bridgeTo: server.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socks.port}`)
  await pool.probeAnthropicById(proxy.id)
  assert.equal(pool._anthropicResults.size, 1)

  assert.equal(pool.remove(proxy.id).ok, true)

  assert.equal(pool._anthropicResults.size, 0)
})

test('an unknown proxy id is proxy_not_found and opens no connection', async (t) => {
  const pool = anthropicPool(t)
  assert.deepEqual(await pool.probeAnthropicById('px-nope'), { ok: false, error: 'proxy_not_found' })
})

test('IPv6 off: the probe is a policy answer, opens no socket and stores nothing', async (t) => {
  const socks = await fakeSocks(t, { host: '::1' })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://[::1]:${socks.port}`)
  const before = healthOf(pool, proxy.id)

  const res = await pool.probeAnthropicById(proxy.id)

  assert.equal(res.ok, true)
  assert.equal(res.anthropic.ok, false)
  assert.equal(res.anthropic.scope, 'policy')
  assert.equal(res.anthropic.error, 'ipv6_disabled')
  assert.equal(res.proxy.blocked_reason, 'ipv6_disabled')
  assert.equal(res.proxy.anthropic, null)
  assert.equal(socks.connections, 0)
  assert.equal(pool._anthropicResults.size, 0)
  assert.deepEqual(healthOf(pool, proxy.id), before)
})

test('IPv6 on: an IPv6 literal proxy is probed through the shared normalizer', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { host: '::1', bridgeTo: server.port })
  const pool = anthropicPool(t)
  pool.updateConfig({ ipv6_enabled: true })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://[::1]:${socks.port}`)

  const res = await pool.probeAnthropicById(proxy.id)

  assert.equal(res.anthropic.ok, true, JSON.stringify(res.anthropic))
  assert.equal(socks.connections, 1)
})

test('closing IPv6 mid-probe cancels the socket, answers policy, and records neither result nor failure', async (t) => {
  // Greeting is read but never answered, so the probe stays in flight until policy flips.
  const socks = await fakeSocks(t, { host: '::1', mute: true })
  const pool = anthropicPool(t)
  pool.updateConfig({ ipv6_enabled: true, probe_timeout_ms: 5000 })
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://[::1]:${socks.port}`)
  const before = healthOf(pool, proxy.id)

  const pending = pool.probeAnthropicById(proxy.id)
  for (let i = 0; i < 100 && socks.open === 0; i += 1) await new Promise((resolve) => setTimeout(resolve, 10))
  assert.equal(socks.open, 1, 'the probe is in flight before policy flips')
  const flipped = Date.now()
  pool.updateConfig({ ipv6_enabled: false })
  const res = await pending
  // Cancelled, not timed out: the 5s budget is still almost entirely unspent.
  assert.ok(Date.now() - flipped < 1500, `answered ${Date.now() - flipped}ms after the flip`)

  assert.equal(res.anthropic.scope, 'policy')
  assert.equal(res.anthropic.error, 'ipv6_disabled')
  assert.equal(pool._anthropicResults.size, 0)
  assert.deepEqual(healthOf(pool, proxy.id), before)
  // The cancelled socket was really closed on the proxy side, not just ignored.
  for (let i = 0; i < 50 && socks.open > 0; i += 1) await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(socks.open, 0)
})

test('closing IPv6 while the TLS handshake is in flight tears both sockets down and answers policy', async (t) => {
  // The tunnel is up but nothing answers the ClientHello, so the probe sits in the TLS phase:
  // the cancellation registry then holds the TCP socket AND the TLSSocket that wraps it.
  const idle = await plainServer(t)
  const socks = await fakeSocks(t, { host: '::1', bridgeTo: idle.port })
  const pool = anthropicPool(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://[::1]:${socks.port}`)
  const before = healthOf(pool, proxy.id)

  for (let round = 1; round <= 20; round += 1) {
    pool.updateConfig({ ipv6_enabled: true, probe_timeout_ms: 5000 })
    const pending = pool.probeAnthropicById(proxy.id)
    for (let i = 0; i < 100 && socks.seen.length < round; i += 1)
      await new Promise((resolve) => setTimeout(resolve, 10))
    assert.equal(socks.seen.length, round, 'the tunnel is up before policy flips')
    // Let the ClientHello leave so the TLSSocket is registered.
    await new Promise((resolve) => setTimeout(resolve, 40))
    assert.equal(pool._probeSockets.size, 2, 'TCP socket and TLSSocket are both registered')
    const flipped = Date.now()
    pool.updateConfig({ ipv6_enabled: false })
    const res = await pending

    assert.ok(Date.now() - flipped < 1500, `round ${round}: answered ${Date.now() - flipped}ms after the flip`)
    assert.equal(res.anthropic.scope, 'policy')
    assert.equal(pool._anthropicResults.size, 0)
    assert.equal(pool._probeSockets.size, 0, 'nothing stays registered after the verdict')
  }
  assert.deepEqual(healthOf(pool, proxy.id), before)
})

test('the control plane local row is probed directly and says so', async (t) => {
  const server = await tlsServer(t)
  const pool = makePool(t, { anthropicProbe: { target: { host: 'localhost', port: server.port }, ca: TLS_CERT } })
  pool.ensureLocal()

  const res = await pool.probeAnthropicById('px-local')

  assert.equal(res.anthropic.ok, true, JSON.stringify(res.anthropic))
  assert.equal(res.anthropic.mode, 'direct')
  assert.equal(res.proxy.anthropic.mode, 'direct')
  assert.equal(server.connections, 1)
})

test('the control plane local row verifies the certificate too: an untrusted chain is tls_cert_invalid', async (t) => {
  const server = await tlsServer(t)
  // Same listener as the passing case, but the fixture CA is not trusted: what answered is not Anthropic.
  const pool = makePool(t, { anthropicProbe: { target: { host: 'localhost', port: server.port } } })
  pool.ensureLocal()

  const res = await pool.probeAnthropicById('px-local')

  assert.equal(res.anthropic.ok, false)
  assert.equal(res.anthropic.code, 'tls_cert_invalid', JSON.stringify(res.anthropic))
  assert.equal(res.anthropic.mode, 'direct')
  assert.equal(res.anthropic.latency_ms, null)
})

// A node's `px-local-<node>` row leaves through that node's own route, reached
// by the SOCKS front `localExitUrl(nodeId)` hands back (user = node id, password
// = per-process secret). The probe dials that front, never the host's own route.
const NODE_SECRET = 's3:cr/et?%x'

function nodeExitUrl(port, nodeId, secret = NODE_SECRET) {
  return `socks5h://${encodeURIComponent(nodeId)}:${encodeURIComponent(secret)}@127.0.0.1:${port}`
}

/**
 * The probe target is the real TLS server's own port, so a probe that wrongly
 * dials directly would *succeed* here and the assertions on the fake front
 * (what it saw) are what tell the two routes apart.
 */
function nodePool(t, server, extra = {}) {
  const pool = makePool(t, {
    anthropicProbe: { target: { host: 'localhost', port: server.port }, ca: TLS_CERT },
    ...extra,
  })
  pool.updateConfig({ probe_timeout_ms: 1500 })
  return pool
}

test("a node local row is probed through that node's exit, with the exit's decoded credentials", async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, {
    greeting: [5, 2],
    bridgeTo: server.port,
    authOk: (user, pass) => user === 'node-a' && pass === NODE_SECRET,
  })
  const asked = []
  const pool = nodePool(t, server, {
    localExitUrl: async (nodeId) => {
      asked.push(nodeId)
      return nodeExitUrl(socks.port, nodeId)
    },
  })
  pool.ensureLocal()
  pool.ensureLocalForNode('node-a')

  const res = await pool.probeAnthropicById('px-local-node-a')

  assert.equal(res.ok, true)
  assert.equal(res.anthropic.ok, true, JSON.stringify(res.anthropic))
  assert.equal(res.anthropic.mode, 'proxy')
  assert.equal(typeof res.anthropic.latency_ms, 'number')
  assert.deepEqual(asked, ['node-a'])
  // The node front got a domain CONNECT and the credentials it hands out, percent-decoded.
  assert.deepEqual(socks.atyps, [3])
  assert.deepEqual(socks.seen, [`localhost:${server.port}`])
  assert.deepEqual(socks.credentials, [`node-a:${NODE_SECRET}`])
  assert.equal(server.connections, 1)
  // The answer is on the row, in the plain snapshot and in the panel list (which annotates local rows).
  assert.deepEqual(res.proxy.anthropic, res.anthropic)
  const listed = pool.snapshot().proxies.find((p) => p.id === 'px-local-node-a')
  assert.deepEqual(listed.anthropic, res.anthropic)
  const nodes = [{ id: 'node-a', label: 'Tokyo' }]
  const shown = pool.panelSnapshot({ role: 'admin', vms: [], nodes }).proxies.find((p) => p.id === 'px-local-node-a')
  assert.equal(shown.node_name, 'Tokyo', 'the row went through the local-row annotation')
  assert.deepEqual(shown.anthropic, res.anthropic)
  // Another row's answer is not borrowed.
  assert.equal(pool.snapshot().proxies.find((p) => p.id === 'px-local').anthropic, null)
})

test('the production node-exit front accepts the probe: domain CONNECT, its own URL and secret, a verified handshake', async (t) => {
  const server = await tlsServer(t)
  const opened = []
  // The real front (not a stand-in): it authenticates user=node id / pass=secret and hands the domain on.
  const front = createNodeEgressSocks({
    openChannel: async (nodeId, host, port) => {
      opened.push([nodeId, host, port])
      return net.connect(server.port, '127.0.0.1')
    },
  })
  await front.listen()
  t.after(() => front.close())
  const pool = nodePool(t, server, { localExitUrl: (nodeId) => front.url(nodeId) })
  pool.ensureLocalForNode('node-a')

  const res = await pool.probeAnthropicById('px-local-node-a')

  assert.equal(res.anthropic.ok, true, JSON.stringify(res.anthropic))
  assert.equal(res.anthropic.mode, 'proxy')
  assert.deepEqual(opened, [['node-a', 'localhost', server.port]])

  // The same front refuses a wrong secret, and that reads as an auth failure on the node row.
  pool.localExitUrl = (nodeId) => front.url(nodeId).replace(/:[0-9a-f]+@/, ':wrong@')
  assert.equal((await pool.probeAnthropicById('px-local-node-a')).anthropic.code, 'proxy_auth_failed')
  assert.equal(opened.length, 1)
})

test('each node row asks for its own node exit', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, {
    greeting: [5, 2],
    bridgeTo: server.port,
    authOk: (user, pass) => ['node-a', 'node-b'].includes(user) && pass === NODE_SECRET,
  })
  const pool = nodePool(t, server, { localExitUrl: (nodeId) => nodeExitUrl(socks.port, nodeId) })
  pool.ensureLocalForNode('node-a')
  pool.ensureLocalForNode('node-b')

  assert.equal((await pool.probeAnthropicById('px-local-node-a')).anthropic.ok, true)
  assert.equal((await pool.probeAnthropicById('px-local-node-b')).anthropic.ok, true)

  assert.deepEqual(socks.credentials, [`node-a:${NODE_SECRET}`, `node-b:${NODE_SECRET}`])
})

test('a node exit that is not reachable is node_egress_unavailable, stored, and never falls back to this host', async (t) => {
  const server = await tlsServer(t)
  const leaky = Object.assign(new Error(`front down: ${nodeExitUrl(1, 'node-a')}`), { code: 'node_not_ready' })
  const variants = [
    ['no localExitUrl wired', undefined, 'node_egress_unavailable'],
    [
      'throws synchronously',
      () => {
        throw Object.assign(new Error('front not started'), { code: 'node_egress_unavailable' })
      },
      'node_egress_unavailable',
    ],
    ['rejects with another code', async () => Promise.reject(leaky), 'node_not_ready'],
    [
      'throws without a code',
      () => {
        throw new Error('boom')
      },
      'node_egress_unavailable',
    ],
    ['returns nothing', () => '', 'node_egress_unavailable'],
    ['returns something that is not a proxy URL', () => 'not a url', 'node_egress_unavailable'],
  ]
  const pool = nodePool(t, server)
  pool.ensureLocalForNode('node-a')

  for (const [label, localExitUrl, error] of variants) {
    pool._anthropicResults.clear()
    pool.localExitUrl = localExitUrl

    const res = await pool.probeAnthropicById('px-local-node-a')

    assert.equal(res.anthropic.ok, false, label)
    assert.equal(res.anthropic.code, 'node_egress_unavailable', label)
    assert.equal(res.anthropic.error, error, label)
    assert.equal(res.anthropic.mode, 'proxy', label)
    assert.equal(res.anthropic.latency_ms, null, label)
    // A real failed measurement is kept like any other failure.
    assert.equal(
      pool.snapshot().proxies.find((p) => p.id === 'px-local-node-a').anthropic.code,
      'node_egress_unavailable',
      label,
    )
    // The secret in an error message does not reach the answer.
    for (const form of [NODE_SECRET, encodeURIComponent(NODE_SECRET)])
      assert.equal(JSON.stringify(res).includes(form), false, label)
  }
  // The TLS server was reachable the whole time: any direct dial would have connected.
  assert.equal(server.connections, 0, "a node row must never be answered from this host's own route")
})

test('a node exit that refuses the CONNECT is an ordinary target_unreachable on the node row', async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { greeting: [5, 2], connect: () => CONNECT_REFUSED })
  const pool = nodePool(t, server, { localExitUrl: (nodeId) => nodeExitUrl(socks.port, nodeId) })
  pool.ensureLocalForNode('node-a')

  const { anthropic } = await pool.probeAnthropicById('px-local-node-a')

  assert.equal(anthropic.ok, false)
  assert.equal(anthropic.code, 'target_unreachable')
  assert.equal(anthropic.mode, 'proxy')
  assert.equal(server.connections, 0)
})

test("a failed node-row check changes nothing the health model reads and cascades to none of the node's slots", async (t) => {
  const server = await tlsServer(t)
  const socks = await fakeSocks(t, { greeting: [5, 2], connect: () => CONNECT_REFUSED })
  const disconnects = []
  const disables = []
  const pool = nodePool(t, server, {
    vmNodeOf: () => 'node-a',
    localExitUrl: (nodeId) => nodeExitUrl(socks.port, nodeId),
    onDisconnectVm: (...args) => disconnects.push(args),
    onDisableVm: (...args) => disables.push(args),
  })
  pool.updateConfig({ disconnect_on_error: true, max_failures: 1 })
  pool.ensureLocalForNode('node-a')
  assert.equal(pool.bind('px-local-node-a', 'vm-01').ok, true)
  Object.assign(
    pool.state.proxies.find((p) => p.id === 'px-local-node-a'),
    {
      status: 'ok',
      latency_ms: 17,
      last_probe_at: '2026-10-01T00:00:00Z',
      last_error: null,
      consecutive_failures: 0,
    },
  )
  const before = healthOf(pool, 'px-local-node-a')
  const bound = [...pool.state.proxies.find((p) => p.id === 'px-local-node-a').bound_vm_ids]
  let saves = 0
  const originalSave = pool.save.bind(pool)
  pool.save = () => {
    saves += 1
    return originalSave()
  }

  // One failure that reached the node's front, one that could not reach the front at all.
  assert.equal((await pool.probeAnthropicById('px-local-node-a')).anthropic.code, 'target_unreachable')
  pool.localExitUrl = () => {
    throw Object.assign(new Error('down'), { code: 'node_egress_unavailable' })
  }
  assert.equal((await pool.probeAnthropicById('px-local-node-a')).anthropic.code, 'node_egress_unavailable')

  assert.deepEqual(healthOf(pool, 'px-local-node-a'), before)
  assert.deepEqual(pool.state.proxies.find((p) => p.id === 'px-local-node-a').bound_vm_ids, bound)
  assert.deepEqual(disconnects, [])
  assert.deepEqual(disables, [])
  assert.equal(saves, 0)
})

test('the standalone prober never throws and reports the same shape for bad input', async () => {
  for (const proxy of [{ host: '', port: 1080 }, { host: 'a b', port: 1080 }, null]) {
    const res = await probeAnthropicThroughProxy(proxy, { timeoutMs: 500 })
    assert.equal(res.ok, false)
    assert.equal(res.code, 'proxy_connect_failed')
    assert.equal(res.mode, 'proxy')
  }
})
