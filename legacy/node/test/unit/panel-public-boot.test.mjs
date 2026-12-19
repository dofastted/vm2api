import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  publicAllocatedProxy,
  publicPhysicalFeatures,
  publicRuntimeView,
  publicSlotBoot,
  publicVmBootView,
} from '../../src/lib/admin/panel-api.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createQuotaFeed, createPoolSeatStreamHub, servePoolSeatStream } from '../../src/lib/admin/pool-seat-stream.mjs'
import { DashboardCache, MultiTierCacheClient } from '../../src/lib/cache/index.mjs'
import { deriveSlotMachineProfile } from '../../src/lib/identity/slot-machine-profile.mjs'
import { summarizeVm } from '../../src/lib/vm/vm-registry.mjs'

test('publicAllocatedProxy uses publicProxy and drops credentials', () => {
  const bound = {
    id: 'px-1',
    host: '1.2.3.4',
    port: 1080,
    username: 'alice',
    password: 's3cret',
    url: 'socks5://alice:s3cret@1.2.3.4:1080',
  }
  const pool = {
    state: {
      proxies: [{ id: 'px-1', host: '1.2.3.4', port: 1080, username: 'alice', password: 's3cret' }],
    },
    publicProxy(p) {
      return { id: p.id, host: p.host, port: p.port, has_auth: !!(p.username || p.password) }
    },
  }
  const view = publicAllocatedProxy(pool, bound)
  const raw = JSON.stringify(view)
  assert.equal(view.id, 'px-1')
  assert.equal(view.has_auth, true)
  assert.doesNotMatch(raw, /alice|s3cret|socks5:\/\//)
})

test('publicAllocatedProxy fallback omits url and password when pool miss', () => {
  const view = publicAllocatedProxy(null, {
    id: 'px-2',
    host: '9.9.9.9',
    port: 1081,
    username: 'bob',
    password: 'pw',
    url: 'socks5://bob:pw@9.9.9.9:1081',
    has_auth: true,
  })
  assert.equal(view.host, '9.9.9.9')
  assert.equal(view.has_auth, true)
  assert.equal(view.url, undefined)
  assert.equal(view.username, undefined)
  assert.equal(view.password, undefined)
})

test('publicSlotBoot and publicRuntimeView drop host infrastructure', () => {
  const boot = publicSlotBoot({
    ok: true,
    action: 'started',
    engine: 'rust',
    rust_ok: true,
    runtime: {
      container_id: 'abc123deadbeef',
      ip: '166.88.96.199',
      pid: 4242,
      worker_run_dir: '/opt/vm2api/vms/vm-01/run',
      worker_token_file: '/opt/vm2api/vms/vm-01/run/internal.token',
    },
    rust: { ok: true, skipped: false, health: { ok: true }, error: null },
  })
  const raw = JSON.stringify(boot)
  assert.equal(boot.ok, true)
  assert.equal(boot.action, 'started')
  assert.equal(boot.runtime, undefined)
  assert.doesNotMatch(raw, /abc123deadbeef|166\.88\.96\.199|internal\.token|\/opt\/vm2api/)

  const runtime = publicRuntimeView({
    type: 'docker',
    container: 'kin-01',
    container_id: 'abc123deadbeef',
    ip: '1.1.1.1',
    pid: 9,
    worker_run_dir: '/opt/vm2api/vms/vm-01/run',
    worker_token_file: '/secret',
    worker: 'rust',
    egress: 'explicit-socks5',
  })
  assert.deepEqual(runtime, {
    type: 'docker',
    worker: 'rust',
    egress: 'explicit-socks5',
  })
  assert.equal(publicRuntimeView('docker-container'), 'docker-container')
})

test('publicVmBootView exposes state without account or infrastructure identifiers', () => {
  const view = publicVmBootView({
    id: 'vm-01',
    name: 'primary',
    status: 'running',
    platform: 'anthropic',
    family: 'claude',
    inference_engine: 'rust',
    persona_preset: 'official_full',
    schedulable: true,
    schedule_disabled_reason: null,
    email: 'owner@example.com',
    account_uuid: 'account-secret',
    org_uuid: 'org-secret',
    proxy: { id: 'px-1', url: 'socks5://secret' },
    fingerprint: { device_id: 'device-secret' },
    runtime: { container: 'kin-01', ip: '10.0.0.2', pid: 42 },
    ip: '10.0.0.2',
    pid: 42,
    container: 'kin-01',
  })
  assert.deepEqual(view, {
    id: 'vm-01',
    name: 'primary',
    status: 'running',
    platform: 'anthropic',
    family: 'claude',
    inference_engine: 'rust',
    persona_preset: 'official_full',
    prompt_mask_override: null,
    schedulable: true,
    schedule_disabled_reason: null,
    runtime_type: 'docker',
    machine: null,
  })
  assert.doesNotMatch(JSON.stringify(view), /owner@example|secret|kin-01|10\.0\.0\.2/)
})

test('publicPhysicalFeatures exposes observed hardware without secrets', () => {
  const features = publicPhysicalFeatures({
    runtime: { type: 'kvm', identity_collected_at: '2026-10-17T00:00:00.000Z' },
    timezone: 'UTC',
    locale: 'C',
    email: 'owner@example.com',
    access_token: 'tok_secret',
    refresh_token: 'ref_secret',
    proxy: { username: 'alice', password: 's3cret', url: 'socks5://alice:s3cret@10.0.0.2:1080' },
    machine: {
      memory: '4g',
      vcpus: 2,
      cpu_model: 'host',
      mac: '52:54:00:11:22:33',
      disk_serial: 'configured-disk',
      smbios: { manufacturer: 'QEMU', product: 'Standard PC' },
    },
    fingerprint: {
      hostname: 'guest-01',
      os_id: 'ubuntu',
      os_pretty: 'Ubuntu 24.04 LTS',
      kernel_release: '6.8.0-51-generic',
      stainless_arch: 'x64',
      guest_machine_id: 'abc123deadbeefcafe',
      machine_id: 'raw-machine-id',
      device_id: 'device-secret',
      session_id: 'session-secret',
      official_machine_id: 'official-mid',
      official_user_id: 'official-user',
      collected_at: '2026-10-17T01:00:00.000Z',
      timezone: 'Asia/Tokyo',
      locale: 'en_US.UTF-8',
      hardware: {
        observed_at: '2026-10-17T01:02:00.000Z',
        cpu_model: 'Intel Core i7-11700',
        cpu_cores: 8,
        memory_bytes: 17179869184,
        root_disk: 'nvme0n1-serial',
        mac: '3c:22:fb:f9:50:9d',
        dmi: {
          manufacturer: 'Dell Inc.',
          product: 'OptiPlex 7090',
          version: '1.0',
          family: 'OptiPlex',
          serial: 'ABC123',
          uuid: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
        },
        shell: 'bash',
        package_managers: ['apt', 'dpkg'],
        runtimes: 'node',
        machine_id: 'hardware-machine-id',
        access_token: 'hw-token',
      },
    },
  })
  assert.equal(features.observed_at, '2026-10-17T01:02:00.000Z')
  assert.equal(features.runtime_type, 'kvm')
  assert.equal(features.hostname, 'guest-01')
  assert.equal(features.os_id, 'ubuntu')
  assert.equal(features.os_pretty, 'Ubuntu 24.04 LTS')
  assert.equal(features.kernel_release, '6.8.0-51-generic')
  assert.equal(features.arch, 'x64')
  assert.equal(features.machine_id_present, true)
  assert.equal(features.timezone, 'Asia/Tokyo')
  assert.equal(features.locale, 'en_US.UTF-8')
  assert.equal(features.cpu_model, 'Intel Core i7-11700')
  assert.equal(features.cpu_cores, 8)
  assert.equal(features.memory_bytes, 17179869184)
  assert.equal(features.root_disk, 'nvme0n1-serial')
  assert.equal(features.mac, '3c:22:fb:f9:50:9d')
  assert.deepEqual(features.dmi, {
    manufacturer: 'Dell Inc.',
    product: 'OptiPlex 7090',
    version: '1.0',
    family: 'OptiPlex',
    serial: 'ABC123',
    uuid: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
  })
  assert.equal(features.shell, 'bash')
  assert.equal(features.package_managers, 'apt, dpkg')
  assert.equal(features.runtimes, 'node')
  const raw = JSON.stringify(features)
  assert.doesNotMatch(
    raw,
    /tok_secret|ref_secret|alice|s3cret|device-secret|session-secret|official-mid|official-user|raw-machine-id|abc123deadbeefcafe|hardware-machine-id|hw-token|owner@example/,
  )
})

test('publicPhysicalFeatures falls back to public machine spec', () => {
  const features = publicPhysicalFeatures({
    runtime: { type: 'docker' },
    timezone: 'America/Los_Angeles',
    machine: {
      memory: '2g',
      vcpus: 4,
      cpu_model: 'qemu64',
      mac: '52:54:00:aa:bb:cc',
      disk_serial: 'DISK123',
      smbios: { manufacturer: 'Dell Inc.', product: 'OptiPlex 7090' },
    },
    fingerprint: {},
  })
  assert.equal(features.runtime_type, 'docker')
  assert.equal(features.cpu_model, 'qemu64')
  assert.equal(features.cpu_cores, 4)
  assert.equal(features.memory_bytes, 2 * 1024 * 1024 * 1024)
  assert.equal(features.root_disk, 'DISK123')
  assert.equal(features.mac, '52:54:00:aa:bb:cc')
  assert.equal(features.dmi.manufacturer, 'Dell Inc.')
  assert.equal(features.machine_id_present, false)
  assert.equal(features.observed_at, null)
  assert.equal(features.timezone, 'America/Los_Angeles')
})

test('publicPhysicalFeatures and summarizeVm expose 3-OS machine_profile traits without leaking secret seeds or IDs', () => {
  for (const [idx, acct] of ['acct-mac-1', 'acct-win-2', 'acct-lin-3'].entries()) {
    const osOverride = ['darwin', 'win32', 'linux'][idx]
    const mp = deriveSlotMachineProfile({
      accountUuid: acct,
      email: `secret.${idx}@private.corp`,
      osFamily: osOverride,
    })
    const vm = {
      id: `vm-os-${idx}`,
      name: `Slot ${osOverride}`,
      status: 'running',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      timezone: mp.timezone,
      locale: mp.locale,
      machine_profile: mp,
      fingerprint: {},
      claude: { account_uuid: acct, email: `secret.${idx}@private.corp`, has_access: true },
    }
    const features = publicPhysicalFeatures(vm)
    assert.equal(features.os_family, osOverride)
    assert.equal(features.stainless_os, mp.stainless_os)
    assert.equal(features.os_version, mp.os_version)
    assert.equal(features.machine_home, mp.machine_home)
    // The hardware model comes from a per-process random pepper in tests, and the catalog includes 6-core machines,
    // so a fixed minimum fails now and then; the public feature must carry the profile's own core count.
    assert.equal(features.cpu_cores, mp.hardware.cpu_cores)
    const rawFeatures = JSON.stringify(features)
    assert.ok(!rawFeatures.includes(mp.device_id))
    assert.ok(!rawFeatures.includes(mp.machine_id))
    assert.ok(!rawFeatures.includes(mp.tool_id_seed))
    assert.ok(!rawFeatures.includes(mp.session_id_seed))
    assert.ok(!rawFeatures.includes(`secret.${idx}@private.corp`))

    const summary = summarizeVm(vm)
    assert.equal(summary.machine_profile.os_family, osOverride)
    assert.equal(summary.machine_profile.stainless_os, mp.stainless_os)
    assert.equal(summary.machine_profile.tool_id_seed, undefined)
    assert.equal(summary.machine_profile.session_id_seed, undefined)
  }
})

test('pool-seat-stream hub shares singleflight snapshot fetch, tears down timers when empty, and caches tenant scope', async (t) => {
  const scheduler = new EventEmitter()
  scheduler.seatSnapshot = (liveSnap) => ({
    seats: {
      'vm-mine': { inflight: liveSnap?.seq ?? 0 },
      'vm-other': { inflight: 9 },
    },
    codex_seats: {
      'vm-mine': { inflight: 1 },
      'vm-other': { inflight: 2 },
    },
    main_pools: { anthropic: { total: 2, node_ids: ['vm-mine', 'vm-other'] } },
    global_queue_depth: 1,
    claude_queue_depth: 3,
    queue_max: 16,
  })

  let fetchCalls = 0
  let seq = 0
  const runtime = {
    async fetchLiveSnapshot() {
      fetchCalls += 1
      await new Promise((resolve) => setTimeout(resolve, 15))
      seq += 1
      return { seq }
    },
  }

  const hub = createPoolSeatStreamHub({
    getScheduler: () => scheduler,
    schedulerRuntime: runtime,
    throttleMs: 20,
    pollMs: 60,
    pingMs: 0,
  })
  t.after(() => hub.stop())

  const mkConn = () => {
    const req = new EventEmitter()
    const res = new EventEmitter()
    const frames = []
    res.write = (chunk) => {
      frames.push(String(chunk))
      return true
    }
    return { req, res, frames }
  }

  const c1 = mkConn()
  const c2 = mkConn()
  let tenantScopeCalls = 0
  const tenantVisible = () => {
    tenantScopeCalls += 1
    return new Set(['vm-mine'])
  }

  // Two subscribers connecting simultaneously must share ONE singleflight fetchLiveSnapshot.
  servePoolSeatStream({
    req: c1.req,
    res: c1.res,
    hub,
    writeSSEHeaders: () => {},
    visibleVmIds: null,
  })
  servePoolSeatStream({
    req: c2.req,
    res: c2.res,
    hub,
    writeSSEHeaders: () => {},
    visibleVmIds: tenantVisible,
    visibleVmIdsCacheKey: 'user:u-1',
    visibleVmIdsCacheTtlMs: 5_000,
  })

  assert.equal(hub.subscriberCount(), 2)
  assert.equal(hub.isActive(), true)
  await new Promise((resolve) => setTimeout(resolve, 40))
  assert.equal(fetchCalls, 1, 'concurrent initial subscribers share one singleflight fetch')

  // Wait for one shared poll tick; both subscribers receive frames, tenant stays scoped & cached.
  await new Promise((resolve) => setTimeout(resolve, 85))
  assert.ok(fetchCalls >= 2 && fetchCalls <= 3, `expected shared single poll timer, got ${fetchCalls} fetches`)
  assert.equal(tenantScopeCalls, 1, 'tenant visibleVmIds reused within 5s TTL cache')

  const parseSeatFrames = (frames) =>
    frames
      .filter((f) => f.startsWith('event: seats\n'))
      .map((f) => JSON.parse(f.replace(/^event: seats\ndata: /, '').trim()))

  const adminFrames = parseSeatFrames(c1.frames)
  const tenantFrames = parseSeatFrames(c2.frames)
  assert.ok(adminFrames.length >= 2)
  assert.ok(tenantFrames.length >= 2)
  assert.deepEqual(Object.keys(adminFrames[0].seats).sort(), ['vm-mine', 'vm-other'])
  assert.deepEqual(adminFrames[0].main_pools, { anthropic: { total: 2, node_ids: ['vm-mine', 'vm-other'] } })
  assert.equal(adminFrames[0].claude_queue_depth, 3)
  assert.deepEqual(Object.keys(tenantFrames[0].seats), ['vm-mine'])
  assert.deepEqual(Object.keys(tenantFrames[0].codex_seats), ['vm-mine'])
  assert.equal(Object.hasOwn(tenantFrames[0], 'main_pools'), false)
  assert.equal(Object.hasOwn(tenantFrames[0], 'claude_queue_depth'), false)

  // Closing the last subscriber tears down the hub and stops polling completely.
  c1.req.emit('close')
  assert.equal(hub.isActive(), true)
  c2.req.emit('close')
  assert.equal(hub.subscriberCount(), 0)
  assert.equal(hub.isActive(), false)
  const callsAfterClose = fetchCalls
  await new Promise((resolve) => setTimeout(resolve, 140))
  assert.equal(fetchCalls, callsAfterClose, 'no poll fetches after last subscriber closes')
})

test('/api/panel/pool/stream isolates tenants strictly and shares hub per handler', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pool-stream-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const [id, owner] of [
    ['vm-u1', 'u-1'],
    ['vm-u2', 'u-2'],
  ]) {
    fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({ id, platform: 'anthropic', family: 'claude', owner_user_id: owner }),
    )
  }

  const scheduler = new EventEmitter()
  scheduler.seatSnapshot = () => ({
    seats: { 'vm-u1': { inflight: 1 }, 'vm-u2': { inflight: 2 } },
    codex_seats: {},
    main_pools: { anthropic: { total: 2, node_ids: ['vm-u1', 'vm-u2'], queue_depth: 4 } },
    global_queue_depth: 0,
    claude_queue_depth: 4,
    queue_max: 8,
  })
  let liveFetches = 0
  const schedulerRuntime = {
    async fetchLiveSnapshot() {
      liveFetches += 1
      await new Promise((resolve) => setTimeout(resolve, 10))
      return { nodes: [] }
    },
  }
  let currentWho = { panelUser: 't1', panelRole: 'user', panelUserId: 'u-1' }
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    poolScheduler: scheduler,
    schedulerRuntime,
    writeSSEHeaders: () => {},
    requireAuth(req) {
      Object.assign(req, currentWho)
      return true
    },
    json: () => true,
    readBody: async () => ({}),
  })

  const openStream = (who) => {
    currentWho = who
    const req = Object.assign(new EventEmitter(), { method: 'GET', headers: {} })
    const res = Object.assign(new EventEmitter(), { chunks: [] })
    res.write = (chunk) => {
      res.chunks.push(String(chunk))
      return true
    }
    void handlePanel(req, res, new URL('http://localhost/api/panel/pool/stream'))
    t.after(() => req.emit('close'))
    return { req, res }
  }

  const sAdmin = openStream({ panelUser: 'root', panelRole: 'admin', panelUserId: null })
  const s1 = openStream({ panelUser: 't1', panelRole: 'user', panelUserId: 'u-1' })
  const s2 = openStream({ panelUser: 't2', panelRole: 'user', panelUserId: 'u-2' })
  await new Promise((resolve) => setTimeout(resolve, 35))

  assert.equal(liveFetches, 1, 'concurrent admin + tenant streams share one singleflight snapshot fetch')
  const fAdmin = JSON.parse(
    sAdmin.res.chunks.find((c) => c.startsWith('event: seats\n')).replace(/^event: seats\ndata: /, ''),
  )
  const f1 = JSON.parse(s1.res.chunks.find((c) => c.startsWith('event: seats\n')).replace(/^event: seats\ndata: /, ''))
  const f2 = JSON.parse(s2.res.chunks.find((c) => c.startsWith('event: seats\n')).replace(/^event: seats\ndata: /, ''))
  assert.deepEqual(Object.keys(fAdmin.seats).sort(), ['vm-u1', 'vm-u2'])
  assert.deepEqual(fAdmin.main_pools, { anthropic: { total: 2, node_ids: ['vm-u1', 'vm-u2'], queue_depth: 4 } })
  assert.equal(fAdmin.claude_queue_depth, 4)
  assert.deepEqual(Object.keys(f1.seats), ['vm-u1'])
  assert.equal(Object.hasOwn(f1, 'main_pools'), false)
  assert.equal(Object.hasOwn(f1, 'claude_queue_depth'), false)
  assert.deepEqual(Object.keys(f2.seats), ['vm-u2'])
  assert.equal(Object.hasOwn(f2, 'main_pools'), false)
  assert.equal(Object.hasOwn(f2, 'claude_queue_depth'), false)
})

