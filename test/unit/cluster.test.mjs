import { behindNat, localAddresses, parseSshClient } from '../../src/lib/cluster/local-status.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { EventEmitter } from 'node:events'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import fs from 'node:fs'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import ssh2 from 'ssh2'
import { createAuthHandler } from '../../src/lib/cluster/ssh-auth.mjs'
import {
  BACKOFF_MAX_MS,
  backoffDelayMs,
  ClusterError,
  connectSsh,
  hostKeyDigest,
  KEEPALIVE_COUNT_MAX,
  SshLink,
} from '../../src/lib/cluster/ssh-link.mjs'
import {
  buildCreateSpec,
  demuxDockerLog,
  inspectExec,
  normalizeImageRef,
  openExecTty,
} from '../../src/lib/cluster/docker-remote.mjs'
import { ClusterManager, parseNodeInput } from '../../src/lib/cluster/cluster-manager.mjs'
import { ClusterNodesRepo } from '../../src/lib/db/repos/cluster-nodes-repo.mjs'
import { createClusterRoutes } from '../../src/lib/cluster/cluster-routes.mjs'
import { tarBuffer } from '../../src/lib/cluster/tar.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

const { Server, utils } = ssh2

function frame(kind, text) {
  const payload = Buffer.from(text)
  const head = Buffer.alloc(8)
  head[0] = kind
  head.writeUInt32BE(payload.length, 4)
  return Buffer.concat([head, payload])
}

