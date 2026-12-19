import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import {
  collectLivePanelCredentials,
  invalidateLiveCredentialCache,
  publicLiveCredential,
} from '../../src/lib/admin/panel-live-credentials.mjs'

function tmpDir(prefix = 'kin-live-cred-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

test('live credential prefers newer file TTL over stale worker snapshot', () => {
  const now = Date.now()
  const live = publicLiveCredential(
    {
      ok: true,
      credential: {
        has_access: true,
        has_refresh: true,
        needs_refresh: true,
        expires_at: now - 3600_000,
        credential_state: 'expired_refreshable',
      },
    },
    {
      has_access: true,
      has_refresh: true,
      expires_at: now + 8 * 3600_000,
    },
    now,
  )
  assert.equal(live.credential_state, 'fresh')
  assert.equal(live.needs_refresh, false)
  assert.ok(live.expires_at > now)
  assert.equal(live.source, 'slot-credentials')
})

test('fresh TTL drops leftover invalid_grant last_error', () => {
  const now = Date.now()
  const live = publicLiveCredential(
    {
      ok: true,
      last_error: 'OAuth refresh failed (invalid_grant): Refresh token not found or invalid',
      last_error_class: 'fatal',
      credential: {
        has_access: true,
        has_refresh: true,
        needs_refresh: false,
        expires_at: now + 8 * 3600_000,
      },
    },
    {
      has_access: true,
      has_refresh: true,
      expires_at: now + 8 * 3600_000,
    },
    now,
  )
  assert.equal(live.credential_state, 'fresh')
  assert.equal(live.last_error, null)
  assert.equal(live.last_error_class, null)
})

test('live credential keeps expired_refreshable when both TTLs are past', () => {
  const now = Date.now()
  const live = publicLiveCredential(
    null,
    {
      has_access: true,
      has_refresh: true,
      expires_at: now - 60_000,
    },
    now,
  )
  assert.equal(live.credential_state, 'expired_refreshable')
  assert.equal(live.needs_refresh, true)
  assert.equal(live.source, 'slot-credentials')
})

test('live collect reads slot credentials.json when vm.json TTL is stale', async () => {
  invalidateLiveCredentialCache()
  const project = tmpDir()
  const vms = path.join(project, 'vms')
  const home = path.join(vms, 'vm-06', 'cli-home', '.claude')
  fs.mkdirSync(home, { recursive: true })
  const freshMs = Date.now() + 7 * 3600_000
  fs.writeFileSync(
    path.join(vms, 'vm-06.json'),
    JSON.stringify({
      id: 'vm-06',
      name: '06',
      status: 'running',
      claude: {
        has_access: true,
        has_refresh: true,
        expires_at: Math.floor((Date.now() - 3600_000) / 1000),
        refreshed_at: '2026-08-20T00:00:00.000Z',
      },
      policy: { maxConcurrency: 4, weight: 1 },
    }),
  )
  fs.writeFileSync(
    path.join(home, 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'test-access',
        refreshToken: 'test-refresh',
        expiresAt: freshMs,
      },
    }),
  )
  const live = await collectLivePanelCredentials(
    project,
    [{ id: 'vm-06', expires_at: Math.floor((Date.now() - 3600_000) / 1000) }],
    { cacheMs: 0 },
  )
  const cred = live.get('vm-06')
  assert.ok(cred)
  assert.equal(cred.has_access, true)
  assert.ok(cred.expires_at >= freshMs - 1000)
  assert.equal(cred.credential_state, 'fresh')
  assert.ok(!JSON.stringify(cred).includes('test-access'))
  assert.ok(!JSON.stringify(cred).includes('test-refresh'))
  const mirrored = JSON.parse(fs.readFileSync(path.join(vms, 'vm-06.json'), 'utf8'))
  assert.ok(Number(mirrored.claude.expires_at) > Date.now() / 1000 - 10)
  assert.ok(!JSON.stringify(mirrored).includes('test-access'))
  // A stopped slot skips kernel UDS health probing, but still reads its local credential file
  // fallback so latest credential expiry stays visible in the panel.
  const stopped = await collectLivePanelCredentials(project, [{ id: 'vm-06', status: 'stopped' }], {
    cacheMs: 0,
    mirror: false,
  })
  const stoppedCred = stopped.get('vm-06')
  assert.ok(stoppedCred)
  assert.equal(stoppedCred.has_access, true)
  assert.equal(stoppedCred.source, 'slot-credentials')
  assert.ok(stoppedCred.expires_at >= freshMs - 1000)
})