test('quota deltas coalesce, respect tenant visibility and invalidate without viewers', async (t) => {
  let invalidations = 0
  const feed = createQuotaFeed(() => invalidations++, 10)
  const hub = createPoolSeatStreamHub({
    quotaFeed: feed,
    pollMs: 0,
    pingMs: 0,
  })
  t.after(() => hub.stop())
  const frames = []
  const res = new EventEmitter()
  res.write = (chunk) => {
    if (chunk.startsWith('event: quota')) frames.push(JSON.parse(chunk.split('data: ')[1]))
    return true
  }
  const sub = hub.subscribe({
    req: new EventEmitter(),
    res,
    writeSSEHeaders() {},
    visibleVmIds: () => new Set(['mine']),
  })
  const flush = () => new Promise((resolve) => setTimeout(resolve, 30))
  const update = (id, quota) => feed.update(id, () => ({ quota }))
  update('other', { utilization_5h: 0.9 })
  update('mine', { utilization_5h: 0.1 })
  const reading = {
    utilization_5h: 0,
    utilization_7d_oi: 0.2,
    reset_7d: 'later',
    extra: 'private',
  }
  update('mine', reading)
  await flush()
  assert.equal(frames.length, 1)
  assert.deepEqual(Object.keys(frames[0]), ['mine'])
  assert.equal(frames[0].mine.utilization_5h, 0)
  assert.equal(frames[0].mine.utilization_7d_oi, 0.2)
  assert.equal(frames[0].mine.extra, undefined)
  update('mine', reading)
  await flush()
  assert.equal(invalidations, 1)
  feed.update('mine', () => ({
    quota: { utilization_5h: 0.2 },
    windows: [{ id: '5h', used_percent: 20, extra: 'private' }],
  }))
  await flush()
  assert.deepEqual(frames[1].mine.windows, [{ id: '5h', used_percent: 20 }])
  sub.close()
  update('mine', { utilization_5h: 0.4 })
  await flush()
  assert.equal(invalidations, 3)
  assert.equal(frames.length, 2)
})

