import assert from 'node:assert/strict'
import { generateKeyPairSync } from 'node:crypto'
import { EventEmitter, once } from 'node:events'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import ssh2 from 'ssh2'
import { ClusterManager, HEALTH_STALE_MS } from '../../src/lib/cluster/cluster-manager.mjs'
import { resetHandoverForTests, setHandoverRole } from '../../src/lib/core/handover.mjs'
import { SocketRelay } from '../../src/lib/cluster/socket-relay.mjs'
import {
  acquireBridgeSlot,
  connectUnixSocket,
  execCollect,
  MAX_LONG_BRIDGE_SESSIONS,
  SshLink,
} from '../../src/lib/cluster/ssh-link.mjs'

const { Client, Server } = ssh2
const DOCKER = '/var/run/docker.sock'
const { privateKey } = generateKeyPairSync('rsa', {
  modulusLength: 2048,
  privateKeyEncoding: { type: 'pkcs1', format: 'pem' },
})

async function within(promise, ms = 400) {
  let timer
  try {
    return await Promise.race([
      promise.then(
        (result) => ({ settled: true, result }),
        (err) => ({ settled: true, code: err.code, reason: err.reason }),
      ),
      new Promise((resolve) => {
        timer = setTimeout(() => resolve({ settled: false }), ms)
      }),
    ])
  } finally {
    clearTimeout(timer)
  }
}

