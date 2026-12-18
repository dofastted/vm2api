import assert from 'node:assert/strict'
import { once } from 'node:events'
import { setTimeout as delay } from 'node:timers/promises'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { WebSocket } from 'ws'
import { createSlotShell } from '../../src/lib/vm/slot-shell.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'
import { LOCAL_CRAG_CLAUDE } from '../../src/lib/vm/slot-engine.mjs'

// A stalled node SSH link wedges the native-login commit (read credentials +
// import) with no terminal frame, leaving the panel dialog in "waiting for
// confirmation" forever. The commit must carry a deadline so the panel can
// surface an error instead. Both paths below reuse the mock engine shape from
// slot-shell-kvm.test.mjs.

const PENDING_OAUTH = { access_token: 'fixture-access', refresh_token: 'fixture-refresh' }

/** A valid native-login credential JSON, framed the way the CLI writes it. */
function nativeCredentialOutput() {
  const oauth = {
    claudeAiOauth: {
      accessToken: 'fixture-access',
      refreshToken: 'fixture-refresh',
      scopes: ['user:profile', 'user:inference'],
      expiresAt: Date.now() + 3600_000,
    },
  }
  return Buffer.concat([Buffer.from(JSON.stringify(oauth)), Buffer.from('\n\x1e\n'), Buffer.from('{}')])
}

/** Docker multiplexed stream frame: [stream(1=stdout), 0,0,0, size BE] + payload. */
function dockerFrame(payload) {
  const header = Buffer.alloc(8)
  header[0] = 1
  header.writeUInt32BE(payload.length, 4)
  return Buffer.concat([header, payload])
}

function buildLoginHarness(t, { vmId = 'vm-01', runtime = 'docker', stallInspect = false } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-shell-login-'))
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({
      id: vmId,
      runtime: { type: runtime },
      // Local egress keeps hasBoundExit true without a real SOCKS5 pool.
      proxy: { id: 'px-local', scheme: 'local' },
      claude: {},
    }),
  )
  const client = path.join(root, 'vms', vmId, 'cli-home', path.posix.relative('/home/kincli', LOCAL_CRAG_CLAUDE))
  fs.mkdirSync(path.dirname(client), { recursive: true })
  fs.writeFileSync(client, '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  // stageBundledAuthClaude materializes the CRAG v2 tree on first login.
  seedEncryptedPackage(root)
  const binDir = path.join(root, 'bin')
  fs.mkdirSync(binDir)
  fs.writeFileSync(
    path.join(binDir, 'docker'),
    '#!/bin/sh\n[ "$1" = inspect ] || exit 1\nprintf "true|123|bridge\\n"\n',
    { mode: 0o755 },
  )
  const previousPath = process.env.PATH
  process.env.PATH = `${binDir}:${previousPath}`
  t.after(() => {
    process.env.PATH = previousPath
    fs.rmSync(root, { recursive: true, force: true })
  })
  const sockets = new Set()
  const probe = { started: false }
  const engine = http.createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : {}
    res.setHeader('content-type', 'application/json')
    if (/^\/containers\/[^/]+\/exec$/.test(req.url)) {
      // The native-oauth-result probe: exit 1 leaves the CLI grant unread.
      if (body.Cmd?.includes('native-oauth-result')) {
        probe.started = true
        res.writeHead(201).end(JSON.stringify({ Id: 'd'.repeat(64) }))
        return
      }
      res.writeHead(201).end(JSON.stringify({ Id: body.Tty ? 'a'.repeat(64) : 'b'.repeat(64) }))
    } else if (/^\/exec\/[a-f0-9]{64}\/start$/.test(req.url)) {
      // Non-TTY capture execs read a plain 200 with the multiplexed stream.
      // The native-oauth-result probe gets a valid credential so the commit
      // proceeds to importOauth — the step the deadline guards.
      res
        .writeHead(200)
        .end(req.url.startsWith(`/exec/${'d'.repeat(64)}`) ? dockerFrame(nativeCredentialOutput()) : undefined)
    } else if (/^\/exec\/[a-f0-9]{64}\/json$/.test(req.url)) {
      // The TTY login exec's exit-code inspect is the first node-link hop of
      // the commit; stalling it must still trip the deadline.
      if (stallInspect && req.url.startsWith(`/exec/${'a'.repeat(64)}`)) return
      res.end(JSON.stringify({ Running: false, ExitCode: 0 }))
    } else {
      res.end(JSON.stringify({ Running: false, ExitCode: 0 }))
    }
  })
  engine.on('upgrade', (_req, socket) => {
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n')
    // End the hijacked stream right away: the panel sees the CLI process exit
    // and starts the post-login commit (credential read + import).
    socket.end()
  })
  return { root, engine, sockets, probe }
}