/** sshd that accepts only password `pw` for user `u`. */
async function startServer() {
  // ssh2 1.17 emits a malformed ed25519 OpenSSH key ~0.4% of the time; ECDSA keys parse every time.
  const hostKey = utils.generateKeyPairSync('ecdsa', { bits: 256 })
  const server = new Server({ hostKeys: [hostKey.private] }, (conn) => {
    conn.on('authentication', (ctx) => {
      if (ctx.method === 'password' && ctx.username === 'u' && ctx.password === 'pw') return ctx.accept()
      ctx.reject(['password'])
    })
    conn.on('ready', () => {})
    conn.on('error', () => {})
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const blob = Buffer.from(hostKey.public.split(' ')[1], 'base64')
  return { server, port: server.address().port, sha256: hostKeyDigest(blob), publicLine: hostKey.public }
}

test('backoff doubles from 1s, caps at 60s, and jitters within ±20%', () => {
  assert.equal(backoffDelayMs(0, 0.5), 1000)
  assert.equal(backoffDelayMs(3, 0.5), 8000)
  assert.equal(backoffDelayMs(20, 0.5), BACKOFF_MAX_MS)
  assert.equal(backoffDelayMs(0, 0), 800)
  assert.equal(backoffDelayMs(0, 1), 1200)
})

test('host key digest matches ssh-keygen SHA256 fingerprint', (t) => {
  const key = utils.generateKeyPairSync('ecdsa', { bits: 256 })
  let expected
  try {
    expected = execFileSync('ssh-keygen', ['-lf', '-'], { input: `${key.public}\n` })
      .toString()
      .split(' ')[1]
  } catch {
    t.skip('ssh-keygen unavailable')
    return
  }
  assert.equal(hostKeyDigest(Buffer.from(key.public.split(' ')[1], 'base64')), expected)
})

test('connectSsh pins the host key and classifies auth failures', async () => {
  const { server, port, sha256 } = await startServer()
  try {
    const probe = await connectSsh({ host: '127.0.0.1', port, username: 'u', authType: 'password', password: 'pw' })
    assert.equal(probe.hostKey.sha256, sha256)
    probe.client.end()

    const pinned = await connectSsh({
      host: '127.0.0.1',
      port,
      username: 'u',
      authType: 'password',
      password: 'pw',
      expectedSha256: sha256,
    })
    pinned.client.end()

    await assert.rejects(
      connectSsh({
        host: '127.0.0.1',
        port,
        username: 'u',
        authType: 'password',
        password: 'pw',
        expectedSha256: `SHA256:${'A'.repeat(43)}`,
      }),
      (err) => err.code === 'host_key_mismatch',
    )
    await assert.rejects(
      connectSsh({ host: '127.0.0.1', port, username: 'u', authType: 'password', password: 'nope' }),
      (err) => err.code === 'auth_failed',
    )
  } finally {
    server.close()
  }
})

// The console treats any 401 from /api/panel/* as an expired panel session and redirects to login,
// so a wrong SSH password for the target host must not surface as 401.
test('connectSsh reports a wrong SSH credential without the panel-session 401', async () => {
  const { server, port } = await startServer()
  try {
    await assert.rejects(
      connectSsh({ host: '127.0.0.1', port, username: 'u', authType: 'password', password: 'nope' }),
      (err) => err.code === 'auth_failed' && err.status === 422,
    )
  } finally {
    server.close()
  }
})

test('auth plan never offers a method the server stopped allowing', () => {
  const tried = []
  const handler = createAuthHandler({ username: 'u', authType: 'password', password: 'pw' })
  handler(null, null, (m) => tried.push(m && m.type))
  // Server says only publickey remains: password-family methods must not be sent.
  handler(['publickey'], false, (m) => tried.push(m))
  assert.deepEqual(tried, ['password', false])

  const kbd = []
  const h2 = createAuthHandler({ username: 'u', authType: 'password', password: 'pw' })
  h2(null, null, (m) => kbd.push(m.type))
  h2(['keyboard-interactive'], false, (m) => kbd.push(m.type))
  assert.deepEqual(kbd, ['password', 'keyboard-interactive'])
})

function fakeTimers() {
  const pending = []
  return {
    pending,
    setTimer: (fn, ms) => {
      const handle = { fn, ms }
      pending.push(handle)
      return handle
    },
    clearTimer: (handle) => {
      const i = pending.indexOf(handle)
      if (i >= 0) pending.splice(i, 1)
    },
  }
}

test('SshLink stops on fatal errors but backs off on transient ones', async () => {
  const timers = fakeTimers()
  let nextError = new ClusterError(502, 'ssh_connect_failed', 'refused')
  const link = new SshLink({
    id: 'n1',
    random: () => 0.5,
    ...timers,
    resolveTarget: async () => {
      throw nextError
    },
  })
  link.start()
  await new Promise((r) => setImmediate(r))
  assert.equal(link.state, 'backoff')
  assert.equal(timers.pending.length, 1)
  assert.equal(timers.pending[0].ms, 1000)

  nextError = new ClusterError(409, 'host_key_mismatch', 'mismatch')
  timers.pending.shift().fn()
  await new Promise((r) => setImmediate(r))
  assert.equal(link.state, 'error')
  assert.equal(link.error.code, 'host_key_mismatch')
  assert.equal(timers.pending.length, 0, 'fatal errors must not schedule a retry')

  nextError = new ClusterError(502, 'ssh_connect_failed', 'refused')
  link.reconnect()
  await new Promise((r) => setImmediate(r))
  assert.equal(link.state, 'backoff')
  assert.equal(link.attempt, 1, 'operator reconnect restarts the backoff ladder')
  link.stop()
  assert.equal(timers.pending.length, 0)
})

test('SshLink returns to backoff when an established connection drops', async () => {
  const { server, port, sha256 } = await startServer()
  const timers = fakeTimers()
  const link = new SshLink({
    id: 'n2',
    ...timers,
    resolveTarget: async () => ({
      host: '127.0.0.1',
      port,
      username: 'u',
      authType: 'password',
      password: 'pw',
      expectedSha256: sha256,
    }),
  })
  try {
    const ready = new Promise((resolve) =>
      link.once('state', function wait(s) {
        if (s === 'ready') resolve()
        else link.once('state', wait)
      }),
    )
    link.start()
    await ready
    const dropped = new Promise((resolve) => link.once('state', resolve))
    link.client._sock.destroy()
    assert.equal(await dropped, 'backoff')
    assert.equal(timers.pending.length, 1)
  } finally {
    link.stop()
    server.close()
  }
})

test('docker log demux splits stdout/stderr frames and drops a cut tail', () => {
  const buf = Buffer.concat([frame(1, 'out\n'), frame(2, 'err\n'), frame(1, 'partial').subarray(0, 10)])
  assert.deepEqual(demuxDockerLog(buf), [
    { stream: 'stdout', text: 'out\n' },
    { stream: 'stderr', text: 'err\n' },
  ])
})

test('image refs get :latest only when untagged', () => {
  assert.equal(normalizeImageRef('nginx'), 'nginx:latest')
  assert.equal(normalizeImageRef('nginx:alpine'), 'nginx:alpine')
  assert.equal(normalizeImageRef('registry.local:5000/app'), 'registry.local:5000/app:latest')
  assert.equal(normalizeImageRef('app@sha256:abc'), 'app@sha256:abc')
})

test('create spec maps ports/env and rejects malformed input', () => {
  const spec = buildCreateSpec({ image: 'nginx', name: 'web', ports: ['8080:80', '127.0.0.1:53:53/udp'], env: ['A=1'] })
  assert.deepEqual(spec.body.HostConfig.PortBindings, {
    '80/tcp': [{ HostIp: '', HostPort: '8080' }],
    '53/udp': [{ HostIp: '127.0.0.1', HostPort: '53' }],
  })
  assert.deepEqual(spec.body.Env, ['A=1'])
  assert.equal(spec.body.HostConfig.RestartPolicy.Name, 'unless-stopped')
  assert.throws(() => buildCreateSpec({ image: 'nginx', ports: ['80'] }), { code: 'invalid_port' })
  assert.throws(() => buildCreateSpec({ image: 'nginx', ports: ['70000:80'] }), { code: 'invalid_port' })
  assert.throws(() => buildCreateSpec({ image: 'nginx', env: ['1BAD=x'] }), { code: 'invalid_env' })
  assert.throws(() => buildCreateSpec({ image: 'nginx; rm -rf /' }), { code: 'invalid_image' })
})

test('node input requires a well-formed pinned fingerprint on create', () => {
  const base = { host: '203.0.113.9', username: 'ubuntu', auth_type: 'password', password: 'x' }
  assert.equal(parseNodeInput(base).port, 22)
  assert.throws(() => parseNodeInput(base, { requireHostKey: true }), { code: 'missing_host_key' })
  assert.throws(() => parseNodeInput({ ...base, host: 'https://x' }), { code: 'invalid_host' })
  assert.throws(() => parseNodeInput({ ...base, auth_type: 'key', private_key: 'garbage' }), {
    code: 'invalid_private_key',
  })
})

test('shell tickets are single-use and bound to one node', () => {
  const manager = new ClusterManager({ repo: {}, dataDir: '/tmp' })
  manager.links.set('a', { state: 'ready', client: {} })
  manager.links.set('b', { state: 'ready', client: {} })
  const { ticket } = manager.issueShellTicket('a')
  assert.equal(manager.consumeShellTicket(ticket, 'b'), false)
  const second = manager.issueShellTicket('a').ticket
  assert.equal(manager.consumeShellTicket(second, 'a'), true)
  assert.equal(manager.consumeShellTicket(second, 'a'), false)
  manager.links.set('c', { state: 'backoff', client: null })
  assert.throws(() => manager.issueShellTicket('c'), { code: 'node_not_ready' })
})

/** Link double: reconnect() lands on `next` (or stays connecting) and counts attempts. */
function fakeLink(state, next) {
  const link = new EventEmitter()
  Object.assign(link, { state, client: state === 'ready' ? {} : null, error: null, reconnects: 0 })
  link.snapshot = () => ({ state: link.state })
  link.reconnect = () => {
    link.reconnects += 1
    link.state = 'connecting'
    link.emit('state', 'connecting')
    if (!next) return
    setImmediate(() => {
      link.state = next
      link.client = next === 'ready' ? {} : null
      link.error = next === 'ready' ? null : { code: 'ssh_timeout', message: 'SSH 握手超时' }
      link.emit('state', next)
    })
  }
  return link
}

test('a node only counts as gone when it is missing or a fresh connect attempt fails', async () => {
  const nodes = new Set(['up', 'down', 'back', 'slow', 'gated'])
  const manager = new ClusterManager({ repo: { get: (id) => (nodes.has(id) ? { id } : null) }, dataDir: '/tmp' })
  assert.deepEqual(await manager.confirmNodeUnreachable('gone'), { state: 'missing', error: null })

  manager.links.set('up', fakeLink('ready'))
  await assert.rejects(manager.confirmNodeUnreachable('up'), { status: 409, code: 'node_reachable' })
  assert.equal(manager.links.get('up').reconnects, 0)

  manager.links.set('down', fakeLink('backoff', 'backoff'))
  assert.deepEqual(await manager.confirmNodeUnreachable('down'), { state: 'backoff', error: 'ssh_timeout' })
  assert.equal(manager.links.get('down').reconnects, 1, 'a stale backoff is re-checked, not trusted')

  manager.links.set('back', fakeLink('backoff', 'ready'))
  await assert.rejects(manager.confirmNodeUnreachable('back'), { code: 'node_reachable' })

  manager.links.set('slow', fakeLink('backoff', null))
  await assert.rejects(manager.confirmNodeUnreachable('slow', 20), { code: 'node_reachable', message: /仍在连接中/ })

  manager.links.set('gated', fakeLink('backoff', 'backoff'))
  manager.directState.set('gated', { checked_at: new Date().toISOString() })
  await assert.rejects(manager.confirmNodeUnreachable('gated'), { code: 'node_reachable' })
  assert.equal(manager.links.get('gated').reconnects, 0, 'a live direct link means the machine is still there')
})

test('NAT verdict compares the address a node sees against local interfaces', () => {
  assert.equal(parseSshClient('203.0.113.7 51234 22'), '203.0.113.7')
  assert.equal(parseSshClient(''), null)
  assert.equal(parseSshClient('not-an-ip 1 22'), null)
  const addrs = localAddresses({
    lo: [{ address: '127.0.0.1', internal: true }],
    eth0: [{ address: '192.168.1.5', internal: false }],
    eth1: [{ address: '::ffff:198.51.100.4', internal: false }],
  })
  assert.deepEqual(addrs, ['192.168.1.5', '198.51.100.4'])
  assert.equal(behindNat('203.0.113.7', addrs), true)
  assert.equal(behindNat('198.51.100.4', addrs), false)
  assert.equal(behindNat('::ffff:198.51.100.4', addrs), false)
  assert.equal(behindNat(null, addrs), null)
})

test('ClusterNodesRepo caches directLinks in memory, isolates clones, and invalidates on writes', () => {
  const db = new DatabaseSync(':memory:')
  db.exec(`
    PRAGMA foreign_keys = ON;
    CREATE TABLE cluster_nodes (
      id TEXT PRIMARY KEY,
      label TEXT NOT NULL,
      host TEXT NOT NULL,
      port INTEGER NOT NULL DEFAULT 22,
      username TEXT NOT NULL DEFAULT 'root',
      auth_type TEXT NOT NULL DEFAULT 'password',
      password TEXT,
      private_key TEXT,
      passphrase TEXT,
      host_key_alg TEXT NOT NULL DEFAULT 'ssh-ed25519',
      host_key_sha256 TEXT NOT NULL DEFAULT '',
      jump_node_id TEXT,
      platform TEXT,
      created_by_user_id TEXT,
      created_by_username TEXT,
      created_by_source TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    );
    CREATE TABLE cluster_node_direct_links (
      node_id TEXT PRIMARY KEY REFERENCES cluster_nodes(id) ON DELETE CASCADE,
      address TEXT NOT NULL,
      port INTEGER NOT NULL,
      token TEXT NOT NULL,
      cert_sha256 TEXT,
      updated_at TEXT NOT NULL
    );
  `)
  const repo = new ClusterNodesRepo(db)
  repo.insert({
    id: 'node-a',
    label: 'A',
    host: '10.0.0.1',
    port: 22,
    username: 'root',
    auth_type: 'password',
    password: 'pw',
    host_key_alg: 'ssh-ed25519',
    host_key_sha256: 'SHA256:aaa',
  })
  const token = 'a'.repeat(64)
  repo.setDirectLink('node-a', { address: '127.0.0.1', port: 2443, token })

  const sql = 'SELECT node_id, address, port, token, cert_sha256 FROM cluster_node_direct_links'
  const stmt = repo._stmt(sql)
  let queryCount = 0
  const origAll = stmt.all.bind(stmt)
  stmt.all = (...args) => {
    queryCount += 1
    return origAll(...args)
  }

  // First load populates cache; subsequent directLinks / getDirectLink calls reuse memory cache.
  const first = repo.getDirectLink('node-a')
  assert.deepEqual(first, { address: '127.0.0.1', port: 2443, token, certSha256: null })
  assert.equal(queryCount, 1)

  const links = repo.directLinks()
  assert.deepEqual(links.get('node-a'), { address: '127.0.0.1', port: 2443 })
  assert.equal(repo.getDirectLink('node-a').token, token)
  assert.equal(repo.getDirectLink('missing'), null)
  assert.equal(queryCount, 1, 'repeated reads hit in-memory directLinks cache')

  // Returned Map and objects must be cloned so external mutations do not poison the cache.
  first.port = 9999
  links.delete('node-a')
  assert.equal(repo.getDirectLink('node-a').port, 2443)
  assert.equal(repo.directLinks().has('node-a'), true)

  // Write-through invalidations refresh from DB on next read.
  repo.setDirectLinkCert('node-a', 'pin-1')
  assert.equal(repo.getDirectLink('node-a').certSha256, 'pin-1')
  assert.equal(queryCount, 2)

  repo.setDirectLink('node-a', { address: '127.0.0.1', port: 2444, token })
  assert.equal(repo.getDirectLink('node-a').port, 2444)
  assert.equal(queryCount, 3)

  repo.clearDirectLink('node-a')
  assert.equal(repo.getDirectLink('node-a'), null)
  assert.equal(queryCount, 4)

  // ClusterManager.stop() also drops the repo directLinks cache.
  repo.setDirectLink('node-a', { address: '127.0.0.1', port: 2445, token })
  assert.equal(repo.getDirectLink('node-a').port, 2445)
  assert.equal(queryCount, 5)
  const manager = new ClusterManager({ repo, dataDir: os.tmpdir() })
  manager.stop()
  assert.equal(repo.getDirectLink('node-a').port, 2445)
  assert.equal(queryCount, 6)

  // Removing node invalidates cached direct link too.
  assert.equal(repo.remove('node-a'), true)
  assert.equal(repo.getDirectLink('node-a'), null)
  assert.equal(queryCount, 7)
  db.close()
})

test('ClusterNodesRepo _loadDirectLinksCacheAsync does not backfill stale rows after concurrent invalidation', async () => {
  const db = new DatabaseSync(':memory:')
  db.exec(`
    CREATE TABLE cluster_nodes (
      id TEXT PRIMARY KEY,
      label TEXT NOT NULL,
      host TEXT NOT NULL,
      port INTEGER NOT NULL DEFAULT 22,
      username TEXT NOT NULL DEFAULT 'root',
      auth_type TEXT NOT NULL DEFAULT 'password',
      password TEXT,
      private_key TEXT,
      passphrase TEXT,
      host_key_alg TEXT NOT NULL DEFAULT 'ssh-ed25519',
      host_key_sha256 TEXT NOT NULL DEFAULT '',
      jump_node_id TEXT,
      platform TEXT,
      created_by_user_id TEXT,
      created_by_username TEXT,
      created_by_source TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    );
  `)
  let releaseFirstRead
  let selectCalls = 0
  let currentRows = [{ node_id: 'node-a', address: '127.0.0.1', port: 2443, token: 'old-tok', cert_sha256: null }]
  const fakePgPool = {
    async query(sql, params = []) {
      if (sql.startsWith('SELECT node_id, address')) {
        selectCalls += 1
        const snapshot = currentRows.map((r) => ({ ...r }))
        if (selectCalls === 1) {
          await new Promise((resolve) => {
            releaseFirstRead = resolve
          })
        }
        return { rows: snapshot }
      }
      if (sql.startsWith('INSERT INTO cluster_node_direct_links')) {
        currentRows = [{ node_id: params[0], address: params[1], port: params[2], token: params[3], cert_sha256: null }]
        return { rowCount: 1, rows: [] }
      }
      return { rowCount: 0, rows: [] }
    },
  }

  const repo = new ClusterNodesRepo(db, { pgPool: fakePgPool })
  const staleReadPromise = repo.getDirectLinkAsync('node-a')
  await Promise.resolve()

  // Concurrent write invalidates cache generation while the first SELECT is still in flight.
  await repo.setDirectLinkAsync('node-a', { address: '127.0.0.1', port: 3443, token: 'new-tok' })
  releaseFirstRead()
  const staleResult = await staleReadPromise
  assert.equal(staleResult.port, 2443)

  // Stale result must NOT have populated _directLinksCache; next read fetches fresh port 3443 and caches it.
  const fresh = await repo.getDirectLinkAsync('node-a')
  assert.equal(fresh.port, 3443)
  assert.equal(fresh.token, 'new-tok')
  assert.equal(selectCalls, 2)

  // Subsequent read hits the freshly populated cache without another query.
  const cached = await repo.getDirectLinkAsync('node-a')
  assert.equal(cached.port, 3443)
  assert.equal(selectCalls, 2)
  db.close()
})

test('createClusterRoutes coalesces GET /nodes with 3s SWR, honors ?refresh=1, and invalidates on mutation', async () => {
  let listCalls = 0
  let nodes = [{ id: 'node-1', name: 'n1' }]
  const manager = {
    async list() {
      listCalls += 1
      await new Promise((r) => setTimeout(r, 15))
      return nodes.map((n) => ({ ...n }))
    },
    add(body) {
      const created = { id: body.id, name: body.name }
      nodes = [...nodes, created]
      return created
    },
  }
  const responses = []
  const routes = createClusterRoutes({
    manager,
    json: (_res, status, body) => {
      responses.push({ status, body })
      return true
    },
    readBody: async (req) => req._body,
    ok: (data) => ({ ok: true, data }),
    cacheTtlMs: 3_000,
  })

  const getUrl = new URL('http://localhost/api/panel/cluster/nodes')
  await Promise.all([
    routes.handle({ method: 'GET' }, {}, getUrl),
    routes.handle({ method: 'GET' }, {}, getUrl),
    routes.handle({ method: 'GET' }, {}, getUrl),
  ])
  assert.equal(listCalls, 1, 'concurrent GET /nodes must coalesce via singleflight')

  await routes.handle({ method: 'GET' }, {}, getUrl)
  assert.equal(listCalls, 1, 'subsequent GET /nodes within 3s must hit SWR cache')

  await routes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/nodes?refresh=1'))
  assert.equal(listCalls, 2, '?refresh=1 must bypass cached read')

  await routes.handle(
    { method: 'POST', _body: { id: 'node-2', name: 'n2' } },
    {},
    new URL('http://localhost/api/panel/cluster/nodes'),
  )
  await routes.handle({ method: 'GET' }, {}, getUrl)
  assert.equal(listCalls, 3, 'POST /nodes mutation must invalidate GET /nodes cache')
  assert.equal(responses.at(-1).body.data.items.length, 2)

  // Stale write-back guard: slow GET resolving AFTER POST must not overwrite cache with stale data
  let resolveSlow
  let slowCall = 0
  const raceResponses = []
  const raceRoutes = createClusterRoutes({
    manager: {
      list() {
        slowCall += 1
        if (slowCall === 1) return new Promise((r) => (resolveSlow = r))
        return [{ id: 'fresh-node' }]
      },
      add: (b) => b,
    },
    json: (_res, status, body) => {
      raceResponses.push({ status, body })
      return true
    },
    readBody: async (req) => req._body,
    ok: (data) => ({ ok: true, data }),
    cacheTtlMs: 3_000,
  })
  const inflightGet = raceRoutes.handle({ method: 'GET' }, {}, getUrl)
  await new Promise((r) => setTimeout(r, 10))
  await raceRoutes.handle({ method: 'POST', _body: { id: 'fresh-node' } }, {}, getUrl)
  resolveSlow([{ id: 'stale-node' }])
  await inflightGet
  await raceRoutes.handle({ method: 'GET' }, {}, getUrl)
  assert.deepEqual(
    raceResponses.at(-1).body.data.items,
    [{ id: 'fresh-node' }],
    'in-flight GET invalidated by POST must not poison readCache',
  )

  // Concurrent ?refresh=1 (bypass) finishing before a slower cold GET must not be overwritten.
  let resolveSlowBypassRace
  let bypassCalls = 0
  const bypassResponses = []
  const bypassRoutes = createClusterRoutes({
    manager: {
      list: () => {
        bypassCalls += 1
        if (bypassCalls === 1) return new Promise((resolve) => (resolveSlowBypassRace = resolve))
        return [{ id: 'fresh-bypass' }]
      },
    },
    json: (_res, status, body) => {
      bypassResponses.push({ status, body })
      return true
    },
    readBody: async () => ({}),
    ok: (data) => ({ ok: true, data }),
    cacheTtlMs: 3_000,
  })
  const slowCold = bypassRoutes.handle({ method: 'GET' }, {}, getUrl)
  await new Promise((r) => setTimeout(r, 10))
  await bypassRoutes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/nodes?refresh=1'))
  resolveSlowBypassRace([{ id: 'stale-cold' }])
  await slowCold
  await bypassRoutes.handle({ method: 'GET' }, {}, getUrl)
  assert.deepEqual(
    bypassResponses.at(-1).body.data.items,
    [{ id: 'fresh-bypass' }],
    'slower pre-bypass GET must not overwrite fresher ?refresh=1 cache entry',
  )
})

test('createClusterRoutes evicts containerTtyCache when containerLogs throws using cached tty', async (t) => {
  let jsonCalls = 0
  let logsCalls = 0
  let currentTty = true
  let failNextLogs = false

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url, 'http://docker')
    if (reqUrl.pathname === '/containers/c-tty/json') {
      jsonCalls += 1
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ Config: { Tty: currentTty } }))
      return
    }
    if (reqUrl.pathname === '/containers/c-tty/logs') {
      logsCalls += 1
      if (failNextLogs) {
        failNextLogs = false
        res.writeHead(404, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ message: 'no such container' }))
        return
      }
      res.writeHead(200, { 'content-type': 'application/octet-stream' })
      if (currentTty) {
        res.end('tty-line\n')
      } else {
        res.end(frame(1, 'mux-line\n'))
      }
      return
    }
    res.writeHead(404)
    res.end()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(() => resolve()))
  })
  const { port } = server.address()

  const connect = () =>
    new Promise((resolve, reject) => {
      const sock = net.connect(port, '127.0.0.1')
      sock.once('connect', () => resolve(sock))
      sock.once('error', reject)
    })

  const responses = []
  const routes = createClusterRoutes({
    manager: { docker: () => connect },
    json: (_res, status, body) => {
      responses.push({ status, body })
      return true
    },
    readBody: async () => ({}),
    ok: (data) => ({ ok: true, data }),
  })

  const logsUrl = new URL('http://localhost/api/panel/cluster/nodes/node-1/docker/containers/c-tty/logs?tail=50')

  // 1. Cold read inspects /json once (tty=true) and caches tty.
  await routes.handle({ method: 'GET' }, {}, logsUrl)
  assert.equal(responses.at(-1).status, 200)
  assert.equal(responses.at(-1).body.data.tty, true)
  assert.equal(responses.at(-1).body.data.lines[0].text, 'tty-line\n')
  assert.equal(jsonCalls, 1)
  assert.equal(logsCalls, 1)

  // 2. Warm read reuses cached tty without calling /json again.
  await routes.handle({ method: 'GET' }, {}, logsUrl)
  assert.equal(responses.at(-1).status, 200)
  assert.equal(responses.at(-1).body.data.tty, true)
  assert.equal(jsonCalls, 1)
  assert.equal(logsCalls, 2)

  // 3. containerLogs throws while using cached tty -> route returns error and evicts cached tty.
  failNextLogs = true
  await routes.handle({ method: 'GET' }, {}, logsUrl)
  assert.equal(responses.at(-1).status, 502)
  assert.equal(responses.at(-1).body.ok, false)
  assert.equal(jsonCalls, 1, 'failing attempt used cached tty')
  assert.equal(logsCalls, 3)

  // 4. Container recreated with Tty=false -> next read MUST re-inspect /json and demux logs.
  currentTty = false
  await routes.handle({ method: 'GET' }, {}, logsUrl)
  assert.equal(responses.at(-1).status, 200)
  assert.equal(responses.at(-1).body.data.tty, false)
  assert.deepEqual(responses.at(-1).body.data.lines, [{ stream: 'stdout', text: 'mux-line\n' }])
  assert.equal(jsonCalls, 2, 'evicted containerTtyCache must force fresh /json inspect')
  assert.equal(logsCalls, 4)
})

