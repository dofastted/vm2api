import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  buildDashboard,
  buildVmDetail,
  buildVmList,
  publicAllocatedProxy,
  summarizeProxyPool,
} from '../../src/lib/admin/panel-api.mjs'
import net from 'node:net'
import { once } from 'node:events'
import tls from 'node:tls'
import pg from 'pg'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

function tmpDir(t, prefix = 'kin-panel-') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  return dir
}

// Every store opened here, so the last test can prove each one was dropped again.
const openedStores = []

async function makePool(t, options) {
  const testDb = await openTestDatabase({ prefix: 'panel_api_proxy' })
  openedStores.push({ schema: testDb.schema, schemaUrl: testDb.schemaUrl })
  let pool
  t.after(async () => {
    try {
      pool?.stopScheduler()
      await pool?.flush()
    } finally {
      await testDb.close()
    }
  })
  pool = new ProxyPool({ ...options, db: testDb.db, pgPool: testDb.pgPool })
  pool.stopScheduler()
  return pool
}

function fakeQuota() {
  return {
    config: { safety_ratio: 0.95 },
    snapshot: () => ({ accounts: [], safety_ratio: 0.95 }),
  }
}

function writeVm(project, rec) {
  const dir = path.join(project, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, `${rec.id}.json`), JSON.stringify(rec, null, 2))
}

test('admin vm list and detail carry tenant owner and origin', async (t) => {
  const project = tmpDir(t)
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, { id: 'vm-t1', status: 'stopped', claude: {}, owner_user_id: 'u1', origin: 'user_created' })
  writeVm(project, { id: 'vm-p1', status: 'stopped', claude: {} })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const quota = fakeQuota()
  const listed = await buildVmList({ cfg, accountQuota: quota, routingConfig: {} })
  const tenant = listed.data.items.find((item) => item.id === 'vm-t1')
  assert.equal(tenant.owner_user_id, 'u1')
  assert.equal(tenant.origin, 'user_created')
  const platform = listed.data.items.find((item) => item.id === 'vm-p1')
  assert.equal(platform.owner_user_id, null)
  assert.equal(platform.origin, 'platform')
  const detail = await buildVmDetail({ cfg, accountQuota: quota, id: 'vm-t1' })
  assert.equal(detail.data.vm.owner_user_id, 'u1')
  assert.equal(detail.data.vm.origin, 'user_created')
})

test('summarizeProxyPool includes disconnect_on_error', async (t) => {
  assert.deepEqual(summarizeProxyPool(null), {
    total: 0,
    free: 0,
    bound: 0,
    ok: 0,
    dead: 0,
    probing: false,
    disconnect_on_error: false,
  })
  const pool = await makePool(t, { dataDir: tmpDir(t) })
  pool.importLines('10.0.0.9:1080')
  pool.updateConfig({ enabled: false, disconnect_on_error: true })
  const sum = summarizeProxyPool(pool)
  assert.equal(sum.total, 1)
  assert.equal(sum.free, 1)
  assert.equal(sum.disconnect_on_error, true)
})