async function openLoginShell(t, harness, { importOauth, heartbeatIntervalMs } = {}) {
  const shell = createSlotShell({ projectRoot: harness.root, logger: { warn() {} }, importOauth, heartbeatIntervalMs })
  const panel = http.createServer()
  panel.on('upgrade', (req, socket, head) => shell.handleUpgrade(req, socket, head))
  for (const server of [harness.engine, panel]) {
    server.on('connection', (socket) => {
      harness.sockets.add(socket)
      socket.on('close', () => harness.sockets.delete(socket))
    })
  }
  harness.engine.listen(0, '127.0.0.1')
  await once(harness.engine, 'listening')
  panel.listen(0, '127.0.0.1')
  await once(panel, 'listening')
  const connect = net.connect
  t.mock.method(net, 'connect', (...args) =>
    args[0] === '/var/run/docker.sock' ? connect(harness.engine.address().port, '127.0.0.1') : connect(...args),
  )
  const ticket = await shell.issueTicket('vm-01', { login: true })
  assert.equal(ticket.ok, true, JSON.stringify(ticket))
  const ws = new WebSocket(
    `ws://127.0.0.1:${panel.address().port}/api/panel/vms/vm-01/shell?ticket=${ticket.ticket}&login=1`,
  )
  t.after(() => {
    ws.terminate()
    for (const socket of harness.sockets) socket.destroy()
    void Promise.all([harness.engine, panel].map((server) => new Promise((resolve) => server.close(resolve))))
  })
  return { shell, ws }
}

test('native login commit deadline reports a framed error when the node link stalls', async (t) => {
  process.env.KIN_LOGIN_COMMIT_DEADLINE_MS = '300'
  t.after(() => delete process.env.KIN_LOGIN_COMMIT_DEADLINE_MS)
  const harness = buildLoginHarness(t)
  // The import never resolves: the engine answered, the panel-side commit hangs.
  const { ws } = await openLoginShell(t, harness, {
    importOauth: () => new Promise(() => {}),
  })
  const frames = []
  ws.on('message', (raw) => frames.push(JSON.parse(String(raw))))
  // The harness ends the hijacked exec stream on upgrade, so the commit path
  // starts as soon as the terminal opens. Keep the panel socket open and wait
  // for the framed error the deadline must produce.
  const deadline = Date.now() + 10_000
  while (Date.now() < deadline) {
    if (frames.some((f) => f.t === 'error')) break
    await delay(100)
  }
  const error = frames.find((f) => f.t === 'error')
  assert.ok(error, 'expected an error frame once the commit deadline elapsed')
  assert.match(error.message, /超时/)
})

test('native login commit deadline also covers a stalled exit-code inspect', async (t) => {
  process.env.KIN_LOGIN_COMMIT_DEADLINE_MS = '300'
  t.after(() => delete process.env.KIN_LOGIN_COMMIT_DEADLINE_MS)
  const harness = buildLoginHarness(t, { stallInspect: true })
  let imported = false
  const { ws } = await openLoginShell(t, harness, {
    importOauth: async () => {
      imported = true
      return { ok: true, official_cc_bootstrap: null }
    },
  })
  const frames = []
  ws.on('message', (raw) => frames.push(JSON.parse(String(raw))))
  const deadline = Date.now() + 10_000
  while (Date.now() < deadline) {
    if (frames.some((f) => f.t === 'error')) break
    await delay(100)
  }
  const error = frames.find((f) => f.t === 'error')
  assert.ok(error, 'expected an error frame when the exit-code inspect stalls')
  assert.match(error.message, /超时/)
  assert.equal(imported, false, 'a stalled inspect must not proceed to import')
})

