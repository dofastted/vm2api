import assert from 'node:assert/strict'
import { once } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { WebSocket } from 'ws'
import { createSlotShell } from '../../src/lib/vm/slot-shell.mjs'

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