test('dashboard and vm detail merge pool health onto bound VM', async (t) => {
  const project = tmpDir(t)
  const dataDir = path.join(project, 'data')
  fs.mkdirSync(dataDir, { recursive: true })
  writeVm(project, {
    id: 'vm-02',
    name: '02',
    status: 'stopped',
    proxy_cli_enabled: true,
    proxy: { id: 'px-will-replace', host: '10.9.9.9', port: 1080, scheme: 'socks5', url: 'socks5://10.9.9.9:1080' },
    claude: {},
    policy: { maxConcurrency: 4, weight: 1, priority: 8 },
  })
  const pool = await makePool(t, { dataDir })
  pool.importLines('10.8.8.8:1080')
  const px = pool.snapshot().proxies[0]
  pool.bind(px.id, 'vm-02')
  const bound = pool.state.proxies[0]
  bound.status = 'ok'
  bound.latency_ms = 12
  bound.last_probe_at = '2026-01-01T00:00:00Z'
  bound.geo_ip = '203.0.113.9'
  bound.geo_country = 'Japan'
  bound.geo_country_code = 'JP'
  bound.geo_city = 'Shinjuku'
  bound.geo_timezone = 'Asia/Tokyo'
  bound.geo_checked_at = '2026-01-01T00:00:00Z'
  bound.label = '东京-2'
  pool.save()

  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const quota = fakeQuota()
  const dash = await buildDashboard({
    cfg,
    accountQuota: quota,
    stickyRouter: { stats: () => ({ active_sessions: 0 }) },
    routingConfig: { sticky: { enabled: true }, quota: { safety_ratio: 0.95 } },
    stats: {},
    proxyPool: pool,
  })
  assert.equal(dash.ok, true)
  assert.equal(dash.data.proxy_pool.total, 1)
  assert.equal(dash.data.proxy_pool.bound, 1)
  const vm = dash.data.vms.find((item) => item.id === 'vm-02')
  assert.equal(vm.proxy_configured, true)
  assert.equal(vm.can_import_credential, true)
  assert.equal(vm.proxy.status, 'ok')
  assert.equal(vm.proxy.latency_ms, 12)
  assert.equal(vm.proxy.host, '10.8.8.8')
  assert.equal(vm.proxy.label, '东京-2', '槽位代理带上池里的实时名称')
  assert.equal(vm.proxy.geo.timezone, 'Asia/Tokyo')
  assert.equal(vm.proxy.geo.country_code, 'JP')
  assert.equal(vm.proxy.url, undefined)
  const listed = await buildVmList({ cfg, accountQuota: quota, routingConfig: {}, proxyPool: pool })
  const listedVm = listed.data.items.find((item) => item.id === 'vm-02')
  assert.equal(listedVm.schedule_level, 8)
  assert.equal(listedVm.schedule_level_mode, 'manual')

  const detail = await buildVmDetail({ cfg, accountQuota: quota, id: 'vm-02', proxyPool: pool })
  assert.equal(detail.ok, true)
  assert.equal(detail.data.vm.proxy_configured, true)
  assert.equal(detail.data.vm.schedule_level, listedVm.schedule_level)
  assert.equal(detail.data.vm.schedule_level_mode, listedVm.schedule_level_mode)
  assert.equal(detail.data.proxy.status, 'ok')
  assert.equal(detail.data.proxy.geo.timezone, 'Asia/Tokyo')
  assert.equal(detail.data.proxy_pool.bound, 1)
})

test('dashboard and vm list report the slot form and fixed machine spec', async (t) => {
  const project = tmpDir(t)
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  const machine = { memory: '2g', vcpus: 4, disk_gb: 40 }
  writeVm(project, { id: 'vm-kvm', status: 'stopped', runtime: { type: 'kvm' }, machine, claude: {} })
  writeVm(project, { id: 'vm-old', status: 'stopped', claude: {} })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const quota = fakeQuota()
  const dash = await buildDashboard({
    cfg,
    accountQuota: quota,
    stickyRouter: { stats: () => ({ active_sessions: 0 }) },
    routingConfig: {},
    stats: {},
  })
  const listed = await buildVmList({ cfg, accountQuota: quota, routingConfig: {} })
  for (const items of [dash.data.vms, listed.data.items]) {
    const kvm = items.find((item) => item.id === 'vm-kvm')
    assert.equal(kvm.runtime_type, 'kvm')
    assert.deepEqual(kvm.machine, machine)
    const old = items.find((item) => item.id === 'vm-old')
    assert.equal(old.runtime_type, 'docker', 'slots without runtime predate KVM and are containers')
    assert.equal(old.machine, null)
  }
})

test('dead bound proxy blocks credential import', async (t) => {
  const project = tmpDir(t)
  const dataDir = path.join(project, 'data')
  fs.mkdirSync(dataDir, { recursive: true })
  writeVm(project, {
    id: 'vm-03',
    name: '03',
    status: 'stopped',
    proxy: { id: 'px-dead', host: '10.7.7.7', port: 1080, url: 'socks5://10.7.7.7:1080' },
    claude: {},
    policy: {},
  })
  const pool = await makePool(t, { dataDir })
  pool.importLines('10.7.7.7:1080')
  const id = pool.snapshot().proxies[0].id
  pool.bind(id, 'vm-03')
  pool.setEnabled(id, false)
  const cfg = { paths: { project }, rewrite: {}, base_url: '' }
  const detail = await buildVmDetail({ cfg, accountQuota: fakeQuota(), id: 'vm-03', proxyPool: pool })
  assert.equal(detail.data.vm.proxy_configured, true)
  assert.equal(detail.data.vm.can_import_credential, false)
  assert.equal(detail.data.vm.proxy.status, 'dead')
})