test('native login commit completes normally inside the deadline', async (t) => {
  process.env.KIN_LOGIN_COMMIT_DEADLINE_MS = '30000'
  t.after(() => delete process.env.KIN_LOGIN_COMMIT_DEADLINE_MS)
  const harness = buildLoginHarness(t)
  let imported = 0
  const { ws } = await openLoginShell(t, harness, {
    importOauth: async () => {
      imported += 1
      return { ok: true, official_cc_bootstrap: null }
    },
  })
  const frames = []
  ws.on('message', (raw) => frames.push(JSON.parse(String(raw))))
  // The commit must actually run and report success — "no error frame" alone
  // would also pass if the commit never started.
  const deadline = Date.now() + 10_000
  while (Date.now() < deadline) {
    if (frames.some((f) => f.t === 'login' || f.t === 'error')) break
    await delay(50)
  }
  assert.equal(
    frames.some((f) => f.t === 'error'),
    false,
    JSON.stringify(frames.filter((f) => f.t === 'error')),
  )
  const login = frames.find((f) => f.t === 'login')
  assert.ok(login, 'expected a login success frame')
  assert.equal(login.ok, true)
  assert.equal(imported, 1)
})

async function until(predicate) {
  for (let i = 0; i < 100; i++) {
    if (predicate()) return
    await delay(10)
  }
  assert.ok(predicate(), 'session resources must be released')
}