test('one coalesced quota batch is scoped per subscriber, never crossing tenants', async (t) => {
  const feed = createQuotaFeed(() => {}, 10)
  const hub = createPoolSeatStreamHub({ quotaFeed: feed, pollMs: 0, pingMs: 0 })
  t.after(() => hub.stop())
  const open = (visible) => {
    const frames = []
    const res = new EventEmitter()
    res.write = (chunk) => {
      if (String(chunk).startsWith('event: quota')) frames.push(JSON.parse(String(chunk).split('data: ')[1]))
      return true
    }
    const sub = hub.subscribe({
      req: new EventEmitter(),
      res,
      writeSSEHeaders() {},
      ...(visible ? { visibleVmIds: () => new Set(visible) } : {}),
    })
    return { frames, sub }
  }
  const tenantA = open(['vm-a'])
  const tenantB = open(['vm-b'])
  const admin = open(null)
  const flush = () => new Promise((resolve) => setTimeout(resolve, 30))

  // A single batch carries three slots; each subscriber may only ever see its own.
  feed.update('vm-a', () => ({ quota: { utilization_5h: 0.11 } }))
  feed.update('vm-b', () => ({ quota: { utilization_5h: 0.22 } }))
  feed.update('vm-orphan', () => ({ quota: { utilization_5h: 0.33 } }))
  await flush()
  assert.deepEqual(Object.keys(tenantA.frames[0]), ['vm-a'])
  assert.equal(tenantA.frames[0]['vm-a'].utilization_5h, 0.11)
  assert.deepEqual(Object.keys(tenantB.frames[0]), ['vm-b'])
  assert.equal(tenantB.frames[0]['vm-b'].utilization_5h, 0.22)
  // No `visibleVmIds` means admin scope: the unowned slot reaches admins only.
  assert.deepEqual(Object.keys(admin.frames[0]).sort(), ['vm-a', 'vm-b', 'vm-orphan'])

  // A batch holding nothing visible to a tenant must not write an empty frame to it.
  feed.update('vm-b', () => ({ quota: { utilization_5h: 0.44 } }))
  await flush()
  assert.equal(tenantA.frames.length, 1)
  assert.equal(tenantB.frames.length, 2)
  assert.equal(tenantB.frames[1]['vm-b'].utilization_5h, 0.44)
  tenantA.sub.close()
  tenantB.sub.close()
  admin.sub.close()
})