test('ClusterManager.listAsync and GET /nodes use single-query pgPool reads without sync DB calls and preserve #3188 cache gen guard', async (t) => {
  const db = new DatabaseSync(':memory:')
  t.after(() => db.close())
  db.exec(`
    CREATE TABLE cluster_nodes (
      id TEXT PRIMARY KEY,
      label TEXT NOT NULL,
      host TEXT NOT NULL,
      port INTEGER NOT NULL DEFAULT 22,
      username TEXT NOT NULL DEFAULT 'root',
      auth_type TEXT NOT NULL DEFAULT 'password',
      password TEXT,
      private_key TEXT,
      passphrase TEXT,
      host_key_alg TEXT NOT NULL DEFAULT 'ssh-ed25519',
      host_key_sha256 TEXT NOT NULL DEFAULT '',
      jump_node_id TEXT,
      platform TEXT,
      created_by_user_id TEXT,
      created_by_username TEXT,
      created_by_source TEXT,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    );
  `)
  const nodeRows = [
    {
      id: 'node-lin',
      label: 'Linux',
      host: '10.0.0.1',
      port: 22,
      username: 'root',
      auth_type: 'password',
      host_key_alg: 'ssh-ed25519',
      host_key_sha256: 'SHA256:lin',
      jump_node_id: null,
      created_at: '2026-12-01T00:00:00.000Z',
      updated_at: '2026-12-01T00:00:00.000Z',
      platform: 'linux',
    },
    {
      id: 'node-mac',
      label: 'Mac',
      host: '10.0.0.2',
      port: 22,
      username: 'kin',
      auth_type: 'key',
      host_key_alg: 'ssh-ed25519',
      host_key_sha256: 'SHA256:mac',
      jump_node_id: null,
      created_at: '2026-12-01T00:00:01.000Z',
      updated_at: '2026-12-01T00:00:01.000Z',
      platform: 'darwin',
    },
  ]
  let linkRows = [{ node_id: 'node-lin', address: '198.51.100.1', port: 2443, token: 'secret-old', cert_sha256: null }]
  let releaseFirstDirectRead = null
  let directSelectCalls = 0
  let nodeSelectSqls = []
  const fakePgPool = {
    async query(sql, params = []) {
      if (sql.includes('FROM cluster_nodes ORDER BY')) {
        nodeSelectSqls.push(sql)
        const withPlatform = sql.includes(', platform FROM')
        return {
          rows: nodeRows.map((r) => {
            const copy = { ...r }
            if (!withPlatform) delete copy.platform
            return copy
          }),
        }
      }
      if (sql.includes('FROM cluster_node_direct_links')) {
        directSelectCalls += 1
        const snap = linkRows.map((r) => ({ ...r }))
        if (directSelectCalls === 1) {
          await new Promise((resolve) => {
            releaseFirstDirectRead = resolve
          })
        }
        return { rows: snap }
      }
      if (sql.startsWith('INSERT INTO cluster_node_direct_links')) {
        linkRows = [{ node_id: params[0], address: params[1], port: params[2], token: params[3], cert_sha256: null }]
        return { rowCount: 1, rows: [] }
      }
      throw new Error(`unexpected SQL: ${sql}`)
    },
  }

  const repo = new ClusterNodesRepo(db, { pgPool: fakePgPool })
  // Poison sync access after construction to prove hot GET paths never touch sync prepare/statements.
  db.prepare = () => {
    throw new Error('sync db.prepare must not run on PG async GET')
  }
  repo._list = {
    all() {
      throw new Error('sync repo._list.all must not run on PG async GET')
    },
  }

  // Default listAsync() keeps PUBLIC_COLUMNS shape (no platform key).
  const plainNodes = await repo.listAsync()
  assert.equal(plainNodes.length, 2)
  assert.equal(Object.hasOwn(plainNodes[0], 'platform'), false)

  const manager = new ClusterManager({ repo, dataDir: os.tmpdir() })
  const responses = []
  const routes = createClusterRoutes({
    manager,
    json: (_res, status, body) => {
      responses.push({ status, body })
      return true
    },
    readBody: async () => ({}),
    ok: (data) => ({ ok: true, data }),
    cacheTtlMs: 3_000,
  })

  // Concurrent direct-link mutation while GET /nodes directLinksAsync is in flight (#3188 gen guard).
  const firstGet = routes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/nodes'))
  await Promise.resolve()
  await repo.setDirectLinkAsync('node-lin', { address: '198.51.100.2', port: 3443, token: 'secret-new' })
  releaseFirstDirectRead()
  await firstGet

  const firstItems = responses.at(-1).body.data.items
  assert.equal(firstItems.length, 2)
  assert.equal(firstItems[0].platform, 'linux')
  assert.equal(firstItems[1].platform, 'darwin')
  assert.equal(firstItems[0].direct_link.port, 2443)
  assert.equal(Object.hasOwn(firstItems[0].direct_link, 'token'), false, 'gate token must never leave GET /nodes')

  // Bypass route SWR: _directLinksCache must NOT have cached the stale 2443 row.
  await routes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/nodes?refresh=1'))
  const freshItems = responses.at(-1).body.data.items
  assert.equal(freshItems[0].direct_link.address, '198.51.100.2')
  assert.equal(freshItems[0].direct_link.port, 3443)
  assert.equal(directSelectCalls, 2)

  // Next ?refresh=1 reuses the freshly populated _directLinksCache (still 2 direct-link queries).
  await routes.handle({ method: 'GET' }, {}, new URL('http://localhost/api/panel/cluster/nodes?refresh=1'))
  assert.equal(directSelectCalls, 2)
  assert.ok(nodeSelectSqls.some((s) => s.includes(', platform FROM cluster_nodes')))
})