async function fixture(t, { idleMs = 0, checkClaude = async () => {} } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-shell-heartbeat-'))
  fs.mkdirSync(path.join(root, 'vms'))
  for (const id of ['vm-01', 'vm-02']) {
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({ id, runtime: { type: 'docker' }, proxy: { id: 'local', scheme: 'local' } }),
    )
  }
  const intervals = new Set()
  const set = globalThis.setInterval
  const clear = globalThis.clearInterval
  t.mock.method(globalThis, 'setInterval', (...args) => {
    const timer = set(...args)
    intervals.add(timer)
    return timer
  })
  t.mock.method(globalThis, 'clearInterval', (timer) => {
    intervals.delete(timer)
    return clear(timer)
  })
  const shell = createSlotShell({ projectRoot: root, checkClaude, heartbeatIntervalMs: 30, logger: { warn() {} } })
  const sockets = new Set()
  const clients = new Set()
  const engine = http.createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const body = chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : {}
    res.setHeader('content-type', 'application/json')
    if (/^\/containers\/[^/]+\/exec$/.test(req.url)) {
      res.writeHead(201).end(JSON.stringify({ Id: (body.Tty ? 'a' : 'b').repeat(64) }))
    } else {
      res.end('{}')
    }
  })
  engine.on('upgrade', (_req, socket) => {
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\nready\r\n')
    socket.on('data', (data) => socket.write(data))
  })
  const panel = http.createServer()
  panel.on('upgrade', (req, socket, head) => {
    shell.handleUpgrade(req, socket, head)
    if (idleMs) socket.setTimeout(idleMs, () => socket.destroy())
  })
  for (const server of [engine, panel]) {
    server.on('connection', (socket) => {
      sockets.add(socket)
      socket.on('close', () => sockets.delete(socket))
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
  }
  const connect = net.connect
  t.mock.method(net, 'connect', (...args) =>
    args[0] === '/var/run/docker.sock' ? connect(engine.address().port, '127.0.0.1') : connect(...args),
  )
  t.after(async () => {
    for (const ws of clients) ws.terminate()
    for (const socket of sockets) socket.destroy()
    await Promise.all([engine, panel].map((server) => new Promise((resolve) => server.close(resolve))))
    for (const timer of intervals) clear(timer)
    fs.rmSync(root, { recursive: true, force: true })
  })
  async function open({ id = 'vm-01', autoPong = true } = {}) {
    const issued = await shell.issueTicket(id, { login: true })
    assert.equal(issued.ok, true)
    const ws = new WebSocket(
      `ws://127.0.0.1:${panel.address().port}/api/panel/vms/${id}/shell?login=1&ticket=${issued.ticket}`,
      { autoPong },
    )
    clients.add(ws)
    const closed = once(ws, 'close')
    const first = once(ws, 'message', { signal: AbortSignal.timeout(2000) })
    return { ws, closed, first }
  }
  return { shell, intervals, open }
}

test('native login survives an idle proxy cutoff and keeps input on the same TTY', async (t) => {
  const { shell, intervals, open } = await fixture(t, { idleMs: 150 })
  const { ws, closed, first } = await open()
  await first
  let pings = 0
  ws.on('ping', () => pings++)
  await delay(400)
  assert.equal(ws.readyState, WebSocket.OPEN)
  assert.ok(pings >= 2)
  assert.equal(intervals.size, 1)
  const echoed = once(ws, 'message', { signal: AbortSignal.timeout(1000) })
  ws.send(JSON.stringify({ t: 'd', d: 'synthetic-input\r' }))
  assert.equal(String((await echoed)[0]), 'synthetic-input\r')
  ws.close(1000)
  await closed
  await until(() => shell.liveShellTokens().length === 0)
  assert.equal(intervals.size, 0)
})

test('a peer missing pong is reaped without closing another login session', async (t) => {
  const { shell, intervals, open } = await fixture(t)
  const quiet = await open({ autoPong: false })
  const healthy = await open({ id: 'vm-02' })
  await Promise.all([quiet.first, healthy.first])
  await Promise.race([quiet.closed, delay(1500).then(() => assert.fail('missing pong must close the peer'))])
  await until(() => shell.liveShellTokens().length === 1)
  assert.equal(quiet.ws.readyState, WebSocket.CLOSED)
  assert.equal(healthy.ws.readyState, WebSocket.OPEN)
  assert.equal(intervals.size, 1)
  assert.equal((await shell.issueTicket('vm-01', { login: true })).ok, true)
  healthy.ws.close(1000)
  await healthy.closed
  await until(() => shell.liveShellTokens().length === 0)
  assert.equal(intervals.size, 0)
})

test('failed login setup clears the heartbeat and releases its login lease', async (t) => {
  const { shell, intervals, open } = await fixture(t, {
    checkClaude: async () => {
      throw new Error('synthetic setup failure')
    },
  })
  const { first, closed } = await open()
  assert.match(String((await first)[0]), /synthetic setup failure/)
  assert.equal((await closed)[0], 1011)
  await until(() => shell.liveShellTokens().length === 0)
  assert.equal(intervals.size, 0)
  assert.equal((await shell.issueTicket('vm-01', { login: true })).ok, true)
})

test('heartbeat intervals reject non-finite or non-positive values', () => {
  for (const heartbeatIntervalMs of [0, -1, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => createSlotShell({ heartbeatIntervalMs }), RangeError)
  }
})

test('interactive (non-login) shell reaps a dead peer missing pong and clears all timers', async (t) => {
  const { shell, intervals } = await fixture(t)
  const panel = http.createServer()
  panel.on('upgrade', (req, socket, head) => shell.handleUpgrade(req, socket, head))
  panel.listen(0, '127.0.0.1')
  await once(panel, 'listening')
  const clients = new Set()
  t.after(async () => {
    for (const ws of clients) ws.terminate()
    await new Promise((resolve) => panel.close(resolve))
  })
  const issued = await shell.issueTicket('vm-01', { login: false })
  assert.equal(issued.ok, true)
  const ws = new WebSocket(`ws://127.0.0.1:${panel.address().port}/api/panel/vms/vm-01/shell?ticket=${issued.ticket}`, {
    autoPong: false,
  })
  clients.add(ws)
  const closed = once(ws, 'close')
  await once(ws, 'message', { signal: AbortSignal.timeout(2000) })
  // Both heartbeat and credential syncTimer are active for an interactive shell.
  assert.ok(intervals.size >= 1)
  await Promise.race([closed, delay(1500).then(() => assert.fail('interactive shell missing pong must close'))])
  await until(() => shell.liveShellTokens().length === 0)
  assert.equal(intervals.size, 0, 'heartbeat and sync timers must both be cleared on disconnect')
  assert.equal((await shell.issueTicket('vm-01', { login: false })).ok, true)
})

test('interactive shell applies high-water backpressure when client cannot drain output', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-shell-bp-'))
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', runtime: { type: 'docker' }, proxy: { id: 'local', scheme: 'local' } }),
  )
  let engineStream = null
  const sockets = new Set()
  const engine = http.createServer(async (req, res) => {
    for await (const _chunk of req) {
      // drain
    }
    res.setHeader('content-type', 'application/json')
    if (/^\/containers\/[^/]+\/exec$/.test(req.url)) {
      res.writeHead(201).end(JSON.stringify({ Id: 'a'.repeat(64) }))
    } else {
      res.end('{}')
    }
  })
  engine.on('upgrade', (_req, socket) => {
    engineStream = socket
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\nready\r\n')
  })
  const shell = createSlotShell({
    projectRoot: root,
    checkClaude: async () => {},
    heartbeatIntervalMs: 5_000,
    logger: { warn() {} },
  })
  const panel = http.createServer()
  panel.on('upgrade', (req, socket, head) => shell.handleUpgrade(req, socket, head))
  for (const server of [engine, panel]) {
    server.on('connection', (socket) => {
      sockets.add(socket)
      socket.on('close', () => sockets.delete(socket))
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
  }
  const connect = net.connect
  let pauseCalls = 0
  let resumeCalls = 0
  let trackingBackpressure = false
  t.mock.method(net, 'connect', (...args) => {
    const s = args[0] === '/var/run/docker.sock' ? connect(engine.address().port, '127.0.0.1') : connect(...args)
    if (args[0] === '/var/run/docker.sock') {
      const origPause = s.pause.bind(s)
      const origResume = s.resume.bind(s)
      s.pause = () => {
        if (trackingBackpressure) pauseCalls += 1
        return origPause()
      }
      s.resume = () => {
        if (trackingBackpressure) resumeCalls += 1
        return origResume()
      }
    }
    return s
  })
  const issued = await shell.issueTicket('vm-01', { login: false })
  assert.equal(issued.ok, true)
  const ws = new WebSocket(`ws://127.0.0.1:${panel.address().port}/api/panel/vms/vm-01/shell?ticket=${issued.ticket}`)
  t.after(async () => {
    ws.terminate()
    for (const s of sockets) s.destroy()
    await Promise.all([engine, panel].map((server) => new Promise((resolve) => server.close(resolve))))
    fs.rmSync(root, { recursive: true, force: true })
  })
  // Wait for the hijacked TTY greeting (`ready\r\n`), skipping any earlier credential-sync error frame.
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('timed out waiting for TTY ready frame')), 2000)
    const onMsg = (raw) => {
      if (String(raw).includes('ready')) {
        clearTimeout(timer)
        ws.off('message', onMsg)
        resolve()
      }
    }
    ws.on('message', onMsg)
  })
  assert.ok(engineStream)
  // Freeze client socket reading so server ws.bufferedAmount exceeds 8 MiB high-water mark.
  trackingBackpressure = true
  ws._socket.pause()
  let receivedBytes = 0
  ws.on('message', (data) => {
    receivedBytes += Buffer.isBuffer(data) ? data.length : Buffer.byteLength(String(data))
  })
  const block = Buffer.alloc(2 << 20, 0x61)
  let sentBytes = 0
  for (let i = 0; i < 24 && pauseCalls === 0; i += 1) {
    engineStream.write(block)
    sentBytes += block.length
    await delay(10)
  }
  await until(() => pauseCalls > 0)
  assert.ok(pauseCalls >= 1, 'exec stream must pause above WS high-water mark')
  // Resume client reading and confirm the stream resumes and delivers the payload.
  ws._socket.resume()
  await until(() => resumeCalls > 0 && receivedBytes >= sentBytes)
  assert.ok(resumeCalls >= 1, 'exec stream must resume once WS buffer drains below low-water mark')
  ws.close(1000)
  await once(ws, 'close')
  await until(() => shell.liveShellTokens().length === 0)
})

