import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import http from 'node:http'
import net from 'node:net'
import { once } from 'node:events'
import {
  canReloadRemoteEgress,
  canReuseRemoteEgress,
  ensureRemoteNetwork,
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