test('per-VM live credential cache isolates single-VM cacheMs=0 refresh and mirror=false skips disk write', async () => {
  invalidateLiveCredentialCache()
  const project = tmpDir()
  const vms = path.join(project, 'vms')
  const staleSec = Math.floor((Date.now() - 3600_000) / 1000)
  const freshA1 = Date.now() + 2 * 3600_000
  const freshA2 = Date.now() + 6 * 3600_000
  const freshB1 = Date.now() + 3 * 3600_000
  const freshB2 = Date.now() + 8 * 3600_000

  for (const [id, expMs] of [
    ['vm-a', freshA1],
    ['vm-b', freshB1],
  ]) {
    const home = path.join(vms, id, 'cli-home', '.claude')
    fs.mkdirSync(home, { recursive: true })
    fs.writeFileSync(
      path.join(vms, `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        status: 'running',
        claude: { has_access: true, has_refresh: true, expires_at: staleSec },
      }),
    )
    fs.writeFileSync(
      path.join(home, 'credentials.json'),
      JSON.stringify({ claudeAiOauth: { accessToken: `tok-${id}`, refreshToken: `rt-${id}`, expiresAt: expMs } }),
    )
  }

  // Warm both VMs without mirroring to disk
  const warm = await collectLivePanelCredentials(
    project,
    [
      { id: 'vm-a', expires_at: staleSec },
      { id: 'vm-b', expires_at: staleSec },
    ],
    { cacheMs: 30_000, mirror: false },
  )
  assert.ok(Math.abs(warm.get('vm-a').expires_at - freshA1) <= 1000)
  assert.ok(Math.abs(warm.get('vm-b').expires_at - freshB1) <= 1000)
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(vms, 'vm-a.json'), 'utf8')).claude.expires_at,
    staleSec,
    'mirror: false must not mutate vm.json during panel GET',
  )

  // Mutate both credential files on disk; cacheMs=0 for vm-a ONLY must refresh vm-a without busting vm-b
  fs.writeFileSync(
    path.join(vms, 'vm-a', 'cli-home', '.claude', 'credentials.json'),
    JSON.stringify({ claudeAiOauth: { accessToken: 'tok-a2', refreshToken: 'rt-a2', expiresAt: freshA2 } }),
  )
  fs.writeFileSync(
    path.join(vms, 'vm-b', 'cli-home', '.claude', 'credentials.json'),
    JSON.stringify({ claudeAiOauth: { accessToken: 'tok-b2', refreshToken: 'rt-b2', expiresAt: freshB2 } }),
  )

  const single = await collectLivePanelCredentials(project, [{ id: 'vm-a', expires_at: staleSec }], {
    cacheMs: 0,
    mirror: false,
  })
  assert.ok(Math.abs(single.get('vm-a').expires_at - freshA2) <= 1000)
  assert.equal(single.has('vm-b'), false)

  // Subsequent full read hits vm-a (updated freshA2) AND vm-b (still cached freshB1 — not evicted!)
  const after = await collectLivePanelCredentials(
    project,
    [
      { id: 'vm-a', expires_at: staleSec },
      { id: 'vm-b', expires_at: staleSec },
    ],
    { cacheMs: 30_000, mirror: false },
  )
  assert.ok(Math.abs(after.get('vm-a').expires_at - freshA2) <= 1000)
  assert.ok(
    Math.abs(after.get('vm-b').expires_at - freshB1) <= 1000,
    'single-VM cacheMs=0 refresh must not poison or evict sibling VM caches',
  )

  // Targeted invalidation drops only vm-b
  invalidateLiveCredentialCache('vm-b', project)
  const afterInv = await collectLivePanelCredentials(
    project,
    [
      { id: 'vm-a', expires_at: staleSec },
      { id: 'vm-b', expires_at: staleSec },
    ],
    { cacheMs: 30_000, mirror: false },
  )
  assert.ok(Math.abs(afterInv.get('vm-b').expires_at - freshB2) <= 1000)
  invalidateLiveCredentialCache(null, project)
})

test('concurrent slow-probe invalidation and cacheMs=0 override never overwrite fresher cache entry', async (t) => {
  invalidateLiveCredentialCache()
  const project = tmpDir('kin-lcr-')
  const socketPath =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\kin-lcr-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`
      : path.join(project, 'k.sock')
  const vm = { id: 'vm-race', runtime: { kernel_socket: socketPath } }

  let healthCalls = 0
  const waiters = []
  const queue = []
  const sendHealth = (res, expiresAt) => {
    res.writeHead(200, { 'content-type': 'application/json', connection: 'close' })
    res.end(
      JSON.stringify({
        ok: true,
        credential: { has_access: true, has_refresh: true, expires_at: expiresAt },
      }),
    )
  }
  const server = http.createServer((req, res) => {
    if (req.url === '/internal/health') {
      healthCalls += 1
      const entry = { call: healthCalls, res }
      const waiter = waiters.shift()
      if (waiter) waiter(entry)
      else queue.push(entry)
      return
    }
    res.writeHead(404, { connection: 'close' })
    res.end()
  })
  const nextHealthRequest = () =>
    queue.length > 0 ? Promise.resolve(queue.shift()) : new Promise((resolve) => waiters.push(resolve))

  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(async () => {
    invalidateLiveCredentialCache()
    server.closeAllConnections?.()
    await new Promise((resolve) => server.close(() => resolve()))
    fs.rmSync(project, { recursive: true, force: true })
  })

  const base = Date.now()
  const stale1 = base + 1 * 3600_000
  const fresh2 = base + 5 * 3600_000
  const stale3 = base + 2 * 3600_000
  const fresh4 = base + 6 * 3600_000
  const stale5 = base + 3 * 3600_000
  const fresh6 = base + 7 * 3600_000

  // Case 1: targeted invalidation while slow probe #1 is in flight
  const slow1 = collectLivePanelCredentials(project, [vm], { cacheMs: 30_000, timeoutMs: 5_000, mirror: false })
  const req1 = await nextHealthRequest()
  invalidateLiveCredentialCache('vm-race', project)
  const fast2 = collectLivePanelCredentials(project, [vm], { cacheMs: 30_000, timeoutMs: 5_000, mirror: false })
  const req2 = await nextHealthRequest()
  sendHealth(req2.res, fresh2)
  assert.equal((await fast2).get('vm-race').expires_at, fresh2)
  sendHealth(req1.res, stale1)
  assert.equal((await slow1).get('vm-race').expires_at, stale1)
  const hitAfterInv = await collectLivePanelCredentials(project, [vm], {
    cacheMs: 30_000,
    timeoutMs: 5_000,
    mirror: false,
  })
  assert.equal(healthCalls, 2, 'must serve fresher cached entry without re-probing')
  assert.equal(hitAfterInv.get('vm-race').expires_at, fresh2, 'stale probe after invalidate must not overwrite cache')

  // Case 2: global epoch invalidation while slow probe #3 is in flight
  invalidateLiveCredentialCache()
  const slow3 = collectLivePanelCredentials(project, [vm], { cacheMs: 30_000, timeoutMs: 5_000, mirror: false })
  const req3 = await nextHealthRequest()
  invalidateLiveCredentialCache()
  sendHealth(req3.res, stale3)
  await slow3
  const afterGlobal = collectLivePanelCredentials(project, [vm], {
    cacheMs: 30_000,
    timeoutMs: 5_000,
    mirror: false,
  })
  const req4 = await nextHealthRequest()
  sendHealth(req4.res, fresh4)
  assert.equal(healthCalls, 4, 'globally invalidated slow probe must not populate cache')
  assert.equal((await afterGlobal).get('vm-race').expires_at, fresh4)

  // Case 3: concurrent cacheMs=0 override while slow probe #5 is in flight
  invalidateLiveCredentialCache()
  const slow5 = collectLivePanelCredentials(project, [vm], { cacheMs: 30_000, timeoutMs: 5_000, mirror: false })
  const req5 = await nextHealthRequest()
  const override6 = collectLivePanelCredentials(project, [vm], { cacheMs: 0, timeoutMs: 5_000, mirror: false })
  const req6 = await nextHealthRequest()
  sendHealth(req6.res, fresh6)
  assert.equal((await override6).get('vm-race').expires_at, fresh6)
  sendHealth(req5.res, stale5)
  assert.equal((await slow5).get('vm-race').expires_at, stale5)
  const hitAfterOverride = await collectLivePanelCredentials(project, [vm], {
    cacheMs: 30_000,
    timeoutMs: 5_000,
    mirror: false,
  })
  assert.equal(healthCalls, 6, 'cacheMs=0 result must remain cached after slow probe resolves')
  assert.equal(
    hitAfterOverride.get('vm-race').expires_at,
    fresh6,
    'stale probe superseded by cacheMs=0 override must not overwrite cache',
  )
})