test('client ping replies with pong and valid client frames reset missedPongs without protocol pong', async (t) => {
  const { shell, intervals, open } = await fixture(t)
  const { ws, closed, first } = await open({ autoPong: false })
  await first
  let appPongs = 0
  ws.on('message', (raw, isBinary) => {
    if (isBinary) return
    try {
      if (JSON.parse(String(raw)).t === 'pong') appPongs += 1
    } catch {}
  })
  // Exceed both default (3) and login (20) missed-pong limits at 30ms interval
  // while sending only application-level frames (no RFC 6455 pong).
  for (let i = 0; i < 24; i += 1) {
    if (i % 3 === 0) ws.send(JSON.stringify({ t: 'ping' }))
    else if (i % 3 === 1) ws.send(JSON.stringify({ t: 'r', c: 80, r: 24 }))
    else ws.send(JSON.stringify({ t: 'd', d: '' }))
    await delay(30)
  }
  assert.equal(ws.readyState, WebSocket.OPEN, 'valid client frames must keep the login socket alive')
  assert.ok(appPongs >= 6, `expected application pong replies, got ${appPongs}`)
  const echoed = once(ws, 'message', { signal: AbortSignal.timeout(1000) })
  ws.send(JSON.stringify({ t: 'd', d: 'still-alive\r' }))
  assert.equal(String((await echoed)[0]), 'still-alive\r')
  ws.close(1000)
  await closed
  await until(() => shell.liveShellTokens().length === 0)
  assert.equal(intervals.size, 0)
})