test('ClusterManager.localStatus uses repo.listAsync via _natObserverAsync and coalesces concurrent callers', async () => {
  let listAsyncCalls = 0
  let releaseList
  const repo = {
    list() {
      throw new Error('sync repo.list must not run during async localStatus')
    },
    async listAsync() {
      listAsyncCalls += 1
      await new Promise((resolve) => {
        releaseList = resolve
      })
      return [
        { id: 'jumped', label: 'Jumped', jump_node_id: 'direct' },
        { id: 'direct', label: 'Direct', jump_node_id: null },
      ]
    },
  }
  const manager = new ClusterManager({ repo, dataDir: os.tmpdir(), listen: { host: '127.0.0.1', port: 8787 } })
  const observedExecs = []
  const fakeClient = {
    exec(cmd, cb) {
      observedExecs.push(cmd)
      const stream = new EventEmitter()
      stream.stderr = new EventEmitter()
      cb(null, stream)
      setImmediate(() => {
        stream.emit('data', Buffer.from('203.0.113.55 54321 22'))
        stream.emit('exit', 0)
        stream.emit('close')
      })
    },
  }
  manager.links.set('jumped', { state: 'ready', client: { exec: () => assert.fail('jumped node cannot observe NAT') } })
  manager.links.set('direct', { state: 'ready', client: fakeClient })

  const routes = createClusterRoutes({
    manager,
    json: (res, status, body) => {
      res.status = status
      res.body = body
      return true
    },
    readBody: async () => ({}),
    ok: (data) => ({ ok: true, data }),
  })
  const r1 = {}
  const r2 = {}
  const localUrl = new URL('http://localhost/api/panel/cluster/local')
  const p1 = routes.handle({ method: 'GET' }, r1, localUrl)
  const p2 = routes.handle({ method: 'GET' }, r2, localUrl)
  await Promise.resolve()
  releaseList()
  await Promise.all([p1, p2])

  assert.equal(listAsyncCalls, 1, 'concurrent GET /local must share one in-flight _natObserverAsync/localStatus')
  assert.equal(r1.status, 200)
  assert.equal(r2.status, 200)
  assert.equal(r1.body.data.nat.public_ip, '203.0.113.55')
  assert.deepEqual(r1.body.data.nat.observed_via, { id: 'direct', label: 'Direct' })
  assert.equal(observedExecs.length, 1)
})

