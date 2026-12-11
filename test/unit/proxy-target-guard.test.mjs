import test, { beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import net from 'node:net'
import {
  isBlockedAddress,
  parseIpLiteral,
  proxyTargetGuarded,
  resolveProxyTarget,
} from '../../src/lib/vm/proxy-target-guard.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

// ProxyPool persists to PostgreSQL; each test gets its own migrated store as the process-global one.
let testDb = null
beforeEach(async () => {
  testDb = await openTestDatabase({ global: true, prefix: 'proxy_target_guard' })
})
afterEach(async () => {
  await testDb?.close()
  testDb = null
})

function makePool(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pxg-'))
  const pool = new ProxyPool({ dataDir: dir })
  pool.stopScheduler()
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  return pool
}

const fakeLookup = (table) => async (name) => {
  if (!table[name]) throw Object.assign(new Error('ENOTFOUND'), { code: 'ENOTFOUND' })
  return table[name].map((address) => ({ address, family: net.isIPv6(address) ? 6 : 4 }))
}

test('guard: IP literal variants read like inet_aton', () => {
  for (const [input, want] of [
    ['127.1', '127.0.0.1'],
    ['2130706433', '127.0.0.1'],
    ['0x7f000001', '127.0.0.1'],
    ['0x7f.1', '127.0.0.1'],
    ['0177.0.0.1', '127.0.0.1'],
    ['10.1', '10.0.0.1'],
    ['127.0.0.1.', '127.0.0.1'],
    ['[::1]', '::1'],
  ]) {
    assert.equal(parseIpLiteral(input), want, input)
  }
  for (const input of ['example.com', '256.1.1.1', '1.2.3.4.5', '08.1.1.1', '127.0.0.1.nip.io']) {
    assert.equal(parseIpLiteral(input), null, input)
  }
})

test('guard: internal, reserved and IPv4-in-IPv6 addresses are blocked; public ones pass', () => {
  for (const ip of [
    '127.0.0.1',
    '0.0.0.0',
    '10.0.0.1',
    '172.16.0.1',
    '172.31.255.255',
    '192.168.1.1',
    '169.254.169.254',
    '100.64.0.1',
    '224.0.0.1',
    '240.0.0.1',
    '255.255.255.255',
    '198.18.0.1',
    '::',
    '::1',
    'fe80::1',
    'fc00::1',
    'fd12::1',
    '::ffff:127.0.0.1',
    '::ffff:a00:1',
    '64:ff9b::7f00:1',
    '2002:a00:1::1',
  ]) {
    assert.equal(isBlockedAddress(ip), true, ip)
  }
  for (const ip of ['8.8.8.8', '1.1.1.1', '2606:4700::1111']) assert.equal(isBlockedAddress(ip), false, ip)
})

test('guard: own addresses from KIN_PROXY_GUARD_OWN_ADDRESSES are blocked', (t) => {
  const prev = process.env.KIN_PROXY_GUARD_OWN_ADDRESSES
  t.after(() => {
    if (prev === undefined) delete process.env.KIN_PROXY_GUARD_OWN_ADDRESSES
    else process.env.KIN_PROXY_GUARD_OWN_ADDRESSES = prev
  })
  process.env.KIN_PROXY_GUARD_OWN_ADDRESSES = '45.58.174.2, 179.255.133.127'
  assert.equal(isBlockedAddress('45.58.174.2'), true)
  assert.equal(isBlockedAddress('179.255.133.127'), true)
})

test('guard: names are resolved and refused when any address is internal', async () => {
  const lookup = fakeLookup({
    'proxy.example.net': ['8.8.8.8'],
    '127.0.0.1.nip.io': ['127.0.0.1'],
    'mixed.example.net': ['8.8.4.4', '192.168.1.1'],
  })
  assert.deepEqual(await resolveProxyTarget('proxy.example.net', { lookup }), { ok: true, address: '8.8.8.8' })
  assert.deepEqual(await resolveProxyTarget('PROXY.example.net.', { lookup }), { ok: true, address: '8.8.8.8' })
  for (const host of [
    '127.0.0.1.nip.io',
    'mixed.example.net',
    'localhost',
    'localhost.',
    'foo.localhost',
    'db.internal',
    'intranet',
    '127.1',
    '2130706433',
    'fe80::1%eth0',
  ]) {
    assert.equal((await resolveProxyTarget(host, { lookup })).error, 'internal_target', host)
  }
  assert.equal((await resolveProxyTarget('nowhere.example.net', { lookup })).error, 'unresolvable')
  assert.deepEqual(await resolveProxyTarget('8.8.8.8', { lookup }), { ok: true, address: '8.8.8.8' })
})

test('import (guarded): internal targets are skipped and never stored; public ones import', async (t) => {
  const pool = makePool(t)
  const resolve = (host) =>
    resolveProxyTarget(host, { lookup: fakeLookup({ 'ok.example.net': ['8.8.8.8'], 'evil.nip.io': ['10.0.0.1'] }) })
  const lines = [
    'http://127.0.0.1:8080',
    'socks5://u:p@localhost:22',
    '0.0.0.0:80',
    '172.17.0.1:2375',
    '169.254.169.254:80',
    '[::1]:80',
    'evil.nip.io:1080',
    '8.8.8.8:1080:u:p',
    'ok.example.net:1080:u:p',
  ].join('\n')
  const result = await pool.importLinesGuarded(lines, { ownerUserId: 'u_1' }, { resolve })
  assert.equal(result.added, 2)
  assert.equal(result.skipped, 7)
  assert.ok(result.skip_details.every((d) => d.reason === 'internal_target'))
  assert.deepEqual(pool.state.proxies.map((p) => p.host).sort(), ['8.8.8.8', 'ok.example.net'])
})

test('import (admin, unguarded): platform loopback forwarders still import', (t) => {
  const pool = makePool(t)
  const result = pool.importLines('127.0.0.1:7890')
  assert.equal(result.added, 1)
})

test('probe: a user-owned row on an internal target is refused before any connection', async (t) => {
  const pool = makePool(t)
  let hits = 0
  const server = net.createServer((s) => {
    hits++
    s.destroy()
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  t.after(() => server.close())
  const { port } = server.address()
  pool.importLines(`127.0.0.1:${port}`, { ownerUserId: 'u_1' })
  const row = pool.state.proxies[0]
  assert.equal(proxyTargetGuarded(row), true)
  const result = await pool.probeById(row.id)
  assert.equal(result.probe.ok, false)
  assert.equal(result.probe.error, 'internal_target')
  assert.equal(hits, 0)
})