test('vm detail exposes Go credential ownership and Rust kernel health', async (t) => {
  const project = tmpDir(t)
  writeVm(project, {
    id: 'vm-rust',
    name: 'Rust slot',
    status: 'running',
    inference_engine: 'rust',
    claude: {},
    policy: {},
  })
  let healthCalls = 0
  const detail = await buildVmDetail({
    cfg: { paths: { project }, rewrite: {}, base_url: '' },
    accountQuota: fakeQuota(),
    id: 'vm-rust',
    routingConfig: { inference: { engine: 'go' } },
    kernelHealth: async ({ id }) => {
      healthCalls += 1
      assert.equal(id, 'vm-rust')
      return {
        go: { reachable: true, status: 200, worker_version: 'go-1.0.0' },
        rust: { reachable: true, status: 200, worker_version: 'rust-0.1.0' },
      }
    },
  })

  assert.equal(healthCalls, 1)
  assert.deepEqual(
    {
      credential_owner: detail.data.kernel.credential_owner,
      configured_engine: detail.data.kernel.configured_engine,
      resolved_engine: detail.data.kernel.resolved_engine,
      active_engine: detail.data.kernel.active_engine,
      go_health: detail.data.kernel.go_health,
      rust_health: detail.data.kernel.rust_health,
    },
    {
      credential_owner: 'go',
      configured_engine: 'rust',
      resolved_engine: 'rust',
      active_engine: 'rust',
      go_health: { reachable: true, status: 200, worker_version: 'go-1.0.0' },
      rust_health: { reachable: true, status: 200, worker_version: 'rust-0.1.0' },
    },
  )
})

test('vm detail rust-only health does not fall back to go', async (t) => {
  const project = tmpDir(t)
  writeVm(project, {
    id: 'vm-rust',
    name: 'Rust slot',
    status: 'running',
    inference_engine: 'rust',
    claude: {},
    policy: {},
  })
  const rustOnly = await buildVmDetail({
    cfg: { paths: { project }, rewrite: {}, base_url: '' },
    accountQuota: fakeQuota(),
    id: 'vm-rust',
    routingConfig: { inference: { engine: 'rust' } },
    kernelHealth: async () => ({
      rust: { reachable: true, status: 200, worker_version: 'rust-0.1.0' },
    }),
  })
  assert.equal(rustOnly.data.kernel.active_engine, 'rust')
  assert.equal(rustOnly.data.kernel.go_health, null)
  assert.equal(rustOnly.data.kernel.rust_health.reachable, true)

  const rustDown = await buildVmDetail({
    cfg: { paths: { project }, rewrite: {}, base_url: '' },
    accountQuota: fakeQuota(),
    id: 'vm-rust',
    routingConfig: { inference: { engine: 'rust' } },
    kernelHealth: async () => ({
      go: { reachable: true, status: 200, worker_version: 'go-1.0.0' },
      rust: { reachable: false, status: 0, error_code: 'worker_unavailable' },
    }),
  })
  assert.equal(rustDown.data.kernel.active_engine, null)
  assert.equal(rustDown.data.kernel.go_health.reachable, true)
})

test('GPT vm detail exposes codex_health and hides Claude kernel/official_cc', async (t) => {
  const project = tmpDir(t)
  writeVm(project, {
    id: 'vm-gpt',
    name: 'GPT slot',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    claude: {},
    policy: {},
  })
  const detail = await buildVmDetail({
    cfg: { paths: { project }, rewrite: {}, base_url: '' },
    accountQuota: fakeQuota(),
    id: 'vm-gpt',
    routingConfig: { inference: { engine: 'rust' } },
    kernelHealth: async ({ id }) => {
      assert.equal(id, 'vm-gpt')
      return {
        codex: {
          reachable: true,
          worker_version: '0.1.0',
          engine: 'codex',
          proxy_ok: true,
          accounts: 1,
          vm_id: 'vm-gpt',
        },
      }
    },
  })
  assert.equal(detail.ok, true)
  assert.equal(detail.data.official_cc, null)
  assert.deepEqual(detail.data.kernel, {
    credential_owner: 'codex',
    configured_engine: null,
    resolved_engine: null,
    active_engine: null,
    go_health: null,
    rust_health: null,
    codex_health: {
      reachable: true,
      worker_version: '0.1.0',
      engine: 'codex',
      proxy_ok: true,
      accounts: 1,
      vm_id: 'vm-gpt',
    },
  })
})