test('the panel namespace alias expires the panel-vms list cache the quota feed writes to', async (t) => {
  const client = new MultiTierCacheClient({ redisConfig: null, enablePubSub: false })
  t.after(() => client.close?.())
  const dashboard = new DashboardCache(client)
  let builds = 0
  const params = { ep: 'vms', scope: 'test', role: 'admin', ownerUserId: null }
  const read = () =>
    dashboard.getOrSetSWRWithMeta('panel-vms', params, async () => ({ items: [{ id: 'vm-1', build: ++builds }] }), {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
    })

  // Produce, then immediately re-use: the second read must come from cache, not a rebuild.
  assert.equal((await read()).cacheStatus, 'miss')
  assert.equal((await read()).cacheStatus, 'hit')
  assert.equal(builds, 1)

  // Only-violates-the-alias counter-example: an unrelated namespace must leave `panel-vms` intact.
  await dashboard.invalidateNamespace('stats')
  assert.equal((await read()).cacheStatus, 'hit')
  assert.equal(builds, 1)

  // Panel writers say `panel`, so the `panel` alias must keep covering `panel-vms` or the list
  // would serve stale readings after a write.
  await dashboard.invalidateNamespace('panel-vms')
  assert.equal((await read()).cacheStatus, 'miss')
  assert.equal((await read()).cacheStatus, 'hit')
  await dashboard.invalidateNamespace('panel')
  assert.equal((await read()).cacheStatus, 'miss')
  assert.equal(builds, 3)
})