test('login shell tolerates far more missed pongs than interactive shell before reaping', async (t) => {
  const { shell, open } = await fixture(t)
  const quietLogin = await open({ autoPong: false })
  await quietLogin.first
  // At 30ms interval, 3 missed pongs would kill the socket by ~120ms; login tolerates 20 (~600ms).
  await delay(210)
  assert.equal(quietLogin.ws.readyState, WebSocket.OPEN, 'login shell must survive brief missed-pong windows')
  await Promise.race([
    quietLogin.closed,
    delay(1500).then(() => assert.fail('login shell must still reap after 20 missed pongs')),
  ])
  await until(() => shell.liveShellTokens().length === 0)
})

test('heartbeat stays active during login commit onEnd and clears before ws.close', async (t) => {
  process.env.KIN_LOGIN_COMMIT_DEADLINE_MS = '30000'
  t.after(() => delete process.env.KIN_LOGIN_COMMIT_DEADLINE_MS)
  const intervals = new Set()
  const origSetInterval = globalThis.setInterval
  const origClearInterval = globalThis.clearInterval
  t.mock.method(globalThis, 'setInterval', (...args) => {
    const timer = origSetInterval(...args)
    intervals.add(timer)
    return timer
  })
  t.mock.method(globalThis, 'clearInterval', (timer) => {
    intervals.delete(timer)
    return origClearInterval(timer)
  })
  const harness = buildLoginHarness(t)
  let releaseImport
  const importStarted = new Promise((resolve) => {
    releaseImport = resolve
  })
  let finishImport
  const { ws } = await openLoginShell(t, harness, {
    heartbeatIntervalMs: 30,
    importOauth: async () => {
      releaseImport()
      await new Promise((resolve) => {
        finishImport = resolve
      })
      return { ok: true, official_cc_bootstrap: null }
    },
  })
  const frames = []
  let protoPingsDuringCommit = 0
  let inCommit = false
  ws.on('ping', () => {
    if (inCommit) protoPingsDuringCommit += 1
  })
  ws.on('message', (raw) => frames.push(JSON.parse(String(raw))))
  const closed = once(ws, 'close')
  await importStarted
  inCommit = true
  // During the commit wait, protocol pings must keep firing and app-level ping must get pong.
  ws.send(JSON.stringify({ t: 'ping' }))
  await delay(140)
  assert.ok(protoPingsDuringCommit >= 2, `expected protocol pings during commit, got ${protoPingsDuringCommit}`)
  assert.ok(
    frames.some((f) => f.t === 'pong'),
    'expected app-level pong reply while login commit is running',
  )
  inCommit = false
  finishImport()
  await closed
  assert.ok(frames.some((f) => f.t === 'login' && f.ok === true))
  assert.ok(frames.some((f) => f.t === 'exit' && f.code === 0))
  assert.equal(intervals.size, 0, 'heartbeat interval must be cleared once commit closes WS')
})

test('login commit passes remaining-budget timeoutMs (capped at 30s) to inspectExec and capture', async (t) => {
  process.env.KIN_LOGIN_COMMIT_DEADLINE_MS = '45000'
  t.after(() => delete process.env.KIN_LOGIN_COMMIT_DEADLINE_MS)
  const delays = []
  const origSetTimeout = globalThis.setTimeout
  t.mock.method(globalThis, 'setTimeout', (fn, ms, ...rest) => {
    delays.push(ms)
    return origSetTimeout(fn, ms, ...rest)
  })
  const harness = buildLoginHarness(t)
  const { ws } = await openLoginShell(t, harness, {
    importOauth: async () => ({ ok: true, official_cc_bootstrap: null }),
  })
  const frames = []
  ws.on('message', (raw) => frames.push(JSON.parse(String(raw))))
  const deadline = Date.now() + 10_000
  while (Date.now() < deadline) {
    if (frames.some((f) => f.t === 'login' || f.t === 'error')) break
    await delay(50)
  }
  assert.ok(frames.some((f) => f.t === 'login' && f.ok === true))
  // inspectExec + readNativeLoginOauth capture both use stepTimeoutMs() (~30_000), not default 10_000.
  assert.ok(
    delays.some((ms) => ms === 30_000),
    `expected 30000ms commit step timeout, got ${JSON.stringify(delays)}`,
  )
  assert.equal(
    delays.filter((ms) => ms === 30_000).length >= 2,
    true,
    `expected both inspectExec and readNativeLoginOauth to receive 30000ms timeout, got ${JSON.stringify(delays)}`,
  )
})