test('VM list exposes Rust node penalty as Claude circuit and resetVmCircuit unrests the Rust node', async (t) => {
  const { resetVmCircuit } = await import('../../src/lib/admin/panel-api.mjs')
  const project = tmpDir(t)
  writeVm(project, { id: 'vm-c1', name: 'c1', claude: { account_uuid: 'acct-circuit' } })
  writeVm(project, { id: 'vm-x1', name: 'x1', platform: 'openai', family: 'codex' })
  const cfg = { paths: { project } }
  const until = Date.now() + 45_000
  const nodePenalties = new Map([['vm-c1', { until, reason: 'upstream_500', ladder_step: 2 }]])
  const unrested = []
  const poolScheduler = {
    nodePenalties: () => nodePenalties,
    unrestVmNode: (vmId) => {
      unrested.push(vmId)
      nodePenalties.delete(vmId)
      return true
    },
  }
  const listed = await buildVmList({ cfg, accountQuota: fakeQuota(), poolScheduler, routingConfig: {} })
  const claude = listed.data.items.find((item) => item.id === 'vm-c1')
  assert.equal(claude.circuit.state, 'open')
  assert.equal(claude.circuit.source, 'rust_scheduler')
  assert.equal(claude.circuit.account_id, 'acct-circuit')
  assert.equal(claude.circuit.failures, 2)
  assert.equal(claude.circuit.open_until, until)
  assert.equal(listed.data.items.find((item) => item.id === 'vm-x1').circuit, null)

  const reset = resetVmCircuit({ cfg, poolScheduler, id: 'vm-c1' })
  assert.equal(reset.ok, true)
  assert.deepEqual(unrested, ['vm-c1'])
  assert.equal(reset.data.unrested, true)
  assert.equal(reset.data.circuit.state, 'closed')
  assert.equal(reset.data.circuit.failures, 0)
  assert.equal(reset.data.circuit.source, 'rust_scheduler')
  assert.equal(resetVmCircuit({ cfg, id: 'nope' }).status, 404)
})

