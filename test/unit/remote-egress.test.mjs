import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { once } from 'node:events'
import {
  canReloadRemoteEgress,
  canReuseRemoteEgress,
  ensureRemoteNetwork,
  ensureRemoteSharedEgress,
  remoteEgressContainer,
} from '../../src/lib/cluster/remote-slot.mjs'
import { EGRESS_NOFILE } from '../../src/lib/vm/egress.mjs'

const base = {
  vmId: 'vm-01',
  proxyId: 'px-1',
  dir: '/root/.vm2api/slots/vm-01/egress',
  imageRef: 'kin-os-ubuntu:24.04',
  body: '{"proxy_id":"px-1"}\n',
}

test('a root login runs the helper as root, the owner of its 0600 config', () => {
  const { spec } = remoteEgressContainer({ ...base, host: { uid: 0, gid: 0 } })
  assert.equal(spec.User, '0:0')
  // uid 0 inside has no capabilities to escalate with.
  assert.deepEqual(spec.HostConfig.CapDrop, ['ALL'])
  assert.deepEqual(spec.HostConfig.SecurityOpt, ['no-new-privileges'])
  assert.equal(spec.HostConfig.ReadonlyRootfs, true)
})

test('a non-root login runs the helper as the SSH user', () => {
  const { spec } = remoteEgressContainer({ ...base, host: { uid: 1000, gid: 1001 } })
  assert.equal(spec.User, '1000:1001')
})

test('the user is part of the digest, so helpers from the old spec are rebuilt', () => {
  const root = remoteEgressContainer({ ...base, host: { uid: 0, gid: 0 } })
  const user = remoteEgressContainer({ ...base, host: { uid: 1000, gid: 1000 } })
  assert.notEqual(root.digest, user.digest)
  assert.equal(root.spec.Labels['kin.egress.cfg'], root.digest)
  // The pre-fix label hashed only body + image; a node upgraded in place must not match it.
  const legacy = crypto.createHash('sha256').update(base.body).update(base.imageRef).digest('hex').slice(0, 16)
  assert.notEqual(root.digest, legacy)
  const crashLooping = { State: { Running: true, Restarting: true }, Config: { Labels: { 'kin.egress.cfg': legacy } } }
  assert.equal(canReuseRemoteEgress(crashLooping, root.digest), false)
})

test('only a healthy helper with the current digest is kept', () => {
  const { digest } = remoteEgressContainer({ ...base, host: { uid: 0, gid: 0 } })
  const labels = { 'kin.egress.cfg': digest }
  assert.equal(canReuseRemoteEgress({ State: { Running: true }, Config: { Labels: labels } }, digest), true)
  // Docker reports a crash loop as Running + Restarting.
  assert.equal(
    canReuseRemoteEgress({ State: { Running: true, Restarting: true }, Config: { Labels: labels } }, digest),
    false,
  )
  assert.equal(canReuseRemoteEgress({ State: { Running: false }, Config: { Labels: labels } }, digest), false)
  assert.equal(
    canReuseRemoteEgress({ State: { Running: true }, Config: { Labels: { 'kin.egress.cfg': 'old' } } }, digest),
    false,
  )
  assert.equal(canReuseRemoteEgress(null, digest), false)
})

test('proxy, DNS and policy changes keep the digest; listen changes rebuild', () => {
  const host = { uid: 0, gid: 0 }
  const cfg = { proxy_id: 'px-1', proxy_url: 'socks5h://a:1', listen_tcp: '10.0.0.1:1', listen_dns: '10.0.0.1:2' }
  const body = (patch) => JSON.stringify({ ...cfg, ...patch }, null, 2) + '\n'
  const a = remoteEgressContainer({ ...base, host, body: body({}) })
  const swapped = remoteEgressContainer({
    ...base,
    host,
    body: body({ proxy_id: 'px-2', proxy_url: 'socks5h://b:2', dns_upstream: '8.8.8.8:53', domain_forward: true }),
  })
  assert.equal(swapped.digest, a.digest)
  const moved = remoteEgressContainer({ ...base, host, body: body({ listen_tcp: '10.0.0.1:9' }) })
  assert.notEqual(moved.digest, a.digest)
  const upgraded = remoteEgressContainer({ ...base, host, body: body({}), binaryDigest: 'new-bin' })
  assert.notEqual(upgraded.digest, a.digest)
})

test('only helpers created with the reload label take a SIGHUP', () => {
  const { spec } = remoteEgressContainer({ ...base, host: { uid: 0, gid: 0 } })
  assert.equal(spec.Labels['kin.egress.reload'], 'hup')
  assert.equal(canReloadRemoteEgress({ Config: { Labels: spec.Labels } }), true)
  // An old binary has no SIGHUP handler: HUP would kill it.
  assert.equal(canReloadRemoteEgress({ Config: { Labels: { 'kin.egress.cfg': 'x' } } }), false)
  assert.equal(canReloadRemoteEgress(null), false)
})