test('a quota mark serves panel-vms once stale and keeps the load in flight', async (t) => {
  const client = new MultiTierCacheClient({ redisConfig: null, enablePubSub: false })
  t.after(() => client.close?.())
  const dashboard = new DashboardCache(client)
  let builds = 0
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  const params = { ep: 'vms', scope: 'test-mark', role: 'admin', ownerUserId: null }
  const read = (opts = {}) =>
    dashboard.getOrSetSWRWithMeta(
      'panel-vms',
      params,
      async () => {
        builds += 1
        const n = builds
        if (n === 1) await gate
        return { items: [{ id: 'vm-1', build: n }] }
      },
      { freshTtlMs: 5_000, ttlMs: 15_000, ...opts },
    )
  // A quota update lands while the first build runs: the next reader still joins that build.
  const first = read()
  dashboard.markNamespaceStale('panel-vms')
  const second = read()
  release()
  assert.equal((await first).cacheStatus, 'miss')
  assert.equal((await second).cacheStatus, 'hit')
  assert.equal(builds, 1)
  // A later mark immediately after write (<250ms, no fresh-window floor): served once from cache
  // as stale, rebuilt in the background, then fresh.
  const markedAt = Date.now()
  dashboard.markNamespaceStale('panel-vms', markedAt)
  // The background rebuild must be stamped after the mark (not within the same millisecond).
  await new Promise((r) => setTimeout(r, 5))
  const stale = await read({ now: markedAt + 10 })
  assert.equal(stale.cacheStatus, 'stale')
  assert.equal(stale.value.items[0].build, 1)
  for (let i = 0; i < 50 && builds < 2; i += 1) await new Promise((r) => setTimeout(r, 5))
  const fresh = await read()
  assert.equal(fresh.cacheStatus, 'hit')
  assert.equal(fresh.value.items[0].build, 2)
  assert.equal(builds, 2)
})