test('local proxy node labels are present for admin and absent for tenant', async (t) => {
  const project = tmpDir(t)
  const dataDir = path.join(project, 'data')
  fs.mkdirSync(dataDir, { recursive: true })

  writeVm(project, {
    id: 'vm-ctrl',
    name: 'ctrl',
    status: 'stopped',
    proxy: { id: 'px-local', host: 'local', scheme: 'local' },
    claude: {},
  })
  writeVm(project, {
    id: 'vm-tokyo',
    name: 'tokyo',
    status: 'stopped',
    node_id: 'node-a',
    proxy: { id: 'px-local', host: 'local', scheme: 'local' },
    claude: {},
  })
  writeVm(project, {
    id: 'vm-tenant',
    name: 'tenant',
    status: 'stopped',
    node_id: 'node-a',
    owner_user_id: 'user-1',
    proxy: { id: 'px-local', host: 'local', scheme: 'local' },
    claude: {},
  })

  const vms = [
    { id: 'vm-ctrl' },
    { id: 'vm-tokyo', node_id: 'node-a' },
    { id: 'vm-tenant', node_id: 'node-a', owner_user_id: 'user-1' },
  ]
  const pool = await makePool(t, {
    dataDir,
    vmNodeOf: (vmId) => vms.find((vm) => vm.id === vmId)?.node_id || null,
  })
  pool.ensureLocal()
  // A generic px-local bind lands each slot on its own VPS's local row.
  assert.equal(pool.bind('px-local', 'vm-ctrl').proxy.id, 'px-local')
  assert.equal(pool.bind('px-local', 'vm-tokyo').proxy.id, 'px-local-node-a')
  assert.equal(pool.bind('px-local', 'vm-tenant').proxy.id, 'px-local-node-a')

  const nodes = [{ id: 'node-a', label: '东京-01' }]
  const adminSnap = pool.panelSnapshot({ role: 'admin', vms, nodes })
  const local = adminSnap.proxies.find((p) => p.id === 'px-local')
  assert.ok(local)
  assert.equal(local.node_id, null)
  assert.equal(local.node_name, null)
  assert.deepEqual(local.bound_vm_ids, ['vm-ctrl'])
  const tokyoRow = adminSnap.proxies.find((p) => p.id === 'px-local-node-a')
  assert.ok(tokyoRow)
  assert.equal(tokyoRow.node_id, 'node-a')
  assert.equal(tokyoRow.node_name, '东京-01')
  assert.deepEqual(tokyoRow.bound_vm_ids, ['vm-tokyo', 'vm-tenant'])

  const tenantSnap = pool.panelSnapshot({ role: 'user', ownerUserId: 'user-1', vms, nodes })
  assert.equal(
    tenantSnap.proxies.find((p) => p.id === 'px-local'),
    undefined,
  )
  const tenantLocal = tenantSnap.proxies.find((p) => p.id === 'px-local-node-a')
  assert.ok(tenantLocal)
  assert.equal(tenantLocal.node_name, undefined)
  assert.equal(tenantLocal.bound_nodes, undefined)
  assert.deepEqual(tenantLocal.bound_vm_ids, ['vm-tenant'])

  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const quota = fakeQuota()
  const listed = await buildVmList({
    cfg,
    accountQuota: quota,
    routingConfig: {},
    proxyPool: pool,
    clusterNodes: nodes,
    role: 'admin',
  })
  const tokyo = listed.data.items.find((item) => item.id === 'vm-tokyo')
  assert.equal(tokyo.node_name, '东京-01')
  assert.equal(tokyo.proxy.node_name, '东京-01')
  const ctrl = listed.data.items.find((item) => item.id === 'vm-ctrl')
  assert.equal(ctrl.node_name, undefined)
  assert.equal(ctrl.proxy.node_name, null)

  const tenantList = await buildVmList({
    cfg,
    accountQuota: quota,
    routingConfig: {},
    proxyPool: pool,
    clusterNodes: nodes,
    role: 'user',
    ownerUserId: 'user-1',
  })
  assert.equal(tenantList.data.items.length, 1)
  const tenantVm = tenantList.data.items[0]
  assert.equal(tenantVm.id, 'vm-tenant')
  assert.equal(tenantVm.node_name, undefined)
  assert.equal(tenantVm.proxy.node_name, undefined)

  const adminAlloc = publicAllocatedProxy(
    pool,
    { id: 'px-local', kind: 'local' },
    {
      nodeId: 'node-a',
      role: 'admin',
      nodes,
    },
  )
  assert.equal(adminAlloc.node_name, '东京-01')
  const tenantAlloc = publicAllocatedProxy(
    pool,
    { id: 'px-local', kind: 'local' },
    {
      nodeId: 'node-a',
      role: 'user',
      nodes,
    },
  )
  assert.equal(tenantAlloc.node_name, undefined)
  assert.equal(tenantAlloc.bound_vm_ids, undefined)
})

function countingQuota(accounts) {
  const calls = { snapshot: 0 }
  return {
    calls,
    quota: {
      config: { safety_ratio: 0.95 },
      // A real pool has one, and findRuntime only reaches findAccount when it does.
      runtimeRepo: { get: () => null },
      snapshot: () => {
        calls.snapshot++
        return { accounts, safety_ratio: 0.95 }
      },
    },
  }
}

// Each slot used to pull its own account snapshot twice (findAccount, then
// findRuntime calling findAccount again), so a list of N slots re-read the whole
// account table 2N+1 times and ran its per-account SQL just as often (#1043).
const window5h = { utilization: 0.12, status: 'allowed', reset: null }
const SNAPSHOT_ACCOUNTS = [
  { account_id: 'uuid-a', vm_id: 'vm-a', email: 'a@slot.test', unified: { '5h': window5h } },
  { account_id: 'vm-b', vm_id: 'vm-b', email: 'b@slot.test', unified: { '5h': window5h } },
  { account_id: 'uuid-c', vm_id: 'vm-c', email: 'c@slot.test', unified: { '5h': window5h } },
]

function snapshotProject(t) {
  const project = tmpDir(t)
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, { id: 'vm-a', status: 'stopped', claude: {}, account_uuid: 'uuid-a' })
  writeVm(project, { id: 'vm-b', status: 'stopped', claude: {} })
  writeVm(project, { id: 'vm-c', status: 'stopped', claude: {}, account_uuid: 'uuid-c' })
  return { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
}