test('remoteEgressContainer sets nofile ulimit aligned with local egress and invalidates old digests', () => {
  const host = { uid: 0, gid: 0 }
  const { digest, spec } = remoteEgressContainer({ ...base, host })
  assert.deepEqual(spec.HostConfig.Ulimits, [{ Name: 'nofile', Soft: EGRESS_NOFILE, Hard: EGRESS_NOFILE }])
  const oldNoUlimitDigest = crypto
    .createHash('sha256')
    .update(`egress-v2\0\0\0${base.dir}\0`)
    .update(base.imageRef)
    .update('0:0')
    .update('')
    .digest('hex')
    .slice(0, 16)
  assert.notEqual(digest, oldNoUlimitDigest)
  assert.equal(
    canReuseRemoteEgress(
      { State: { Running: true }, Config: { Labels: { 'kin.egress.cfg': oldNoUlimitDigest } } },
      digest,
    ),
    false,
  )
})

test('ensureRemoteNetwork selects IPv4 subnet via ipv4ConfigOf even when IPv6 Config[0] comes first', async (t) => {
  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url === '/networks/kin-dual-net') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          Name: 'kin-dual-net',
          IPAM: {
            Config: [
              { Subnet: 'fd00:1234::/64', Gateway: 'fd00:1234::1' },
              { Subnet: '100.64.10.0/28', Gateway: '100.64.10.1' },
            ],
          },
        }),
      )
      return
    }
    res.writeHead(404)
    res.end()
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => server.close())
  const { port } = server.address()
  const connect = async () => net.connect(port, '127.0.0.1')
  const netInfo = await ensureRemoteNetwork(connect, { name: 'kin-dual-net', bridge: 'kegdual', masquerade: false })
  assert.deepEqual(netInfo, {
    name: 'kin-dual-net',
    subnet: '100.64.10.0/28',
    gateway: '100.64.10.1',
    bridge: 'kegdual',
  })
})