test('PG18 GET /api/panel/cluster/nodes and /local execute 0 Atomics.wait and 0 db.prepare and match sync parity', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const pg = await openTestDatabase({ global: true, prefix: 'kin_cluster_p5' })
  t.after(() => pg.close())
  const repo = new ClusterNodesRepo(pg.db)
  repo.insert({
    id: 'node-pg-lin',
    label: 'PG Linux',
    host: '10.10.0.1',
    port: 22,
    username: 'root',
    auth_type: 'password',
    password: 'secret-password',
    host_key_alg: 'ssh-ed25519',
    host_key_sha256: 'SHA256:pglin',
  })
  repo.insert({
    id: 'node-pg-mac',
    label: 'PG Mac',
    host: '10.10.0.2',
    port: 22,
    username: 'kin',
    auth_type: 'password',
    password: 'secret-password-2',
    host_key_alg: 'ssh-ed25519',
    host_key_sha256: 'SHA256:pgmac',
  })
  repo.setPlatform('node-pg-mac', 'darwin')
  repo.setDirectLink('node-pg-lin', { address: '198.51.100.10', port: 2443, token: 't'.repeat(64) })
  const expectedSync = new ClusterManager({ repo, dataDir: os.tmpdir() }).list()

  // Drop direct-links cache so cold GET /nodes must query cluster_node_direct_links asynchronously.
  repo.invalidateDirectLinksCache()
  const manager = new ClusterManager({ repo, dataDir: os.tmpdir(), listen: { host: '127.0.0.1', port: 8787 } })
  const routes = createClusterRoutes({
    manager,
    json: (res, status, body) => {
      res.status = status
      res.body = body
      return true
    },
    readBody: async () => ({}),
    ok: (data) => ({ ok: true, data }),
    cacheTtlMs: 3_000,
  })

  let waitCalls = 0
  let prepareCalls = 0
  const origWait = Atomics.wait
  const origPrepare = pg.db.prepare.bind(pg.db)
  Atomics.wait = (...args) => {
    waitCalls += 1
    return origWait(...args)
  }
  pg.db.prepare = (...args) => {
    prepareCalls += 1
    return origPrepare(...args)
  }
  t.after(() => {
    Atomics.wait = origWait
    pg.db.prepare = origPrepare
  })

  const nodesRes = {}
  await routes.handle({ method: 'GET' }, nodesRes, new URL('http://localhost/api/panel/cluster/nodes'))
  assert.equal(nodesRes.status, 200)
  assert.deepEqual(nodesRes.body.data.items, expectedSync)
  assert.equal(nodesRes.body.data.items.find((n) => n.id === 'node-pg-mac').platform, 'darwin')
  assert.deepEqual(nodesRes.body.data.items.find((n) => n.id === 'node-pg-lin').direct_link, {
    address: '198.51.100.10',
    port: 2443,
    state: 'pending',
    latency_ms: null,
    error: null,
    gate_error: null,
    checked_at: null,
  })

  const refreshRes = {}
  await routes.handle({ method: 'GET' }, refreshRes, new URL('http://localhost/api/panel/cluster/nodes?refresh=1'))
  assert.equal(refreshRes.status, 200)
  assert.deepEqual(refreshRes.body.data.items, expectedSync)

  const localRes = {}
  await routes.handle({ method: 'GET' }, localRes, new URL('http://localhost/api/panel/cluster/local'))
  assert.equal(localRes.status, 200)
  assert.equal(localRes.body.ok, true)

  assert.equal(waitCalls, 0, 'PG18 GET /cluster/nodes and /local must execute 0 Atomics.wait')
  assert.equal(prepareCalls, 0, 'PG18 GET /cluster/nodes and /local must execute 0 sync db.prepare')
})