test('a slot list reads one account snapshot and keeps the same match (#1043)', async (t) => {
  const cfg = snapshotProject(t)
  const { calls, quota } = countingQuota(SNAPSHOT_ACCOUNTS)
  const listed = await buildVmList({ cfg, accountQuota: quota, routingConfig: {} })
  assert.equal(listed.ok, true)
  assert.equal(calls.snapshot, 1, '三个槽位只读一份账户快照')
  // UUID-keyed and VM-keyed rows both still resolve to their own account.
  assert.deepEqual(
    listed.data.items.map((item) => [item.id, item.email]).sort((a, b) => a[0].localeCompare(b[0])),
    [
      ['vm-a', 'a@slot.test'],
      ['vm-b', 'b@slot.test'],
      ['vm-c', 'c@slot.test'],
    ],
  )
})

test('a dashboard reads one account snapshot for its slots and its account summary (#1043)', async (t) => {
  const cfg = snapshotProject(t)
  const { calls, quota } = countingQuota(SNAPSHOT_ACCOUNTS)
  const dash = await buildDashboard({
    cfg,
    accountQuota: quota,
    stickyRouter: { stats: () => ({ active_sessions: 0 }) },
    routingConfig: { quota: { safety_ratio: 0.95 } },
    stats: {},
    proxyPool: null,
  })
  assert.equal(dash.ok, true)
  assert.equal(calls.snapshot, 1, '槽位列表和账户汇总共用同一份快照')
  assert.deepEqual(
    dash.data.vms.map((item) => [item.id, item.email]).sort((a, b) => a[0].localeCompare(b[0])),
    [
      ['vm-a', 'a@slot.test'],
      ['vm-b', 'b@slot.test'],
      ['vm-c', 'c@slot.test'],
    ],
  )
})

test('a single slot detail reads one account snapshot (#1043)', async (t) => {
  const cfg = snapshotProject(t)
  const { calls, quota } = countingQuota(SNAPSHOT_ACCOUNTS)
  const detail = await buildVmDetail({ cfg, accountQuota: quota, id: 'vm-a' })
  assert.equal(detail.ok, true)
  assert.equal(detail.data.vm.email, 'a@slot.test')
  assert.equal(calls.snapshot, 1)
})

// ---------------------------------------------------------------------------
// POST /api/panel/proxies/:id/anthropic-probe, through the real panel handler
// ---------------------------------------------------------------------------

const FIXTURE_TLS = path.join(path.dirname(new URL(import.meta.url).pathname), '../../../..', 'test', 'fixtures', 'tls')

async function anthropicRouteSetup(t, { role = 'admin', pool: poolOptions = {} } = {}) {
  const root = tmpDir(t, 'kin-anthropic-route-')
  fs.mkdirSync(path.join(root, 'data'), { recursive: true })
  const cert = fs.readFileSync(path.join(FIXTURE_TLS, 'localhost-cert.pem'))
  const pool = await makePool(t, {
    dataDir: path.join(root, 'data'),
    anthropicProbe: { target: { host: 'localhost', port: 443 }, ca: cert },
    ...poolOptions,
  })
  const tlsServer = tls.createServer(
    { key: fs.readFileSync(path.join(FIXTURE_TLS, 'localhost-key.pem')), cert },
    (socket) => socket.end(),
  )
  const sockets = new Set()
  tlsServer.on('connection', (socket) => {
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
  })
  let accepted = 0
  let refuse = false
  const socks = net.createServer((socket) => {
    accepted += 1
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
    socket.on('error', () => {})
    let phase = 'greeting'
    let buf = Buffer.alloc(0)
    socket.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk])
      if (phase === 'greeting') {
        if (buf.length < 2 || buf.length < 2 + buf[1]) return
        buf = buf.subarray(2 + buf[1])
        socket.write(Buffer.from([5, 0]))
        phase = 'request'
      }
      if (phase === 'request') {
        if (buf.length < 5 || buf.length < 7 + buf[4]) return
        phase = 'bridged'
        if (refuse) {
          socket.write(Buffer.from([5, 5, 0, 1, 0, 0, 0, 0, 0, 0]))
          socket.end()
          return
        }
        const upstream = net.connect(tlsServer.address().port, '127.0.0.1')
        upstream.on('error', () => socket.destroy())
        // The reply goes out first: the client reads nothing as TLS until it has consumed it.
        upstream.once('connect', () => {
          socket.write(Buffer.from([5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
          socket.pipe(upstream)
          upstream.pipe(socket)
        })
      }
    })
  })
  t.after(async () => {
    for (const socket of sockets) socket.destroy()
    if (socks.listening) await new Promise((resolve) => socks.close(resolve))
    if (tlsServer.listening) await new Promise((resolve) => tlsServer.close(resolve))
  })
  tlsServer.listen({ host: '127.0.0.1', port: 0 })
  await once(tlsServer, 'listening')
  socks.listen({ host: '127.0.0.1', port: 0 })
  await once(socks, 'listening')

  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, vm: { id: null } },
    routingConfig: {},
    requireAuth(req) {
      if (role === 'master') req.apiKeyKind = 'master'
      else {
        req.panelRole = role
        req.panelUser = `u-${role}`
      }
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({}),
    proxyPool: pool,
  })
  const call = (method, pathname) =>
    handlePanel({ method, headers: {} }, {}, new URL(`http://localhost${pathname}`)).then(() => response)
  return {
    pool,
    call,
    socksPort: socks.address().port,
    accepted: () => accepted,
    refuse: (value) => {
      refuse = value
    },
  }
}