/** Real ssh2 server whose sshd refuses direct-streamlocal, like OpenSSH 7.4 nodes. */
async function loopback(t, { rejectTarget = false, http = false, execDelayMs = 0 } = {}) {
  const peers = new Set()
  const state = { exec: 0, bridge: 0, sessions: 0, peerCloses: 0 }
  const server = new Server({ hostKeys: [privateKey] }, (peer) => {
    peers.add(peer)
    peer.on('error', () => {})
    peer.on('close', () => peers.delete(peer))
    peer.on('authentication', (ctx) => ctx.accept())
    if (rejectTarget) peer.on('openssh.streamlocal', (_accept, reject) => reject())
    peer.on('session', (accept) => {
      const session = accept()
      session.on('exec', async (accept, _reject, { command }) => {
        state.exec += 1
        if (execDelayMs) await delay(execDelayMs)
        const stream = accept()
        stream.resume()
        stream.on('error', () => {})
        if (command.startsWith('command -v')) {
          stream.write('/usr/bin/docker\n/usr/bin/socat\n')
          stream.exit(0)
          stream.end()
          return
        }
        if (command !== 'exec docker system dial-stdio' && !command.startsWith('exec socat')) {
          stream.exit(0)
          stream.end()
          return
        }
        state.bridge += 1
        state.sessions += 1
        stream.once('close', () => {
          state.sessions -= 1
          state.peerCloses += 1
        })
        if (http) {
          stream.once('data', (request) => {
            const body = request.toString().startsWith('GET /_ping ') ? 'OK' : '{"Containers":0,"ContainersRunning":0}'
            stream.end(`HTTP/1.1 200 OK\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n${body}`)
          })
        }
      })
    })
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const client = new Client()
  client.on('error', () => {})
  client.connect({ host: '127.0.0.1', port: server.address().port, username: 'fixture', readyTimeout: 1500 })
  await once(client, 'ready')
  t.after(async () => {
    client.end()
    for (const peer of peers) peer.end()
    await new Promise((resolve) => server.close(resolve))
  })
  return { client, state }
}

function managerFor(client, platform = 'linux') {
  const manager = Object.create(ClusterManager.prototype)
  manager.links = new Map([['n1', { state: 'ready', client, hostKey: null, snapshot: () => ({ state: 'ready' }) }]])
  manager.health = new Map()
  manager.bridges = new Map()
  manager.hostFacts = new Map()
  manager.nodePlatform = () => platform
  manager.vmsOnNode = () => []
  manager.logger = { log() {}, warn() {} }
  return manager
}

test('numeric CONNECT_FAILED from ssh2 is a real answer, not a reason to open exec bridges', async (t) => {
  const { client, state } = await loopback(t, { rejectTarget: true })
  // ssh2 calls reject() with CONNECT_FAILED (2); the old string compare never matched.
  const before = state.exec
  const result = await within(connectUnixSocket(client, '/not-present'), 800)
  assert.equal(result.settled, true)
  assert.equal(result.code, 'streamlocal_failed')
  assert.equal(result.reason, 'CONNECT_FAILED')
  assert.equal(state.exec - before, 0)
})

test('closing an unread bridge returns its slot, so short probes never exhaust the link', async (t) => {
  const { client, state } = await loopback(t)
  for (let i = 0; i < 8; i += 1) {
    const probe = await connectUnixSocket(client, DOCKER, { docker: true })
    probe.close() // never read: the old code waited for 'end' forever and kept the slot
    await delay(30)
  }
  const ninth = await within(connectUnixSocket(client, DOCKER, { docker: true }), 800)
  assert.equal(ninth.settled, true)
  assert.equal(ninth.code, undefined)
  ninth.result.destroy()
  await delay(50)
  assert.equal(state.sessions, 0)
})

test('a full link answers bridge_wait_timeout within the deadline and does not re-probe', async (t) => {
  const { client, state } = await loopback(t)
  const held = await Promise.all(Array.from({ length: 6 }, () => connectUnixSocket(client, DOCKER, { docker: true })))
  const execBefore = state.exec
  const started = Date.now()
  const waiting = await within(connectUnixSocket(client, DOCKER, { docker: true, waitMs: 150 }), 1000)
  assert.equal(waiting.settled, true)
  assert.equal(waiting.code, 'bridge_wait_timeout')
  assert.ok(Date.now() - started < 900)
  assert.equal(state.exec, execBefore, 'a busy link must not drop the cached transport and probe tools again')
  for (const stream of held) stream.destroy()
  // Capacity is back once the holders are gone.
  const after = await within(connectUnixSocket(client, DOCKER, { docker: true, waitMs: 500 }), 1000)
  assert.equal(after.code, undefined)
  after.result.destroy()
})

test('long-lived relays leave one slot for short operations', async (t) => {
  const { client } = await loopback(t)
  const longs = await Promise.all(
    Array.from({ length: 5 }, () => connectUnixSocket(client, DOCKER, { docker: true, long: true })),
  )
  const sixthLong = within(connectUnixSocket(client, DOCKER, { docker: true, long: true, waitMs: 150 }), 800)
  const short = await within(connectUnixSocket(client, DOCKER, { docker: true, waitMs: 150 }), 800)
  assert.equal(short.code, undefined, 'health/API calls still get the reserved slot')
  assert.equal((await sixthLong).code, 'bridge_wait_timeout')
  short.result.destroy()
  for (const stream of longs) stream.destroy()
})

test('a waiter cancelled by its caller leaves the queue and never opens a bridge', async (t) => {
  const { client, state } = await loopback(t)
  const held = await Promise.all(Array.from({ length: 6 }, () => connectUnixSocket(client, DOCKER, { docker: true })))
  const bridgesBefore = state.bridge
  const abort = new AbortController()
  const pending = within(connectUnixSocket(client, DOCKER, { docker: true, signal: abort.signal }), 800)
  await delay(20)
  abort.abort()
  assert.equal((await pending).code, 'bridge_wait_aborted')
  held[0].destroy()
  await delay(300)
  assert.equal(state.bridge, bridgesBefore)
  for (const stream of held.slice(1)) stream.destroy()
})

test('relay whose local client hung up while queued does not open a bridge afterwards', async (t) => {
  const { client, state } = await loopback(t)
  const held = await Promise.all(Array.from({ length: 6 }, () => connectUnixSocket(client, DOCKER, { docker: true })))
  const relay = new SocketRelay({
    socketPath: '/fixture-listener',
    remotePath: DOCKER,
    docker: true,
    getClient: () => client,
  })
  const local = new EventEmitter()
  local.destroyed = false
  local.destroy = () => {
    local.destroyed = true
    local.emit('close')
  }
  const pending = relay._relay(local)
  await delay(30)
  local.destroy()
  assert.equal((await within(pending, 400)).settled, true, 'the queued relay gives up as soon as its client is gone')
  held[0].destroy()
  await delay(300)
  assert.equal(state.bridge, 6)
  for (const stream of held.slice(1)) stream.destroy()
})

test('waiters fail fast when the SSH connection drops', async (t) => {
  const { client } = await loopback(t)
  const held = await Promise.all(Array.from({ length: 6 }, () => connectUnixSocket(client, DOCKER, { docker: true })))
  const pending = within(connectUnixSocket(client, DOCKER, { docker: true, waitMs: 5000 }), 1500)
  await delay(20)
  client.end()
  assert.equal((await pending).code, 'bridge_link_closed')
  for (const stream of held) stream.destroy()
})

test('execCollect deadline covers a slow channel open', async (t) => {
  const { client } = await loopback(t, { execDelayMs: 400 })
  const started = Date.now()
  const result = await within(execCollect(client, 'true', { timeoutMs: 100 }), 1000)
  assert.equal(result.code, 'exec_timeout')
  assert.ok(Date.now() - started < 350, 'the timer starts when the command is issued, not when the channel opens')
})

test('eight health cycles on an old-OpenSSH node all complete and refresh the snapshot', async (t) => {
  const { client, state } = await loopback(t, { http: true })
  const manager = managerFor(client)
  let previous = null
  for (let round = 0; round < 8; round += 1) {
    assert.equal((await within(manager._checkHealth('n1'), 3000)).settled, true, `round ${round + 1}`)
    const snapshot = manager.health.get('n1')
    assert.equal(snapshot.docker.ok, true)
    assert.notEqual(snapshot, previous)
    previous = snapshot
  }
  await delay(50)
  assert.equal(state.sessions, 0)
})

test('concurrent health checks for one node share a single run', async (t) => {
  const { client, state } = await loopback(t, { http: true })
  const manager = managerFor(client)
  await manager._checkHealth('n1')
  const execBefore = state.exec
  await Promise.all([manager._checkHealth('n1'), manager._checkHealth('n1'), manager._checkHealth('n1')])
  const perRun = state.exec - execBefore
  await manager._checkHealth('n1')
  assert.equal(state.exec - execBefore - perRun, perRun, 'three overlapping calls cost one run')
})

test('a health snapshot older than two probe cycles is reported as stale, not green', () => {
  const manager = managerFor(null)
  manager.repo = { directLinks: () => new Map() }
  manager.installs = new Map()
  const old = new Date(Date.now() - HEALTH_STALE_MS - 1000).toISOString()
  manager.health.set('n1', { docker: { ok: true, error: null }, latency_ms: 5, checked_at: old })
  const view = manager._view({ id: 'n1' })
  assert.equal(view.health.stale, true)
  assert.equal(view.health.docker.ok, false)
  assert.match(view.health.docker.error, /过期/)
  manager.health.set('n1', { docker: { ok: true, error: null }, latency_ms: 5, checked_at: new Date().toISOString() })
  assert.equal(manager._view({ id: 'n1' }).health.docker.ok, true)
})

test('a healthy bridge keeps listeners it did not attach', async () => {
  const foreign = []
  const stream = new EventEmitter()
  stream.stderr = new EventEmitter()
  stream.close = () => stream.emit('close')
  const client = new EventEmitter()
  client.openssh_forwardOutStreamLocal = (_target, callback) =>
    callback(Object.assign(new Error('administratively prohibited'), { reason: 1 }))
  client.exec = (command, callback) => {
    if (command.startsWith('command -v')) {
      const probe = new EventEmitter()
      probe.stderr = new EventEmitter()
      probe.close = () => probe.emit('close')
      callback(null, probe)
      queueMicrotask(() => {
        probe.emit('data', Buffer.from('/usr/bin/docker\n'))
        probe.emit('exit', 0)
        probe.emit('close')
      })
      return
    }
    // Listeners other code attached to the channel before the bridge settled.
    stream.on('exit', () => foreign.push('exit'))
    stream.on('close', () => foreign.push('close'))
    callback(null, stream)
  }
  const bridged = await connectUnixSocket(client, DOCKER, { docker: true })
  assert.equal(bridged, stream)
  stream.emit('exit', 0)
  stream.emit('close')
  assert.deepEqual(foreign, ['exit', 'close'])
})

test('SshLink destroys jump socket if stopped while resolveTarget is in flight', async () => {
  let resolveTargetPromise
  const link = new SshLink({
    id: 'n-jump',
    resolveTarget: () =>
      new Promise((resolve) => {
        resolveTargetPromise = resolve
      }),
  })
  link.start()
  link.stop()
  let destroyed = false
  resolveTargetPromise({
    host: '127.0.0.1',
    port: 22,
    username: 'root',
    authType: 'password',
    password: 'secret',
    sock: {
      destroy() {
        destroyed = true
      },
    },
  })
  await delay(20)
  assert.equal(destroyed, true)
})

test('ensureSlotRelays stops partially started relay when sibling start fails', async () => {
  const manager = Object.create(ClusterManager.prototype)
  manager.slotRelays = new Map()
  manager.links = new Map([['n1', { state: 'ready', client: null }]])
  manager.socketDir = '/tmp/nonexistent-r4-slot-relays'
  const origStart = SocketRelay.prototype.start
  const origStop = SocketRelay.prototype.stop
  let startCalls = 0
  let stopCalls = 0
  SocketRelay.prototype.start = async function () {
    startCalls += 1
    if (startCalls === 2) throw new Error('worker relay bind failed')
  }
  SocketRelay.prototype.stop = async function () {
    stopCalls += 1
  }
  try {
    await assert.rejects(() => manager.ensureSlotRelays('n1', 'vm-1'), /worker relay bind failed/)
    assert.equal(stopCalls, 2)
    assert.equal(manager.slotRelays.has('vm-1'), false)
  } finally {
    SocketRelay.prototype.start = origStart
    SocketRelay.prototype.stop = origStop
  }
})

// ---- blue/green: relay socket paths belong to the leader only ----

function tmpSocketDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-fence-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  return dir
}

async function canConnect(socketPath) {
  return new Promise((resolve) => {
    const sock = net.connect(socketPath)
    sock.once('connect', () => {
      sock.destroy()
      resolve(true)
    })
    sock.once('error', () => resolve(false))
  })
}

test('a controller that handed over cannot (re)bind a relay path, so it never steals the leader socket', async (t) => {
  const dir = tmpSocketDir(t)
  const socketPath = path.join(dir, 'n1', 'docker.sock')
  const leader = new SocketRelay({ socketPath, remotePath: DOCKER, getClient: () => null, docker: true })
  await leader.start()
  t.after(() => leader.stop())
  const draining = new SocketRelay({
    socketPath,
    remotePath: DOCKER,
    getClient: () => null,
    docker: true,
    canBind: () => false,
  })
  await assert.rejects(() => draining.start(), { code: 'relay_not_leader' })
  await assert.rejects(() => draining.restart(), { code: 'relay_not_leader' })
  assert.equal(leader.alive(), true)
  assert.equal(await canConnect(socketPath), true)
})

test('alive() is false when the file at the path is a different socket that reused our inode number', async (t) => {
  const dir = tmpSocketDir(t)
  const relay = new SocketRelay({ socketPath: path.join(dir, 'k.sock'), remotePath: '/x', getClient: () => null })
  await relay.start()
  t.after(() => relay.stop())
  const st = fs.lstatSync(relay.socketPath)
  assert.equal(relay._isOurs(st), true)
  const reused = { isSocket: () => true, ino: st.ino, dev: st.dev, ctimeMs: st.ctimeMs + 1000 }
  assert.equal(relay._isOurs(reused), false, 'same inode number, different file')
})

test('restart() on a relay that lost leadership refuses before touching its own socket', async (t) => {
  const dir = tmpSocketDir(t)
  let leader = true
  const relay = new SocketRelay({
    socketPath: path.join(dir, 'k.sock'),
    remotePath: '/x',
    getClient: () => null,
    canBind: () => leader,
  })
  await relay.start()
  t.after(() => relay.stop())
  leader = false
  await assert.rejects(() => relay.restart(), { code: 'relay_not_leader' })
  assert.equal(relay.alive(), true, 'a denied restart must not have stopped the relay first')
  assert.equal(await canConnect(relay.socketPath), true)
})

test('stop() leaves a path whose file only reuses our inode number', async (t) => {
  const dir = tmpSocketDir(t)
  const relay = new SocketRelay({ socketPath: path.join(dir, 'k.sock'), remotePath: '/x', getClient: () => null })
  await relay.start()
  const real = fs.lstatSync
  // Same inode number and device, newer ctime: what a peer that unlinked our file and bound its own looks like.
  t.mock.method(fs, 'lstatSync', (target, ...rest) => {
    const st = real.call(fs, target, ...rest)
    if (target !== relay.socketPath) return st
    return Object.assign(Object.create(Object.getPrototypeOf(st)), st, { ctimeMs: st.ctimeMs + 1000 })
  })
  await relay.stop()
  assert.equal(fs.existsSync(relay.socketPath), true, 'the file at the path was not ours to remove')
})

test("a ClusterManager's default canBind follows the blue/green role", (t) => {
  t.after(() => resetHandoverForTests())
  const manager = new ClusterManager({ repo: {}, dataDir: tmpSocketDir(t) })
  assert.equal(manager._mayBind(), true)
  setHandoverRole('draining')
  assert.equal(manager._mayBind(), false)
  setHandoverRole('standby')
  assert.equal(manager._mayBind(), false)
  setHandoverRole('leader')
  assert.equal(manager._mayBind(), true)
})

test('dropSlotRelays on a draining controller leaves the slot socket directory to the leader', async (t) => {
  const dir = tmpSocketDir(t)
  const manager = Object.create(ClusterManager.prototype)
  manager.canBind = () => false
  manager.slotRelays = new Map()
  const slotDir = path.join(dir, 'n1', 'slots', 'vm-1')
  fs.mkdirSync(slotDir, { recursive: true })
  fs.writeFileSync(path.join(slotDir, 'kernel.sock'), '')
  const stops = []
  const stub = { stop: async (opts) => stops.push(opts) }
  manager.slotRelays.set('vm-1', {
    nodeId: 'n1',
    paths: { kernel: path.join(slotDir, 'kernel.sock'), worker: path.join(slotDir, 'worker.sock') },
    kernel: stub,
    worker: stub,
  })
  await manager.dropSlotRelays('vm-1')
  assert.equal(fs.existsSync(path.join(slotDir, 'kernel.sock')), true)
  assert.deepEqual(stops, [{ unlink: false }, { unlink: false }])
  assert.equal(manager.slotRelays.has('vm-1'), false)
})

async function orphanBridgePath(socketPath) {
  // What a draining peer leaves behind: it unlinked our socket, bound its own, then went away.
  fs.rmSync(socketPath, { force: true })
  const thief = net.createServer()
  await new Promise((resolve) => thief.listen(socketPath, resolve))
  await new Promise((resolve) => thief.close(resolve))
}

test('health check rebinds an orphaned docker bridge on the leader', async (t) => {
  const { client } = await loopback(t, { http: true })
  const manager = managerFor(client)
  manager.socketDir = tmpSocketDir(t)
  manager.canBind = () => true
  const bridge = new SocketRelay({
    socketPath: manager.bridgeSocketPath('n1'),
    remotePath: DOCKER,
    docker: true,
    getClient: () => client,
    canBind: () => manager._mayBind(),
  })
  manager.bridges.set('n1', bridge)
  await bridge.start()
  t.after(() => bridge.stop())
  await manager._checkHealth('n1')
  assert.equal(manager.health.get('n1').docker.ok, true)
  await orphanBridgePath(bridge.socketPath)
  assert.equal(bridge.alive(), false)
  await manager._checkHealth('n1')
  assert.equal(manager.health.get('n1').docker.ok, true, 'rebound within one health run')
  assert.equal(bridge.alive(), true)
})

test('a draining controller reports a broken bridge but does not rebind it', async (t) => {
  const { client } = await loopback(t, { http: true })
  const manager = managerFor(client)
  manager.socketDir = tmpSocketDir(t)
  manager.canBind = () => false
  const bridge = new SocketRelay({
    socketPath: manager.bridgeSocketPath('n1'),
    remotePath: DOCKER,
    docker: true,
    getClient: () => client,
  })
  manager.bridges.set('n1', bridge)
  await bridge.start()
  t.after(() => bridge.stop({ unlink: false }))
  bridge.canBind = () => manager._mayBind()
  let restarts = 0
  bridge.restart = async () => {
    restarts += 1
  }
  await orphanBridgePath(bridge.socketPath)
  await manager._checkHealth('n1')
  const docker = manager.health.get('n1').docker
  assert.equal(docker.ok, false)
  assert.equal(docker.stage, 'relay')
  assert.equal(restarts, 0, 'the health check itself must not try to rebind when it is not the leader')
  assert.equal(fs.existsSync(bridge.socketPath), false, 'the path is left for the leader')
})

test('a draining controller still reports a lost relay as broken while the session pool is saturated', async (t) => {
  const { client } = await loopback(t, { http: true })
  const manager = managerFor(client)
  manager.socketDir = tmpSocketDir(t)
  manager.canBind = () => false
  const bridge = new SocketRelay({
    socketPath: manager.bridgeSocketPath('n1'),
    remotePath: DOCKER,
    docker: true,
    getClient: () => client,
  })
  manager.bridges.set('n1', bridge)
  await bridge.start()
  t.after(() => bridge.stop({ unlink: false }))
  bridge.canBind = () => manager._mayBind()
  await orphanBridgePath(bridge.socketPath)
  const held = []
  for (let i = 0; i < MAX_LONG_BRIDGE_SESSIONS; i += 1) held.push(await acquireBridgeSlot(client, { long: true }))
  t.after(() => {
    for (const release of held) release()
  })
  await manager._checkHealth('n1')
  const docker = manager.health.get('n1').docker
  assert.equal(docker.ok, false, 'busy only excuses a relay that still holds its path')
  assert.equal(docker.relay?.busy, undefined)
})

test('stop() after a start denied to a non-leader leaves the leader socket in place', async (t) => {
  const dir = tmpSocketDir(t)
  const socketPath = path.join(dir, 'kernel.sock')
  const leader = net.createServer()
  await new Promise((resolve) => leader.listen(socketPath, resolve))
  t.after(() => new Promise((resolve) => leader.close(resolve)))
  const draining = new SocketRelay({ socketPath, remotePath: '/x', getClient: () => null, canBind: () => false })
  await assert.rejects(() => draining.start(), { code: 'relay_not_leader' })
  await draining.stop()
  assert.equal(fs.existsSync(socketPath), true)
  assert.equal(await canConnect(socketPath), true)
})

test('ensureSlotRelays on a draining controller leaves the leader slot sockets in place', async (t) => {
  const manager = Object.create(ClusterManager.prototype)
  manager.canBind = () => false
  manager.slotRelays = new Map()
  manager.links = new Map([['n1', { state: 'ready', client: null }]])
  manager.socketDir = tmpSocketDir(t)
  const paths = manager.slotRelayPaths('n1', 'vm-new')
  const leaders = []
  for (const p of [paths.kernel, paths.worker]) {
    fs.mkdirSync(path.dirname(p), { recursive: true })
    const server = net.createServer()
    await new Promise((resolve) => server.listen(p, resolve))
    leaders.push(server)
  }
  t.after(() => Promise.all(leaders.map((s) => new Promise((resolve) => s.close(resolve)))))
  await assert.rejects(() => manager.ensureSlotRelays('n1', 'vm-new'), { code: 'relay_not_leader' })
  assert.equal(manager.slotRelays.has('vm-new'), false)
  assert.equal(await canConnect(paths.kernel), true)
  assert.equal(await canConnect(paths.worker), true)
})

test('a bridge that is still ours is not restarted when the ping fails upstream (no cutting live relays)', async (t) => {
  const { client } = await loopback(t, { http: true })
  const manager = managerFor(client)
  manager.socketDir = tmpSocketDir(t)
  manager.canBind = () => true
  // Local listener is ours and alive; the relay just cannot get an upstream session (as when the SSH
  // session pool is saturated), so the ping fails without the path being lost.
  const bridge = new SocketRelay({
    socketPath: manager.bridgeSocketPath('n1'),
    remotePath: DOCKER,
    docker: true,
    getClient: () => null,
    canBind: () => manager._mayBind(),
  })
  manager.bridges.set('n1', bridge)
  await bridge.start()
  t.after(() => bridge.stop())
  let restarts = 0
  bridge.restart = async () => {
    restarts += 1
  }
  await manager._checkHealth('n1')
  const docker = manager.health.get('n1').docker
  assert.equal(docker.ok, false)
  assert.equal(docker.stage, 'relay')
  assert.equal(restarts, 0)
  assert.equal(bridge.alive(), true)
})

test('a saturated SSH session pool makes the bridge busy, not the node broken, and nothing is restarted', async (t) => {
  const { client } = await loopback(t, { http: true })
  const manager = managerFor(client)
  manager.socketDir = tmpSocketDir(t)
  manager.canBind = () => true
  const bridge = new SocketRelay({
    socketPath: manager.bridgeSocketPath('n1'),
    remotePath: DOCKER,
    docker: true,
    getClient: () => client,
    canBind: () => manager._mayBind(),
  })
  manager.bridges.set('n1', bridge)
  await bridge.start()
  t.after(() => bridge.stop())
  let restarts = 0
  bridge.restart = async () => {
    restarts += 1
  }
  // Five long-lived streams (the relay's quota) are open, as with five live docker/agent relays.
  const held = []
  for (let i = 0; i < MAX_LONG_BRIDGE_SESSIONS; i += 1) held.push(await acquireBridgeSlot(client, { long: true }))
  t.after(() => {
    for (const release of held) release()
  })
  await manager._checkHealth('n1')
  const docker = manager.health.get('n1').docker
  assert.equal(docker.ok, true, 'the daemon answered and the relay still holds its path')
  assert.equal(docker.relay?.busy, true)
  assert.equal(restarts, 0)
  assert.equal(bridge.alive(), true)
})