test('inspectExec forwards timeoutMs, openExecTty marks hijacked stream long, and SSH keepalive allows 60s jitter', async (t) => {
  assert.equal(KEEPALIVE_COUNT_MAX, 6)
  const execId = 'e'.repeat(64)
  const server = http.createServer((req, res) => {
    if (req.url === `/exec/${execId}/json`) {
      // Never respond so custom timeoutMs triggers promptly instead of waiting 10s.
      return
    }
    if (req.url === '/containers/kin-01/exec') {
      res.setHeader('content-type', 'application/json')
      res.writeHead(201).end(JSON.stringify({ Id: execId }))
      return
    }
    res.writeHead(404).end()
  })
  server.on('upgrade', (_req, socket) => {
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n')
    socket.end()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(() => resolve()))
  })
  const { port } = server.address()
  const callOpts = []
  const connect = (opts) => {
    callOpts.push(opts || null)
    return new Promise((resolve, reject) => {
      const sock = net.connect(port, '127.0.0.1')
      sock.once('connect', () => resolve(sock))
      sock.once('error', reject)
    })
  }
  const started = Date.now()
  await assert.rejects(inspectExec(connect, execId, { timeoutMs: 80 }), (err) => err.code === 'docker_timeout')
  assert.ok(Date.now() - started < 2_000, 'inspectExec must honor custom timeoutMs instead of waiting 10s')

  callOpts.length = 0
  const opened = await openExecTty(connect, 'kin-01', { cmd: ['/bin/sh'] })
  opened.stream.destroy()
  assert.deepEqual(callOpts, [null, { long: true }])
})