test('anthropic-probe route: admin gets the answer, the proxy row carries it, health is untouched', async (t) => {
  const { pool, call, socksPort, accepted } = await anthropicRouteSetup(t)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socksPort}`)
  const before = { ...pool.state.proxies[0] }

  const res = await call('POST', `/api/panel/proxies/${proxy.id}/anthropic-probe`)

  assert.equal(res.status, 200, JSON.stringify(res.body))
  assert.equal(res.body.ok, true)
  assert.equal(res.body.data.anthropic.ok, true, JSON.stringify(res.body.data.anthropic))
  assert.equal(res.body.data.anthropic.mode, 'proxy')
  assert.equal(typeof res.body.data.anthropic.latency_ms, 'number')
  assert.deepEqual(res.body.data.proxy.anthropic, res.body.data.anthropic)
  assert.equal(accepted(), 1)
  for (const key of ['status', 'latency_ms', 'last_error', 'consecutive_failures', 'last_probe_at']) {
    assert.equal(res.body.data.proxy[key], before[key] ?? res.body.data.proxy[key], key)
    assert.equal(pool.state.proxies[0][key], before[key], key)
  }
  // The list endpoint serves the same stored answer to the badge.
  const listed = await call('GET', '/api/panel/proxies')
  assert.equal(listed.body.data.proxies.find((p) => p.id === proxy.id).anthropic.ok, true)
})

test('anthropic-probe route: a failed check is still HTTP 200 with anthropic.ok=false', async (t) => {
  const { pool, call, socksPort, refuse } = await anthropicRouteSetup(t, { role: 'master' })
  refuse(true)
  const {
    items: [proxy],
  } = pool.importLines(`socks5h://127.0.0.1:${socksPort}`)

  const res = await call('POST', `/api/panel/proxies/${proxy.id}/anthropic-probe`)

  assert.equal(res.status, 200, JSON.stringify(res.body))
  assert.equal(res.body.data.anthropic.ok, false)
  assert.equal(res.body.data.anthropic.code, 'target_unreachable')
  assert.equal(res.body.data.proxy.status, pool.state.proxies[0].status)
  assert.equal(pool.state.proxies[0].consecutive_failures || 0, 0)
})

test('anthropic-probe route: IPv6 closed is 409 ipv6_disabled and dials nothing', async (t) => {
  const { pool, call, accepted } = await anthropicRouteSetup(t)
  const {
    items: [proxy],
  } = pool.importLines('socks5h://[::1]:9')

  const res = await call('POST', `/api/panel/proxies/${proxy.id}/anthropic-probe`)

  assert.equal(res.status, 409, JSON.stringify(res.body))
  assert.equal(res.body.ok, false)
  assert.equal(res.body.error.code, 'ipv6_disabled')
  assert.equal(accepted(), 0)
})

test('anthropic-probe route: an unknown id is 404 proxy_not_found', async (t) => {
  const { call } = await anthropicRouteSetup(t)

  const res = await call('POST', '/api/panel/proxies/px-missing/anthropic-probe')

  assert.equal(res.status, 404, JSON.stringify(res.body))
  assert.equal(res.body.error.code, 'proxy_not_found')
})