test('ensureRemoteSharedEgress rebuilds container when shared egress binary switches Go <-> Rust', async (t) => {
  const projectRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-remote-shared-bin-'))
  t.after(() => fs.rmSync(projectRoot, { recursive: true, force: true }))
  fs.mkdirSync(path.join(projectRoot, 'bin'), { recursive: true })
  const goBin = Buffer.from('go-kin-egress-binary-v1')
  const rustBin = Buffer.from('rust-kin-proxy-binary-v1')
  fs.writeFileSync(path.join(projectRoot, 'bin', 'kin-egress'), goBin)
  fs.writeFileSync(path.join(projectRoot, 'bin', 'kin-proxy'), rustBin)

  const prevEngine = process.env.KIN_EGRESS_ENGINE
  const prevGoBin = process.env.KIN_CLUSTER_EGRESS_BIN
  const prevRustBin = process.env.KIN_CLUSTER_PROXY_BIN
  delete process.env.KIN_CLUSTER_EGRESS_BIN
  delete process.env.KIN_CLUSTER_PROXY_BIN
  t.after(() => {
    if (prevEngine === undefined) delete process.env.KIN_EGRESS_ENGINE
    else process.env.KIN_EGRESS_ENGINE = prevEngine
    if (prevGoBin === undefined) delete process.env.KIN_CLUSTER_EGRESS_BIN
    else process.env.KIN_CLUSTER_EGRESS_BIN = prevGoBin
    if (prevRustBin === undefined) delete process.env.KIN_CLUSTER_PROXY_BIN
    else process.env.KIN_CLUSTER_PROXY_BIN = prevRustBin
  })

  const remoteFiles = new Map()
  const handles = new Map()
  let nextHandle = 1
  const fakeSftp = {
    once() {},
    open(file, _flags, _attrs, cb) {
      const id = nextHandle++
      handles.set(id, { file, chunks: [] })
      cb(null, id)
    },
    write(id, buf, off, len, _pos, cb) {
      handles.get(id).chunks.push(Buffer.from(buf.subarray(off, off + len)))
      cb(null)
    },
    fchmod(_id, _mode, cb) {
      cb(null)
    },
    fchown(_id, _uid, _gid, cb) {
      cb(null)
    },
    close(id, cb) {
      const entry = handles.get(id)
      remoteFiles.set(entry.file, Buffer.concat(entry.chunks))
      handles.delete(id)
      cb(null)
    },
    ext_openssh_rename(from, to, cb) {
      const data = remoteFiles.get(from) || Buffer.alloc(0)
      remoteFiles.delete(from)
      remoteFiles.set(to, data)
      cb(null)
    },
    unlink(file, cb) {
      remoteFiles.delete(file)
      cb(null)
    },
  }

  const fakeClient = {
    sftp(cb) {
      cb(null, fakeSftp)
    },
    exec(cmd, cb) {
      let stdout = ''
      let stderr = ''
      let code = 0
      if (cmd.includes('bridge-nf-call-iptables')) {
        stdout = '1\n'
      } else if (cmd.includes('sha256sum')) {
        const match = cmd.match(/f='([^']+)'/)
        const file = match ? match[1] : ''
        const buf = remoteFiles.get(file)
        if (!buf) {
          code = 3
        } else {
          stdout = `${crypto.createHash('sha256').update(buf).digest('hex')}  ${file}\n`
        }
      } else if (cmd.includes('iflag=nofollow')) {
        const match = cmd.match(/f='([^']+)'/)
        const file = match ? match[1] : ''
        const buf = remoteFiles.get(file)
        if (!buf) {
          code = 3
        } else {
          stdout = buf.toString('base64')
        }
      } else if (cmd.includes('ip route')) {
        stdout = 'default via 10.0.0.1 dev eth0\n'
      }
      const listeners = { data: [], close: [], exit: [] }
      const errListeners = []
      const stream = {
        on(ev, fn) {
          if (listeners[ev]) listeners[ev].push(fn)
          return stream
        },
        stderr: {
          on(_ev, fn) {
            errListeners.push(fn)
          },
        },
        close() {},
      }
      cb(null, stream)
      queueMicrotask(() => {
        if (stdout) for (const fn of listeners.data) fn(Buffer.from(stdout))
        if (stderr) for (const fn of errListeners) fn(Buffer.from(stderr))
        for (const fn of listeners.exit) fn(code)
        for (const fn of listeners.close) fn()
      })
    },
  }

  let currentContainer = null
  const dockerCalls = []
  const dockerServer = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const bodyStr = Buffer.concat(chunks).toString('utf8')
      const url = req.url || ''
      dockerCalls.push(`${req.method} ${url}`)
      if (req.method === 'GET' && url.startsWith('/networks/')) {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            Name: decodeURIComponent(url.slice('/networks/'.length)),
            IPAM: { Config: [{ Subnet: '100.64.16.0/20', Gateway: '100.64.16.1' }] },
            Containers: {},
          }),
        )
        return
      }
      if (req.method === 'GET' && url.includes('/containers/') && url.endsWith('/json')) {
        if (!currentContainer) {
          res.writeHead(404)
          res.end('{}')
          return
        }
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(currentContainer))
        return
      }
      if (req.method === 'POST' && url.startsWith('/containers/create')) {
        const spec = JSON.parse(bodyStr)
        currentContainer = {
          Id: `ctr-${dockerCalls.length}`,
          State: { Running: false, Restarting: false },
          Config: { Labels: spec.Labels },
        }
        res.writeHead(201, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ Id: currentContainer.Id }))
        return
      }
      if (req.method === 'POST' && url.endsWith('/start')) {
        if (currentContainer) currentContainer.State.Running = true
        res.writeHead(204)
        res.end()
        return
      }
      if (req.method === 'DELETE' && url.startsWith('/containers/')) {
        currentContainer = null
        res.writeHead(204)
        res.end()
        return
      }
      if (req.method === 'POST' && url.includes('/kill')) {
        res.writeHead(204)
        res.end()
        return
      }
      res.writeHead(404)
      res.end()
    })
  })
  dockerServer.listen(0, '127.0.0.1')
  await once(dockerServer, 'listening')
  t.after(() => dockerServer.close())
  const { port } = dockerServer.address()

  const session = {
    nodeId: 'node-switch',
    host: { uid: 0, gid: 0, sudo: true, root: '/root/.vm2api' },
    client: fakeClient,
    docker: async () => net.connect(port, '127.0.0.1'),
  }
  const vm = {
    id: 'vm-anthropic-01',
    node_id: 'node-switch',
    proxy: { id: 'px-1', url: 'socks5://198.51.100.10:1080', status: 'healthy' },
    runtime: { egress_mode: 'shared' },
  }

  process.env.KIN_EGRESS_ENGINE = 'go'
  const first = await ensureRemoteSharedEgress(session, vm, projectRoot, { imageRef: 'kin-os-ubuntu:24.04' })
  assert.equal(first.ok, true, JSON.stringify(first))
  assert.equal(first.reused, false)
  const goDigest = currentContainer?.Config?.Labels?.['kin.egress.cfg']
  assert.ok(goDigest)

  dockerCalls.length = 0
  process.env.KIN_EGRESS_ENGINE = 'rust'
  const switched = await ensureRemoteSharedEgress(session, vm, projectRoot, { imageRef: 'kin-os-ubuntu:24.04' })
  assert.equal(switched.ok, true, JSON.stringify(switched))
  assert.equal(switched.reused, false, 'switching Go -> Rust shared egress must rebuild instead of SIGHUPing Go')
  assert.equal(switched.reloaded, false)
  assert.notEqual(currentContainer?.Config?.Labels?.['kin.egress.cfg'], goDigest)
  assert.equal(
    dockerCalls.some((c) => c.includes('/kill')),
    false,
    `must not SIGHUP old Go container on Rust switch: ${dockerCalls.join(', ')}`,
  )
  assert.equal(
    dockerCalls.some((c) => c.startsWith('DELETE /containers/')),
    true,
  )
  assert.equal(
    dockerCalls.some((c) => c.startsWith('POST /containers/create')),
    true,
  )
})