test('tarBuffer handles empty-string and UTF-8 string bodies, S_IFREG mode bits, and exact file sizes', async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tar-test-'))
  try {
    const filePath = path.join(tmpDir, 'sample.txt')
    fs.writeFileSync(filePath, 'hello-ustar')
    const st = fs.statSync(filePath)

    const archive = await tarBuffer([
      { name: 'empty.txt', body: '' },
      { name: 'utf8.txt', body: '你好世界\n' },
      { name: 'statmode.txt', src: filePath, mode: st.mode },
    ])

    assert.equal(archive.length, 512 + 1024 + 1024 + 1024)

    const emptySizeOctal = archive.subarray(124, 135).toString('ascii')
    assert.equal(Number.parseInt(emptySizeOctal, 8), 0)

    const utf8Header = archive.subarray(512, 1024)
    const utf8Size = Number.parseInt(utf8Header.subarray(124, 135).toString('ascii'), 8)
    assert.equal(utf8Size, Buffer.byteLength('你好世界\n', 'utf8'))
    assert.equal(archive.subarray(1024, 1024 + utf8Size).toString('utf8'), '你好世界\n')

    const statHeader = archive.subarray(1536, 2048)
    assert.equal(statHeader.subarray(108, 116).toString('ascii'), '0000000\0')
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('PG18 keeps VPS creator metadata through edits and excludes it from ordinary node reads', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const { db, pgPool, close } = await openTestDatabase({ prefix: 'kin_vps_creator' })
  t.after(close)
  const repo = new ClusterNodesRepo(db, { pgPool })
  const spec = {
    label: 'QA',
    port: 22,
    username: 'ssh-user',
    auth_type: 'password',
    password: 'test-vps-password',
    host_key_alg: 'ssh-ed25519',
    host_key_sha256: 'SHA256:' + 'A'.repeat(43),
  }
  const creator = { source: 'session', user_id: 'panel-account-a', username: 'operator' }
  const master = { source: 'master_key', user_id: null, username: null }
  const now = '2026-12-08T00:00:00.000Z'
  const old = repo.insert({ ...spec, id: 'node-old', host: 'old.example.test' }, now)
  const manager = new ClusterManager({ repo, dataDir: os.tmpdir() })
  t.mock.method(manager, '_attach', () => {})
  const first = manager.add({ ...spec, host: 'first.example.test', created_by: master }, creator)
  assert.deepEqual(first.created_by, creator)
  // What was persisted (not just the returned view) is the verified creator, not the submitted one.
  assert.deepEqual(repo.list({ includeCreatedBy: true }).find((node) => node.id === first.id).created_by, creator)
  const second = await repo.insertAsync(
    { ...spec, id: 'node-second', host: 'second.example.test', created_by: master },
    now,
  )
  assert.equal(repo.updateLabel(first.id, 'Renamed', first.updated_at).label, 'Renamed')
  const expected = { [old.id]: null, [first.id]: creator, [second.id]: master }

  assert.deepEqual(
    Object.fromEntries(repo.list({ includeCreatedBy: true }).map((node) => [node.id, node.created_by])),
    expected,
  )
  const withCreators = await repo.listAsync({ includePlatform: true, includeCreatedBy: true })
  assert.deepEqual(Object.fromEntries(withCreators.map((node) => [node.id, node.created_by])), expected)
  assert.equal(withCreators.find((node) => node.id === first.id).label, 'Renamed')
  assert.ok(withCreators.every((node) => !Object.hasOwn(node, 'password')))
  assert.ok((await repo.listAsync()).every((node) => !Object.hasOwn(node, 'created_by')))
  // The manager's synchronous list forwards the projection too (route fallback when listAsync is absent).
  assert.deepEqual(
    Object.fromEntries(manager.list({ includeCreatedBy: true }).map((node) => [node.id, node.created_by])),
    expected,
  )
  assert.ok(manager.list().every((node) => !Object.hasOwn(node, 'created_by')))
  assert.deepEqual(
    Object.fromEntries((await manager.listAsync({ includeCreatedBy: true })).map((node) => [node.id, node.created_by])),
    expected,
  )
  assert.equal(Object.hasOwn(repo.get(first.id), 'created_by'), false)
})