test('anthropic-probe route: user and super roles are refused before any connection', async (t) => {
  for (const role of ['user', 'super']) {
    const { pool, call, socksPort, accepted } = await anthropicRouteSetup(t, { role })
    const {
      items: [proxy],
    } = pool.importLines(`socks5h://127.0.0.1:${socksPort}`)

    const res = await call('POST', `/api/panel/proxies/${proxy.id}/anthropic-probe`)

    assert.equal(res.status, 403, `${role}: ${JSON.stringify(res.body)}`)
    assert.equal(accepted(), 0, role)
    assert.equal(pool.snapshot().proxies[0].anthropic, null, role)
  }
})

test('anthropic-probe route: a node local row is checked through its node exit and the panel list carries the answer', async (t) => {
  const seen = []
  let socksPort = 0
  const {
    pool,
    call,
    socksPort: port,
  } = await anthropicRouteSetup(t, {
    pool: {
      localExitUrl: (nodeId) => {
        seen.push(nodeId)
        return `socks5h://${encodeURIComponent(nodeId)}:pw@127.0.0.1:${socksPort}`
      },
    },
  })
  socksPort = port
  pool.ensureLocalForNode('node-a')

  const res = await call('POST', '/api/panel/proxies/px-local-node-a/anthropic-probe')
  // `call` hands back one shared response object; keep this answer before the next request overwrites it.
  const { status, anthropic } = { status: res.status, anthropic: structuredClone(res.body.data?.anthropic) }

  assert.equal(status, 200)
  assert.equal(anthropic.ok, true, JSON.stringify(anthropic))
  assert.equal(anthropic.mode, 'proxy')
  assert.deepEqual(seen, ['node-a'])
  // The list handler runs the row through the local-row annotation; the answer survives it.
  const listed = await call('GET', '/api/panel/proxies')
  const row = listed.body.data.proxies.find((p) => p.id === 'px-local-node-a')
  assert.equal(row.node_id, 'node-a')
  assert.deepEqual(row.anthropic, anthropic)
})

test('anthropic-probe route: a node row whose exit is down is still HTTP 200 with node_egress_unavailable', async (t) => {
  const { pool, call } = await anthropicRouteSetup(t, {
    pool: {
      localExitUrl: () => {
        throw Object.assign(new Error('front not started'), { code: 'node_egress_unavailable' })
      },
    },
  })
  pool.ensureLocalForNode('node-a')

  const res = await call('POST', '/api/panel/proxies/px-local-node-a/anthropic-probe')

  assert.equal(res.status, 200, JSON.stringify(res.body))
  assert.equal(res.body.data.anthropic.ok, false)
  assert.equal(res.body.data.anthropic.code, 'node_egress_unavailable')
  const listed = await call('GET', '/api/panel/proxies')
  assert.equal(
    listed.body.data.proxies.find((p) => p.id === 'px-local-node-a').anthropic.code,
    'node_egress_unavailable',
  )
})

// Runs last: by now every earlier test's `t.after` has closed its store. A pool built
// without that cleanup leaves its cloned database or schema behind, and a shared host
// collects one per test per run (#3828).
test('every test store opened by this file is dropped again (#3828)', async () => {
  assert.ok(openedStores.length > 0, 'no store was opened; makePool is no longer in use')
  const baseUrl = getTestPgUrl()
  const baseDatabase = decodeURIComponent(new URL(baseUrl).pathname.replace(/^\//, ''))
  const admin = new pg.Client({ connectionString: baseUrl })
  await admin.connect()
  const leaked = []
  try {
    for (const { schema, schemaUrl } of openedStores) {
      const database = decodeURIComponent(new URL(schemaUrl).pathname.replace(/^\//, ''))
      if (database !== baseDatabase) {
        const { rows } = await admin.query('SELECT 1 FROM pg_database WHERE datname = $1', [database])
        if (rows.length) leaked.push(`database ${database}`)
        continue
      }
      const { rows } = await admin.query('SELECT 1 FROM pg_namespace WHERE nspname = $1', [schema])
      if (rows.length) leaked.push(`schema ${schema}`)
    }
  } finally {
    await admin.end().catch(() => {})
  }
  assert.deepEqual(leaked, [], `test stores left behind: ${leaked.join(', ')}`)
})
