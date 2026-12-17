import '../../../../test/fixtures/kin-computer-test-env.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import { EventEmitter } from 'node:events'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { fileURLToPath } from 'node:url'
import { createIntegrationHandler } from '../../src/lib/admin/integration-routes.mjs'
import { IntegrationTokenStore } from '../../src/lib/admin/integration-tokens.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { ApiEndpointStore } from '../../src/lib/admin/api-endpoints.mjs'
import {
  AfoBackendModeStore,
  hasCragDebian13ErofsAssets,
  resolveDefaultAnthropicRuntime,
} from '../../src/lib/afo/backend-mode.mjs'
import { GeminiMockStore } from '../../src/lib/afo/gemini-mock.mjs'
import {
  AfoKeyMetaStore,
  assertAfoBuyerKeyResourcePins,
  resolveAfoBuyerResourceScope,
} from '../../src/lib/afo/key-meta.mjs'
import { ownerMatchesScope, PLATFORM_SCOPE } from '../../src/lib/admin/resource-owner.mjs'
import { parseSupplierTagInput, SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { ApiScheduler } from '../../src/lib/pool/api-scheduler.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { apiKernelHealth, ensureApiKernelToken } from '../../src/lib/transport/api-kernel-client.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { patchVmRecord } from '../../src/lib/vm/vm-registry.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

function memorySettings() {
  const map = new Map()
  return {
    get(key, fallback = null) {
      return map.has(key) ? structuredClone(map.get(key)) : fallback
    },
    set(key, value) {
      map.set(key, structuredClone(value))
      return value
    },
    has(key) {
      return map.has(key)
    },
    remove(key) {
      map.delete(key)
    },
  }
}

function seedCragDebian13ErofsAssets(projectRoot) {
  const osDir = path.join(projectRoot, 'share', 'os', 'crag-debian13')
  fs.mkdirSync(osDir, { recursive: true })
  for (const file of ['kin-kvm-debian-13.erofs', 'vmlinuz', 'initrd.img']) {
    fs.writeFileSync(path.join(osDir, file), `fixture-${file}`)
  }
}

function seedKernelTemplates(projectRoot) {
  seedEncryptedPackage(projectRoot)
  const template = path.join(projectRoot, 'share', 'wrap-cli')
  fs.mkdirSync(template, { recursive: true })
  for (const name of ['kin-kernel.bin', 'cli-node']) {
    fs.writeFileSync(path.join(template, name), 'fixture')
  }
}

function makeReq({ method = 'GET', urlPath = '/', headers = {}, body } = {}) {
  const chunks = body !== undefined ? [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))] : []
  const req = Readable.from(chunks)
  req.method = method
  req.url = urlPath
  req.headers = Object.fromEntries(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]))
  req.socket = { remoteAddress: '127.0.0.1' }
  return req
}

async function makeHarness({
  env = {},
  withErofs = true,
  kvmProbeResult = { ok: true, accel: 'kvm', error: null },
  proxies = [],
  callGeminiHost = null,
  startSlotResult = { ok: true, mode: 'mock' },
} = {}) {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-afo-runway-'))
  seedKernelTemplates(project)
  if (withErofs) seedCragDebian13ErofsAssets(project)

  const pg = await openTestDatabase({ global: true, prefix: 'kin_afo_runway' })
  const settings = memorySettings()
  const afoBackendModeStore = new AfoBackendModeStore({ settings, env })
  const supplierTagStore = new SupplierTagStore({ settings })
  const geminiMockStore = new GeminiMockStore({ settings })
  const tokenStore = new IntegrationTokenStore({ settings, hashSecret: 'afo-test-secret', env: {} })
  const { token } = tokenStore.createToken({
    name: 'afo-controller',
    scopes: ['overview:read', 'vms:read', 'vms:write', 'credentials:write', 'proxies:read', 'proxies:write'],
  })

  // The fixture proxies sit on TEST-NET (198.51.100.10), so a real lookup only waits out
  // geo_timeout_ms (8s) per call before failing. Fail the same way without leaving the machine.
  const offlineGeo = async () => ({ ok: false, error: 'offline' })
  const proxyPool = new ProxyPool({ db: pg.db, geoLookup: offlineGeo, geoV6Lookup: offlineGeo })
  proxyPool.stopScheduler()
  proxyPool.state = {
    config: { bind_limit: 5, ipv6_enabled: false },
    proxies: proxies.map((p) => ({
      enabled: true,
      status: 'ok',
      bind_limit: 5,
      bound_vm_ids: [],
      scheme: 'socks5',
      host: '198.51.100.10',
      port: 1080,
      url: 'socks5://198.51.100.10:1080',
      ...p,
    })),
  }
  await proxyPool.flush()

  const startCalls = []
  const geminiOwners = new Map()
  const geminiOwnersRepo = {
    getOwner: (id) => geminiOwners.get(id) ?? null,
    setOwner: (id, owner) => geminiOwners.set(id, owner),
    remove: (id) => geminiOwners.delete(id),
    listAll: () => [...geminiOwners.entries()].map(([env_id, owner_user_id]) => ({ env_id, owner_user_id })),
  }

  const panelUsers = {
    getById(id) {
      return id === 'local-u1' ? { id: 'local-u1', username: 'local', role: 'user', enabled: true } : null
    },
    getByUsername() {
      return null
    },
  }

  const captureJson = (res, status, payload) => {
    res.statusCode = status
    res.body = payload
    res.headersSent = true
    return true
  }

  const handlePanel = createPanelHandler({
    cfg: { paths: { project }, base_url: 'http://127.0.0.1:8787' },
    routingConfig: {},
    accountQuota: { snapshot: () => ({ accounts: [] }) },
    stickyRouter: { snapshot: () => ({}) },
    stats: { snapshot: () => ({}) },
    applyVmRpm: (id, value, opts) =>
      patchVmRecord(project, id, (rec) => ({
        policy: { ...(rec.policy || {}), maxRpm: value, rpmOverride: opts?.override === true },
      })),
    proxyPool,
    panelUsers,
    geminiOwnersRepo,
    afoBackendModeStore,
    supplierTagStore,
    geminiMockStore,
    integrationTokenStore: tokenStore,
    probeLocalKvm: async () => kvmProbeResult,
    startSlotReady: async (vm, _root, opts) => {
      startCalls.push({ vmId: vm.id, kernel: vm.kernel, runtime: vm.runtime?.type, opts })
      return startSlotResult
    },
    ...(callGeminiHost ? { callGeminiHost } : {}),
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      req.panelUserId = 'admin-1'
      return true
    },
    json: captureJson,
    readBody,
  })

  const handleIntegration = createIntegrationHandler({
    tokenStore,
    backendModeStore: afoBackendModeStore,
    handlePanel,
    json: captureJson,
    readBody,
  })

  async function callIntegration(method, urlPath, body, { bearer = token } = {}) {
    const req = makeReq({
      method,
      urlPath,
      headers: { authorization: `Bearer ${bearer}`, 'content-type': 'application/json' },
      body,
    })
    const res = {
      statusCode: 200,
      headers: {},
      headersSent: false,
      body: null,
      setHeader(k, v) {
        this.headers[k.toLowerCase()] = v
      },
    }
    await handleIntegration(req, res, new URL(`http://127.0.0.1${urlPath}`))
    return { status: res.statusCode, body: res.body }
  }

  async function callPanel(method, urlPath, body) {
    const req = makeReq({
      method,
      urlPath,
      headers: { 'content-type': 'application/json', origin: 'http://127.0.0.1:8787' },
      body,
    })
    const res = {
      statusCode: 200,
      headers: {},
      headersSent: false,
      body: null,
      setHeader(k, v) {
        this.headers[k.toLowerCase()] = v
      },
    }
    await handlePanel(req, res, new URL(`http://127.0.0.1${urlPath}`))
    return { status: res.statusCode, body: res.body }
  }

  return {
    project,
    settings,
    tokenStore,
    afoBackendModeStore,
    supplierTagStore,
    geminiMockStore,
    proxyPool,
    startCalls,
    callIntegration,
    callPanel,
    async cleanup() {
      await proxyPool.flush?.().catch(() => {})
      await pg.close().catch(() => {})
      fs.rmSync(project, { recursive: true, force: true })
    },
  }
}

test('AfoBackendModeStore defaults to standalone, respects env locks, and exposes mode on /me, /ping, /overview, and /afo/mode', async () => {
  const h = await makeHarness({ env: {} })
  try {
    const ping0 = await h.callIntegration('GET', '/api/integration/v1/ping')
    assert.equal(ping0.status, 200)
    assert.equal(ping0.body.data.backend_mode, 'standalone')
    assert.equal(ping0.body.data.afo_mode.enabled, false)
    assert.equal(ping0.body.data.afo_mode.gemini_mock, false)

    // Configure AFO mode via PATCH and PUT
    const patched = await h.callIntegration('PATCH', '/api/integration/v1/afo/mode', {
      mode: 'afo',
      panel_url: 'https://afo.vm2api.org/',
      gemini_mock: true,
    })
    assert.equal(patched.status, 200)
    assert.equal(patched.body.data.backend_mode, 'afo')
    assert.equal(patched.body.data.afo_mode.panel_url, 'https://afo.vm2api.org')
    assert.equal(patched.body.data.afo_mode.default_anthropic_kernel, 'crag-debian13')
    assert.equal(patched.body.data.afo_mode.default_anthropic_runtime, 'auto')
    assert.equal(patched.body.data.afo_mode.gemini_mock, true)

    const putted = await h.callIntegration('PUT', '/api/integration/v1/afo/mode', {
      default_anthropic_runtime: 'kvm',
    })
    assert.equal(putted.status, 200)
    assert.equal(putted.body.data.afo_mode.default_anthropic_runtime, 'kvm')

    // Exposed on /api/panel/me and /api/integration/v1/overview
    const me = await h.callPanel('GET', '/api/panel/me')
    assert.equal(me.status, 200)
    assert.equal(me.body.backend_mode, 'afo')
    assert.equal(me.body.data.afo_mode.panel_url, 'https://afo.vm2api.org')

    const overview = await h.callIntegration('GET', '/api/integration/v1/overview')
    assert.equal(overview.status, 200)
    assert.equal(overview.body.data.backend_mode, 'afo')
    assert.equal(overview.body.data.afo_mode.enabled, true)
  } finally {
    await h.cleanup()
  }

  // Env-locked field rejects conflicting mutation with 409
  const lockedStore = new AfoBackendModeStore({
    settings: memorySettings(),
    env: { VM2API_BACKEND_MODE: 'afo', VM2API_AFO_GEMINI_MOCK: '0' },
  })
  assert.equal(lockedStore.getConfig().mode, 'afo')
  assert.equal(lockedStore.getConfig().gemini_mock, false)
  assert.throws(() => lockedStore.updateConfig({ mode: 'standalone' }), { code: 'afo_mode_env_locked', status: 409 })
  assert.throws(() => lockedStore.updateConfig({ gemini_mock: true }), { code: 'afo_mode_env_locked', status: 409 })
})

test('resolveDefaultAnthropicRuntime selects kvm in auto mode using probeLocalKvm + EROFS assets WITHOUT requiring host qemu-system-x86_64', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auto-rt-'))
  try {
    // Missing EROFS assets -> docker even if KVM probe succeeds
    assert.equal(hasCragDebian13ErofsAssets(root, { env: {} }), false)
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        configuredRuntime: 'auto',
        probeKvm: async () => ({ ok: true, accel: 'kvm', error: null }),
        env: { PATH: '' },
      }),
      'docker',
    )

    // With EROFS assets + probeKvm ok + completely empty PATH (no qemu binary in control-plane container!) -> kvm
    seedCragDebian13ErofsAssets(root)
    assert.equal(hasCragDebian13ErofsAssets(root, { env: {} }), true)
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        configuredRuntime: 'auto',
        probeKvm: async () => ({ ok: true, accel: 'kvm', error: null }),
        env: { PATH: '' },
      }),
      'kvm',
    )

    // Remote node -> always docker for auto
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        nodeId: 'node-remote-1',
        configuredRuntime: 'auto',
        probeKvm: async () => ({ ok: true, accel: 'kvm', error: null }),
        env: { PATH: '' },
      }),
      'docker',
    )

    // Probe failure -> docker
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        configuredRuntime: 'auto',
        probeKvm: async () => ({ ok: false, accel: null, error: 'no /dev/kvm' }),
        env: { PATH: '' },
      }),
      'docker',
    )

    // Explicit overrides bypass auto probe
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        configuredRuntime: 'docker',
        probeKvm: async () => ({ ok: true, accel: 'kvm', error: null }),
      }),
      'docker',
    )
    assert.equal(
      await resolveDefaultAnthropicRuntime({
        projectRoot: root,
        configuredRuntime: 'kvm',
        probeKvm: async () => ({ ok: false, accel: null, error: 'ignored' }),
      }),
      'kvm',
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('parseSupplierTagInput normalizes canonical, shorthand, flat, clear, and rejects invalid inputs', () => {
  const nested = parseSupplierTagInput({
    supplier: { id: 'sup-1', name: 'Alpha', email: 'a@example.com', tier: 'gold' },
  })
  assert.equal(nested.present, true)
  assert.equal(nested.tag.supplier_id, 'sup-1')
  assert.equal(nested.tag.supplier_name, 'Alpha')
  assert.equal(nested.tag.supplier_email, 'a@example.com')
  assert.equal(nested.tag.supplier_tier, 'gold')

  const flat = parseSupplierTagInput({ supplier_id: 'sup-2', supplier_name: 'Beta', external_source: 'afo' })
  assert.equal(flat.tag.supplier_id, 'sup-2')
  assert.equal(flat.tag.external_source, 'afo')

  const cleared = parseSupplierTagInput({ supplier: null })
  assert.equal(cleared.present, true)
  assert.equal(cleared.clear, true)

  assert.throws(() => parseSupplierTagInput({ supplier: 'bad' }), { code: 'invalid_supplier_tag', status: 400 })
})

test('AFO integration VM lifecycle: crag-debian13 KVM default, CRAG seat bind, proxy fallback, supplier tags, filter, patch, and delete cleanup', async () => {
  const h = await makeHarness({
    env: {
      VM2API_BACKEND_MODE: 'afo',
      VM2API_AFO_PANEL_URL: 'https://afo.vm2api.org',
    },
    withErofs: true,
    kvmProbeResult: { ok: true, accel: 'kvm', error: null },
    proxies: [
      { id: 'px-plat-1', owner_user_id: null, host: '167.253.154.101', url: 'socks5://167.253.154.101:1080' },
      { id: 'px-sup-1', owner_user_id: 'sup-a' },
    ],
  })

  try {
    // 1. Create Anthropic VM with external supplier owner & no private proxy -> platform proxy fallback + crag-debian13 + kvm + bindSubscription
    const created = await h.callIntegration('POST', '/api/integration/v1/vms', {
      name: 'afo-pro-1',
      owner_user_id: 'sup-b',
      supplier: { id: 'sup-b', name: 'Supplier Beta', email: 'beta@afo.test', tier: 'pro' },
      rpm_limit: 30,
      note: 'managed by afo',
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const vm1 = created.body.data.vm
    assert.equal(vm1.kernel, 'crag-debian13')
    assert.equal(vm1.dataplane, 'crag')
    assert.equal(vm1.runtime_type, 'kvm')
    assert.equal(vm1.owner_user_id, 'sup-b')
    assert.equal(vm1.supplier_id, 'sup-b')
    assert.equal(vm1.supplier_name, 'Supplier Beta')
    assert.equal(vm1.supplier.supplier_email, 'beta@afo.test')
    assert.equal(created.body.data.allocated_proxy?.id, 'px-plat-1')
    assert.equal(h.startCalls.length, 1)
    assert.equal(h.startCalls[0].opts.bindSubscription, true)

    // 2. Create VM with explicit supplier-owned proxy -> passes owner check (no false 404)
    const created2 = await h.callIntegration('POST', '/api/integration/v1/vms', {
      name: 'afo-pro-2',
      owner_user_id: 'sup-a',
      proxy_id: 'px-sup-1',
      runtime_type: 'docker',
      start: false,
      supplier_id: 'sup-a',
      supplier_name: 'Supplier Alpha',
    })
    assert.equal(created2.status, 200, JSON.stringify(created2.body))
    const vm2 = created2.body.data.vm
    assert.equal(vm2.runtime_type, 'docker')
    assert.equal(created2.body.data.allocated_proxy?.id, 'px-sup-1')
    assert.equal(vm2.supplier_id, 'sup-a')

    // 3. List + ?supplier_id= filter + GET /suppliers
    const filtered = await h.callIntegration('GET', '/api/integration/v1/vms?supplier_id=sup-b&refresh=1')
    assert.equal(filtered.status, 200)
    assert.equal(filtered.body.data.items.length, 1)
    assert.equal(filtered.body.data.items[0].id, vm1.id)
    assert.equal(filtered.body.data.items[0].supplier_name, 'Supplier Beta')

    const catalog = await h.callIntegration('GET', '/api/integration/v1/suppliers')
    assert.equal(catalog.status, 200)
    assert.equal(catalog.body.data.total, 2)

    // 4. PATCH /vms/:id updates note, rpm_limit, external owner_user_id, and supplier
    const patched = await h.callIntegration('PATCH', `/api/integration/v1/vms/${vm2.id}`, {
      note: 'updated note',
      rpm_limit: 45,
      schedulable: false,
      owner_user_id: 'sup-c',
      supplier: { supplier_id: 'sup-c', supplier_name: 'Supplier Gamma' },
    })
    assert.equal(patched.status, 200, JSON.stringify(patched.body))
    assert.equal(patched.body.data.vm.owner_user_id, 'sup-c')
    assert.equal(patched.body.data.vm.supplier_id, 'sup-c')
    assert.equal(patched.body.data.vm.supplier_name, 'Supplier Gamma')
    assert.equal(patched.body.data.vm.max_rpm, 45)
    assert.equal(patched.body.data.vm.schedulable, false)

    // 5. PATCH /vms/:id/supplier clears tag
    const cleared = await h.callIntegration('PATCH', `/api/integration/v1/vms/${vm2.id}/supplier`, {
      supplier: null,
    })
    assert.equal(cleared.status, 200)
    assert.equal(cleared.body.data.supplier, null)
    assert.equal(cleared.body.data.supplier_id, null)

    // 6. DELETE /vms/:id removes supplier tag entry
    assert.ok(h.supplierTagStore.get('vm', vm1.id))
    const deleted = await h.callIntegration('DELETE', `/api/integration/v1/vms/${vm1.id}`)
    assert.equal(deleted.status, 200, JSON.stringify(deleted.body))
    assert.equal(h.supplierTagStore.get('vm', vm1.id), null)
  } finally {
    await h.cleanup()
  }
})

test('AFO create keeps crag-debian13 on CRAG when the start is refused, and a refusal never blocks the create', async () => {
  const refusals = [
    { code: 'license_required', error: 'CRAG license required' },
    { code: 'slot_limit_reached', error: 'CRAG slot limit reached' },
    { code: 'crag_subscription_unavailable', error: 'CRAG subscription unavailable' },
    { code: 'crag_subscription_authority_unavailable', error: 'CRAG authority unavailable' },
  ]
  for (const refusal of refusals) {
    const h = await makeHarness({
      env: { VM2API_BACKEND_MODE: 'afo' },
      proxies: [{ id: 'px-plat-1', owner_user_id: null }],
      startSlotResult: { ok: false, ...refusal },
    })
    try {
      // `dataplane: 'wrap'` is the free kernel; crag-debian13 must still land on CRAG.
      const created = await h.callIntegration('POST', '/api/integration/v1/vms', {
        name: 'afo-crag',
        dataplane: 'wrap',
      })
      assert.equal(created.status, 200, `${refusal.code}: ${JSON.stringify(created.body)}`)
      const vm = created.body.data.vm
      assert.equal(vm.kernel, 'crag-debian13', refusal.code)
      assert.equal(vm.dataplane, 'crag', refusal.code)
      assert.equal(created.body.data.start_error, refusal.error, refusal.code)
      const stored = JSON.parse(fs.readFileSync(path.join(h.project, 'vms', `${vm.id}.json`), 'utf8'))
      assert.equal(stored.dataplane, 'crag', refusal.code)
      assert.equal(stored.crag_kernel_version, 'v2', refusal.code)
      assert.equal(stored.status, 'stopped', refusal.code)
      assert.notEqual(stored.unschedulable?.reason, 'runtime_start_failed', refusal.code)
    } finally {
      await h.cleanup()
    }
  }

  // A refusal that is not about CRAG authorization is a real start failure: the slot is marked
  // failed, but it is still a CRAG slot and not a cli-node one.
  const h = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    proxies: [{ id: 'px-plat-1', owner_user_id: null }],
    startSlotResult: { ok: false, code: 'vm_runtime_failed', error: 'qemu exited' },
  })
  try {
    const created = await h.callIntegration('POST', '/api/integration/v1/vms', { name: 'afo-crag' })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const stored = JSON.parse(fs.readFileSync(path.join(h.project, 'vms', `${created.body.data.vm.id}.json`), 'utf8'))
    assert.equal(stored.dataplane, 'crag')
    assert.equal(stored.status, 'error')
    assert.equal(stored.unschedulable?.reason, 'runtime_start_failed')
  } finally {
    await h.cleanup()
  }
})

test('AFO create without KVM may fall back to docker but never to the free kernel, and an explicit kvm request fails closed', async () => {
  const noKvm = { ok: false, accel: null, error: 'no /dev/kvm' }
  // No runtime requested: auto resolves to docker. That is a runtime fallback, the kernel stays CRAG.
  const auto = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    withErofs: true,
    kvmProbeResult: noKvm,
    proxies: [{ id: 'px-plat-1', owner_user_id: null }],
  })
  try {
    const created = await auto.callIntegration('POST', '/api/integration/v1/vms', { name: 'afo-docker' })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    assert.equal(created.body.data.vm.runtime_type, 'docker')
    assert.equal(created.body.data.vm.kernel, 'crag-debian13')
    assert.equal(created.body.data.vm.dataplane, 'crag')
  } finally {
    await auto.cleanup()
  }

  // runtime_type kvm asked for explicitly: no silent docker, no half-created record.
  const explicit = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    withErofs: true,
    kvmProbeResult: noKvm,
    proxies: [{ id: 'px-plat-1', owner_user_id: null }],
  })
  try {
    const refused = await explicit.callIntegration('POST', '/api/integration/v1/vms', {
      name: 'afo-kvm',
      runtime_type: 'kvm',
    })
    assert.equal(refused.status, 409, JSON.stringify(refused.body))
    assert.equal(refused.body.error.code, 'kvm_unavailable')
    const listed = await explicit.callIntegration('GET', '/api/integration/v1/vms?refresh=1')
    assert.equal(listed.body.data.items.length, 0)
    assert.equal(explicit.startCalls.length, 0)
  } finally {
    await explicit.cleanup()
  }
})

test('integration credential/clear only works on slots created by the same token', async () => {
  const h = await makeHarness({ env: { VM2API_BACKEND_MODE: 'afo' }, proxies: [{ id: 'px-plat-1', owner_user_id: null }] })
  try {
    const created = await h.callIntegration('POST', '/api/integration/v1/vms', {
      name: 'afo-clear-1',
      owner_user_id: 'sup-a',
      runtime_type: 'docker',
      start: false,
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const vmId = created.body.data.vm.id
    const vmPath = path.join(h.project, 'vms', `${vmId}.json`)
    const ownerToken = h.tokenStore.listTokens().find((t) => t.name === 'afo-controller')
    assert.equal(JSON.parse(fs.readFileSync(vmPath, 'utf8')).integration_token_id, ownerToken.id)

    // A slot created from the panel carries no integration stamp.
    const panelVm = await h.callPanel('POST', '/api/panel/vms/create', {
      id: 'vm-panel-1',
      runtime_type: 'docker',
      start: false,
    })
    assert.equal(panelVm.status, 200, JSON.stringify(panelVm.body))
    const panelRec = JSON.parse(fs.readFileSync(path.join(h.project, 'vms', 'vm-panel-1.json'), 'utf8'))
    assert.equal(panelRec.integration_token_id, undefined)

    patchVmRecord(h.project, vmId, {
      email: 'seed@afo.test',
      account_uuid: 'acct-seed',
      claude: { access_token: 'sk-ant-oat01-FAKE', refresh_token: 'sk-ant-ort01-FAKE' },
    })
    const clearPath = `/api/integration/v1/vms/${vmId}/credential/clear`

    const other = h.tokenStore.createToken({ name: 'other-controller', scopes: ['vms:write', 'credentials:write'] })
    const notOwned = await h.callIntegration('POST', clearPath, {}, { bearer: other.token })
    assert.equal(notOwned.status, 403, JSON.stringify(notOwned.body))
    assert.equal(notOwned.body.error.code, 'vm_not_owned')

    const noScope = h.tokenStore.createToken({ name: 'vm-only', scopes: ['vms:read', 'vms:write'] })
    const denied = await h.callIntegration('POST', clearPath, {}, { bearer: noScope.token })
    assert.equal(denied.status, 403)
    assert.equal(denied.body.error.code, 'scope_denied')
    assert.equal(denied.body.error.required_scope, 'credentials:write')

    const panelSlot = await h.callIntegration('POST', '/api/integration/v1/vms/vm-panel-1/credential/clear', {})
    assert.equal(panelSlot.status, 403, JSON.stringify(panelSlot.body))
    assert.equal(panelSlot.body.error.code, 'vm_not_owned')

    const missing = await h.callIntegration('POST', '/api/integration/v1/vms/vm-nope/credential/clear', {})
    assert.equal(missing.status, 404)
    assert.equal(missing.body.error.code, 'vm_not_found')

    assert.equal(JSON.parse(fs.readFileSync(vmPath, 'utf8')).claude.access_token, 'sk-ant-oat01-FAKE')
    const cleared = await h.callIntegration('POST', clearPath, {})
    assert.equal(cleared.status, 200, JSON.stringify(cleared.body))
    assert.equal(cleared.body.ok, true)
    assert.equal(cleared.body.data.cleared.vm_id, vmId)
    const after = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.deepEqual(after.claude, {})
    assert.equal(after.email, null)
    assert.equal(after.schedulable, false)
    assert.equal(after.integration_token_id, ownerToken.id)
  } finally {
    await h.cleanup()
  }
})

test('standalone mode preserves native VM defaults and rejects unknown owner_user_id on PATCH /owner', async () => {
  const h = await makeHarness({
    env: {},
    withErofs: true,
    kvmProbeResult: { ok: true, accel: 'kvm', error: null },
    proxies: [{ id: 'px-plat-1', owner_user_id: null }],
  })
  try {
    const created = await h.callIntegration('POST', '/api/integration/v1/vms', {
      name: 'native-vm',
      start: true,
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const vm = created.body.data.vm
    assert.notEqual(vm.kernel, 'crag-debian13')
    assert.equal(vm.runtime_type, 'docker')
    assert.equal(h.startCalls[0].opts.bindSubscription, false)

    const badOwner = await h.callIntegration('PATCH', `/api/integration/v1/vms/${vm.id}/owner`, {
      owner_user_id: 'unknown-external-sup',
    })
    assert.equal(badOwner.status, 404)
  } finally {
    await h.cleanup()
  }
})

test('Gemini real mode fixes GET /:id 404, auto-allocates proxy, supports import, supplier tagging, and delete cleanup', async () => {
  const hostEnvs = new Map()
  let seq = 1
  const fakeCallHost = async (action, payload = {}) => {
    if (action === 'list') {
      return { environments: [...hostEnvs.values()] }
    }
    if (action === 'get') {
      const env = hostEnvs.get(payload.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return env
    }
    if (action === 'create') {
      const id = payload.id || `gem-real-${seq++}`
      const rec = {
        id,
        name: payload.name,
        proxy_id: payload.proxy_id,
        auth_method: payload.auth_method || 'oauth',
        auth_state: payload.oauth_account || payload.api_key ? 'authorized' : 'unverified',
        runtime_ready: Boolean(payload.oauth_account || payload.api_key),
        max_concurrency: payload.max_concurrency || 10,
        models: ['gemini-2.5-pro'],
        models_discovered: true,
        account: { state: 'ok', email: 'real@gmail.com', quotas: [], credits: [] },
        ...(payload.computer_profile ? { computer_profile: payload.computer_profile } : {}),
        ...(typeof payload.telemetry_enabled === 'boolean' ? { telemetry_enabled: payload.telemetry_enabled } : {}),
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      }
      hostEnvs.set(id, rec)
      return rec
    }
    if (action === 'fingerprint-reset') {
      const prev = hostEnvs.get(payload.id)
      if (!prev) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      const updated = { ...prev, computer_profile: payload.computer_profile, updated_at: new Date().toISOString() }
      hostEnvs.set(payload.id, updated)
      return updated
    }
    if (action === 'delete') {
      hostEnvs.delete(payload.id)
      return { deleted: true }
    }
    throw new Error(`unexpected host action: ${action}`)
  }

  const h = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    proxies: [{ id: 'px-plat-g1', owner_user_id: null, host: '167.253.154.102', url: 'socks5://167.253.154.102:1080' }],
    callGeminiHost: fakeCallHost,
  })
  try {
    // Omitted proxy_id auto-allocates platform proxy in AFO mode
    const created = await h.callIntegration('POST', '/api/integration/v1/gemini/environments', {
      name: 'real-gemini-1',
      owner_user_id: 'sup-g1',
      supplier: { supplier_id: 'sup-g1', supplier_name: 'Gemini Supplier' },
      oauth_account: '1//0g_real_refresh_token_sample_1234567890',
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const env = created.body.data
    assert.equal(env.proxy_id, 'px-plat-g1')
    assert.equal(env.supplier_id, 'sup-g1')
    assert.equal(env.schedule_level, 10, 'supplier-owned accounts start at the top scheduling level')
    assert.equal(env.mock, undefined)
    assert.ok(env.computer_profile, 'AFO real Gemini create must return computer_profile')
    assert.equal(env.computer_profile.platform, 'windows')
    assert.equal(env.computer_profile.fingerprint_rev, 1)
    assert.ok(env.computer_profile.device?.hostname)
    assert.ok(env.computer_profile.device?.machine_id)
    assert.ok(env.computer_profile.device?.hardware_uuid)
    assert.ok(env.computer_profile.device?.installation_id)
    assert.ok(env.computer_profile.egress?.geo?.timezone)

    // POST /:id/fingerprint/reset via integration API rotates fingerprint_rev & installation_id
    const origInstId = env.computer_profile.device.installation_id
    const resetRes = await h.callIntegration(
      'POST',
      `/api/integration/v1/gemini/environments/${env.id}/fingerprint/reset`,
      {},
    )
    assert.equal(resetRes.status, 200, JSON.stringify(resetRes.body))
    assert.equal(resetRes.body.data.computer_profile.fingerprint_rev, 2)
    assert.notEqual(resetRes.body.data.computer_profile.device.installation_id, origInstId)
    // GET /:id no longer 404s!
    const fetched = await h.callIntegration('GET', `/api/integration/v1/gemini/environments/${env.id}`)
    assert.equal(fetched.status, 200, JSON.stringify(fetched.body))
    assert.equal(fetched.body.data.id, env.id)
    assert.equal(fetched.body.data.supplier_name, 'Gemini Supplier')

    // PATCH /:id/supplier
    const retagged = await h.callIntegration('PATCH', `/api/integration/v1/gemini/environments/${env.id}/supplier`, {
      supplier_id: 'sup-g2',
      supplier_name: 'Renamed Supplier',
    })
    assert.equal(retagged.status, 200)
    assert.equal(retagged.body.data.supplier_id, 'sup-g2')
    assert.equal(retagged.body.data.environment.supplier_name, 'Renamed Supplier')

    // POST /:id/import replaces credentials and carries supplier tag forward
    const imported = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/import`, {
      oauth_account: '1//0g_updated_refresh_token_sample_99999999',
    })
    assert.equal(imported.status, 200, JSON.stringify(imported.body))
    const newId = imported.body.data.id
    assert.equal(imported.body.data.supplier_id, 'sup-g2')

    // DELETE cleans up supplier tag
    const deleted = await h.callIntegration('DELETE', `/api/integration/v1/gemini/environments/${newId}`)
    assert.equal(deleted.status, 200)
    assert.equal(h.supplierTagStore.get('gemini', newId), null)
  } finally {
    await h.cleanup()
  }
})

test('AFO /suppliers passes explicit {} payload to callGeminiHost("list") and includes real non-mock Gemini envs', async () => {
  const hostEnvs = new Map()
  const calls = []
  let seq = 1
  const strictCallHost = async (action, payload) => {
    calls.push({ action, hasPayload: payload !== undefined, payload })
    // Mirror hostRequest(): Buffer.byteLength(JSON.stringify(undefined)) throws ERR_INVALID_ARG_TYPE
    const body = JSON.stringify(payload)
    Buffer.byteLength(body)
    if (action === 'list') {
      return { environments: [...hostEnvs.values()] }
    }
    if (action === 'get') {
      const env = hostEnvs.get(payload.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return env
    }
    if (action === 'create') {
      const id = `gem-real-sup-${seq++}`
      const rec = {
        id,
        name: payload.name,
        proxy_id: payload.proxy_id,
        auth_method: payload.auth_method || 'oauth',
        auth_state: payload.oauth_account || payload.api_key ? 'authorized' : 'unverified',
        runtime_ready: Boolean(payload.oauth_account || payload.api_key),
        max_concurrency: payload.max_concurrency || 10,
        models: ['gemini-2.5-pro'],
        models_discovered: true,
        account: { state: 'ok', email: 'real-sup@gmail.com', quotas: [], credits: [] },
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      }
      hostEnvs.set(id, rec)
      return rec
    }
    throw new Error(`unexpected host action: ${action}`)
  }

  const h = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    proxies: [{ id: 'px-plat-g2', owner_user_id: null, host: '167.253.154.103', url: 'socks5://167.253.154.103:1080' }],
    callGeminiHost: strictCallHost,
  })
  try {
    assert.equal(h.afoBackendModeStore.getConfig().gemini_mock, false)

    const created = await h.callIntegration('POST', '/api/integration/v1/gemini/environments', {
      name: 'real-gemini-supplier-1',
      owner_user_id: 'sup-real-1',
      supplier: { supplier_id: 'sup-real-1', supplier_name: 'Real Gemini Supplier' },
      oauth_account: '1//0g_real_refresh_token_sample_sup_123456',
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    assert.ok(created.body.data.id)

    calls.length = 0

    const integrationCatalog = await h.callIntegration('GET', '/api/integration/v1/suppliers')
    assert.equal(integrationCatalog.status, 200)
    assert.equal(integrationCatalog.body.data.suppliers.length, 1)
    assert.equal(integrationCatalog.body.data.suppliers[0].supplier_id, 'sup-real-1')
    assert.equal(integrationCatalog.body.data.suppliers[0].supplier_name, 'Real Gemini Supplier')
    assert.equal(integrationCatalog.body.data.suppliers[0].gemini_count, 1)
    assert.equal(integrationCatalog.body.data.suppliers[0].gemini_env_count, 1)
    assert.equal(integrationCatalog.body.data.suppliers[0].total_count, 1)

    const panelCatalog = await h.callPanel('GET', '/api/panel/suppliers')
    assert.equal(panelCatalog.status, 200)
    assert.equal(panelCatalog.body.data.suppliers.length, 1)
    assert.equal(panelCatalog.body.data.suppliers[0].supplier_id, 'sup-real-1')
    assert.equal(panelCatalog.body.data.suppliers[0].supplier_name, 'Real Gemini Supplier')
    assert.equal(panelCatalog.body.data.suppliers[0].gemini_count, 1)
    assert.equal(panelCatalog.body.data.suppliers[0].gemini_env_count, 1)
    assert.equal(panelCatalog.body.data.suppliers[0].total_count, 1)

    const listCalls = calls.filter((c) => c.action === 'list')
    assert.equal(listCalls.length, 2)
    for (const call of listCalls) {
      assert.equal(call.hasPayload, true)
      assert.deepEqual(call.payload, {})
    }
  } finally {
    await h.cleanup()
  }
})

test('Experimental Gemini Mock Mode serves full lifecycle on integration & panel APIs without touching real host daemon', async () => {
  let hostCalled = false
  const h = await makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo', VM2API_AFO_GEMINI_MOCK: '1' },
    proxies: [{ id: 'px-plat-m1', owner_user_id: null, host: '167.253.154.104', url: 'socks5://167.253.154.104:1080' }],
    callGeminiHost: async () => {
      hostCalled = true
      throw new Error('real gemini host must not be called in mock mode')
    },
  })

  try {
    // 1. Create OAuth mock env with omitted proxy_id + supplier tag
    const created = await h.callIntegration('POST', '/api/integration/v1/gemini/environments', {
      name: 'mock-oauth-1',
      owner_user_id: 'sup-m1',
      supplier: { supplier_id: 'sup-m1', supplier_name: 'Mock Supplier One', supplier_tier: 'beta' },
      oauth_account: '1//0g_mock_refresh_token_1234567890abcdef',
    })
    assert.equal(created.status, 200, JSON.stringify(created.body))
    const env = created.body.data
    assert.equal(env.mock, true)
    assert.equal(env.experimental, true)
    assert.equal(env.auth_state, 'authorized')
    assert.equal(env.proxy_id, 'px-plat-m1')
    assert.equal(env.supplier_id, 'sup-m1')
    assert.ok(env.models.length >= 2)
    assert.ok(env.computer_profile, 'AFO mock Gemini create must return complete computer_profile')
    assert.equal(env.computer_profile.platform, 'windows')
    assert.equal(env.computer_profile.fingerprint_rev, 1)
    assert.ok(env.computer_profile.device?.hostname)
    assert.ok(env.computer_profile.device?.machine_id)
    assert.ok(env.computer_profile.device?.hardware_uuid)
    assert.ok(env.computer_profile.device?.installation_id)
    assert.ok(env.computer_profile.egress?.geo?.timezone)
    const mockOrigInstId = env.computer_profile.device.installation_id
    const mockOrigHwUuid = env.computer_profile.device.hardware_uuid
    // 2. Panel list & integration list + ?supplier_id= filter
    const panelList = await h.callPanel('GET', '/api/panel/gemini?supplier_id=sup-m1')
    assert.equal(panelList.status, 200)
    assert.equal(panelList.body.data.mock, true)
    assert.equal(panelList.body.data.experimental, true)
    assert.equal(panelList.body.data.environments.length, 1)

    const emptyFilter = await h.callIntegration('GET', '/api/integration/v1/gemini/environments?supplier_id=other')
    assert.equal(emptyFilter.status, 200)
    assert.equal(emptyFilter.body.data.environments.length, 0)

    // 3. GET /:id, PATCH /:id, PATCH /:id/supplier, PUT /:id/proxy
    const fetched = await h.callIntegration('GET', `/api/integration/v1/gemini/environments/${env.id}`)
    assert.equal(fetched.status, 200)
    assert.equal(fetched.body.data.mock, true)

    const patched = await h.callIntegration('PATCH', `/api/integration/v1/gemini/environments/${env.id}`, {
      name: 'mock-oauth-renamed',
      max_concurrency: 16,
      schedulable: false,
      telemetry_enabled: false,
      geo: {
        country: 'United States',
        iso3166: 'US',
        region: 'California',
        city: 'Los Angeles',
        timezone: 'America/Los_Angeles',
      },
    })
    assert.equal(patched.status, 200)
    assert.equal(patched.body.data.name, 'mock-oauth-renamed')
    assert.equal(patched.body.data.max_concurrency, 16)
    assert.equal(patched.body.data.schedulable, false)
    assert.equal(patched.body.data.telemetry_enabled, false)
    assert.equal(patched.body.data.effective_telemetry_enabled, false)
    assert.equal(patched.body.data.computer_profile.egress.geo.timezone, 'America/Los_Angeles')
    assert.equal(patched.body.data.computer_profile.device.installation_id, mockOrigInstId)
    const retagged = await h.callPanel('PATCH', `/api/panel/gemini/environments/${env.id}/supplier`, {
      supplier: { supplier_id: 'sup-m2', supplier_name: 'Mock Supplier Two' },
    })
    assert.equal(retagged.status, 200)
    assert.equal(retagged.body.data.supplier_id, 'sup-m2')

    const proxyPut = await h.callIntegration('PUT', `/api/integration/v1/gemini/environments/${env.id}/proxy`, {
      proxy_id: 'px-custom-2',
    })
    assert.equal(proxyPut.status, 200)
    assert.equal(proxyPut.body.data.proxy_id, 'px-custom-2')
    assert.equal(proxyPut.body.data.computer_profile.device.installation_id, mockOrigInstId)
    assert.equal(proxyPut.body.data.computer_profile.device.hardware_uuid, mockOrigHwUuid)

    const mockReset = await h.callIntegration(
      'POST',
      `/api/integration/v1/gemini/environments/${env.id}/fingerprint/reset`,
      {},
    )
    assert.equal(mockReset.status, 200)
    assert.equal(mockReset.body.data.computer_profile.fingerprint_rev, 2)
    assert.notEqual(mockReset.body.data.computer_profile.device.installation_id, mockOrigInstId)
    assert.notEqual(mockReset.body.data.computer_profile.device.hardware_uuid, mockOrigHwUuid)
    // 4. Import, authorization POST/PUT, models, refresh, schedulable, recover, proxy/probe, test-chat
    const imported = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/import`, {
      auth_method: 'api_key',
      api_key: 'AIzaSyMockKey1234567890abcdefghijk',
    })
    assert.equal(imported.status, 200)
    assert.equal(imported.body.data.auth_method, 'api_key')

    const authStart = await h.callIntegration(
      'POST',
      `/api/integration/v1/gemini/environments/${env.id}/authorization`,
      {},
    )
    assert.equal(authStart.status, 200)
    assert.ok(authStart.body.data.attempt_id)

    const authDone = await h.callIntegration('PUT', `/api/integration/v1/gemini/environments/${env.id}/authorization`, {
      attempt_id: authStart.body.data.attempt_id,
      code: '4/0mock-code',
    })
    assert.equal(authDone.status, 200)
    assert.equal(authDone.body.data.auth_state, 'authorized')

    const probed = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/proxy/probe`, {})
    assert.equal(probed.status, 200)
    assert.equal(probed.body.data.ok, true)

    const models = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/models`, {})
    assert.equal(models.status, 200)
    assert.ok(models.body.data.models.length > 0)

    const refreshed = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/refresh`, {})
    assert.equal(refreshed.status, 200)
    assert.equal(refreshed.body.data.account.state, 'ok')

    const sched = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/schedulable`, {
      schedulable: true,
    })
    assert.equal(sched.status, 200)
    assert.equal(sched.body.data.schedulable, true)

    const rec = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/recover`, {})
    assert.equal(rec.status, 200)
    assert.equal(rec.body.data.cleared, true)

    const chat = await h.callIntegration('POST', `/api/integration/v1/gemini/environments/${env.id}/test-chat`, {
      model: 'gemini-2.5-pro',
      prompt: 'ping',
    })
    assert.equal(chat.status, 200)
    const runId = chat.body.data.run_id
    const chatPoll = await h.callIntegration(
      'GET',
      `/api/integration/v1/gemini/environments/${env.id}/test-chat/${runId}`,
    )
    assert.equal(chatPoll.status, 200)
    assert.equal(chatPoll.body.data.state, 'completed')

    // 5. Suppliers catalog includes mock Gemini env
    const catalog = await h.callIntegration('GET', '/api/integration/v1/suppliers')
    assert.equal(catalog.status, 200)
    assert.equal(catalog.body.data.suppliers.length, 1)
    assert.equal(catalog.body.data.suppliers[0].supplier_id, 'sup-m2')
    assert.equal(catalog.body.data.suppliers[0].gemini_count, 1)

    // 6. DELETE removes mock env AND cleans up supplier tag
    const del = await h.callIntegration('DELETE', `/api/integration/v1/gemini/environments/${env.id}`)
    assert.equal(del.status, 200)
    assert.equal(del.body.data.deleted, true)
    assert.equal(h.supplierTagStore.get('gemini', env.id), null)
    assert.equal(hostCalled, false)
  } finally {
    await h.cleanup()
  }
})

test('AFO buyer keys, fail-closed multi-supplier scope, Gemini Mock public inference, and indexed usage split', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-afo-e2e-'))
  seedKernelTemplates(project)
  seedCragDebian13ErofsAssets(project)
  const pg = await openTestDatabase({ global: true, prefix: 'kin_afo_e2e' })
  const db = pg.db

  try {
    const afoBackendModeStore = new AfoBackendModeStore({
      db,
      env: { VM2API_BACKEND_MODE: 'afo', VM2API_AFO_GEMINI_MOCK: '1' },
    })
    const supplierTagStore = new SupplierTagStore({ db })
    const afoKeyMetaStore = new AfoKeyMetaStore({ db })
    const geminiMockStore = new GeminiMockStore({ db })
    const apiKeyStore = new ApiKeyStore({ db, hashSecret: 'afo-buyer-test-secret', writeBehindUsage: false })
    const requestLog = new RequestLogStore({ db, dataDir: path.join(project, 'data'), mode: 'normal' })
    const tokenStore = new IntegrationTokenStore({ db, hashSecret: 'afo-int-test-secret', env: {} })
    const { token } = tokenStore.createToken({
      name: 'afo-full',
      scopes: [
        'overview:read',
        'vms:read',
        'vms:write',
        'credentials:write',
        'proxies:read',
        'proxies:write',
        'endpoints:read',
        'endpoints:write',
        'keys:read',
        'keys:write',
      ],
    })

    // Seed 4 VMs: 2 AFO supplier VMs (sup-a, sup-b), 1 platform VM (cf-prod-1), 1 untagged other-instance tenant VM
    const vmsDir = path.join(project, 'vms')
    fs.mkdirSync(vmsDir, { recursive: true })
    const seedVm = (id, ownerUserId, origin) => {
      fs.writeFileSync(
        path.join(vmsDir, `${id}.json`),
        JSON.stringify({
          id,
          name: id,
          status: 'running',
          provider: 'anthropic',
          owner_user_id: ownerUserId,
          origin,
          schedulable: true,
        }),
      )
    }
    seedVm('vm-a', 'sup-a', 'user_created')
    seedVm('vm-b', 'sup-b', 'user_created')
    seedVm('cf-prod-1', null, 'platform')
    seedVm('other-inst-1', 'other-user-99', 'user_created')
    supplierTagStore.set('vm', 'vm-a', { supplier_id: 'sup-a', supplier_name: 'Supplier A', external_source: 'afo' })
    supplierTagStore.set('vm', 'vm-b', { supplier_id: 'sup-b', supplier_name: 'Supplier B', external_source: 'afo' })

    const geminiOwners = new Map()
    const geminiOwnersRepo = {
      getOwner: (id) => geminiOwners.get(id) ?? null,
      setOwner: (id, owner) => geminiOwners.set(id, owner),
      remove: (id) => geminiOwners.delete(id),
      ownerMap: () => new Map(geminiOwners),
      listAll: () => [...geminiOwners.entries()].map(([env_id, owner_user_id]) => ({ env_id, owner_user_id })),
    }
    const proxyPool = new ProxyPool({ db: pg.db })
    proxyPool.state = { config: { bind_limit: 5, ipv6_enabled: false }, proxies: [] }

    const captureJson = (res, status, payload) => {
      res.statusCode = status
      res.body = payload
      res.headersSent = true
      return true
    }

    const handlePanel = createPanelHandler({
      cfg: { paths: { project }, base_url: 'http://127.0.0.1:8787' },
      routingConfig: {},
      accountQuota: { snapshot: () => ({ accounts: [] }) },
      stickyRouter: { snapshot: () => ({}) },
      stats: { snapshot: () => ({}) },
      apiKeyStore,
      requestLog,
      proxyPool,
      panelUsers: { getById: () => null, getByUsername: () => null },
      geminiOwnersRepo,
      afoBackendModeStore,
      supplierTagStore,
      afoKeyMetaStore,
      geminiMockStore,
      integrationTokenStore: tokenStore,
      requireAuth(req) {
        req.panelUser = 'admin'
        req.panelRole = 'admin'
        req.panelUserId = 'admin-1'
        return true
      },
      json: captureJson,
      readBody,
    })
    const handleIntegration = createIntegrationHandler({
      tokenStore,
      apiKeyStore,
      backendModeStore: afoBackendModeStore,
      handlePanel,
      json: captureJson,
      readBody,
    })

    const callInt = async (method, urlPath, body) => {
      const req = makeReq({
        method,
        urlPath,
        headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
        body,
      })
      const res = {
        statusCode: 200,
        headers: {},
        headersSent: false,
        body: null,
        setHeader(k, v) {
          this.headers[k.toLowerCase()] = v
        },
      }
      await handleIntegration(req, res, new URL(`http://127.0.0.1${urlPath}`))
      return { status: res.statusCode, body: res.body }
    }

    // 1. Standalone guard: buyer key creation must fail with 403 when backend_mode is standalone
    const standaloneInt = createIntegrationHandler({
      tokenStore,
      backendModeStore: new AfoBackendModeStore({ db, env: { VM2API_BACKEND_MODE: 'standalone' } }),
      handlePanel,
      json: captureJson,
      readBody,
    })
    {
      const req = makeReq({
        method: 'POST',
        urlPath: '/api/integration/v1/api-keys',
        headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
        body: { name: 'bad-standalone-buyer', afo_key_role: 'buyer', afo_user_id: 'buyer-1', group_type: 'all' },
      })
      const res = { statusCode: 200, headers: {}, setHeader() {}, body: null }
      await standaloneInt(req, res, new URL('http://127.0.0.1/api/integration/v1/api-keys'))
      assert.equal(res.statusCode, 403)
      assert.equal(res.body.error.code, 'afo_mode_required')
    }

    // 2. Buyer key pinning a platform VM (cf-prod-1) or untagged tenant VM (other-inst-1) MUST be rejected with 403
    const badPlatPin = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'bad-plat-pin',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-1',
      group_type: 'anthropic',
      allowed_vms: ['cf-prod-1'],
    })
    assert.equal(badPlatPin.status, 403, JSON.stringify(badPlatPin.body))
    assert.equal(badPlatPin.body.error.code, 'scope_owner_mismatch')

    const badOtherPin = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'bad-other-pin',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-1',
      group_type: 'anthropic',
      allowed_vms: ['other-inst-1'],
    })
    assert.equal(badOtherPin.status, 403, JSON.stringify(badOtherPin.body))

    // 3. Create valid buyer key (dynamic AFO supplier pool) + Supplier A self-test key
    const buyerCreate = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'buyer-1-main',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-1',
      format: 'all',
      group_type: 'all',
      category: 'all',
      quota_usd: 25,
    })
    assert.equal(buyerCreate.status, 201, JSON.stringify(buyerCreate.body))
    const buyerKey = buyerCreate.body.data
    assert.equal(buyerKey.afo_key_role, 'buyer')
    assert.equal(buyerKey.afo_user_id, 'buyer-1')
    assert.equal(buyerKey.exclude_from_consumption, false)
    assert.equal(buyerKey.owner_id, 'afo-buyer:buyer-1')
    assert.equal(buyerKey.permission_tier, 'tenant')
    assert.equal(buyerKey.quota_usd, 25)

    const supSelfCreate = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'sup-a-selftest',
      afo_key_role: 'supplier_self',
      afo_user_id: 'sup-a',
      permission_tier: 'tenant',
      owner_id: 'sup-a',
      group_type: 'all',
      category: 'all',
    })
    assert.equal(supSelfCreate.status, 201, JSON.stringify(supSelfCreate.body))
    const supSelfKey = supSelfCreate.body.data
    assert.equal(supSelfKey.afo_key_role, 'supplier_self')
    assert.equal(supSelfKey.exclude_from_consumption, true)

    // 4. Verify live buyer scope resolution strictly includes vm-a & vm-b and excludes cf-prod-1 & other-inst-1
    const buyerRec = apiKeyStore.getById(buyerKey.id)
    const vmsList = [
      { id: 'vm-a', owner_user_id: 'sup-a', provider: 'anthropic' },
      { id: 'vm-b', owner_user_id: 'sup-b', provider: 'anthropic' },
      { id: 'cf-prod-1', owner_user_id: null, provider: 'anthropic' },
      { id: 'other-inst-1', owner_user_id: 'other-user-99', provider: 'anthropic' },
    ]
    const resolvedScope = resolveAfoBuyerResourceScope({
      keyRecord: buyerRec,
      keyMeta: afoKeyMetaStore.get(buyerKey.id),
      backendModeStore: afoBackendModeStore,
      supplierTagStore,
      vms: vmsList,
    })
    assert.deepEqual(resolvedScope.allowedVms.sort(), ['vm-a', 'vm-b'])
    assert.deepEqual(resolvedScope.allowedNodeKeys.sort(), ['claude_vm:vm-a', 'claude_vm:vm-b'])
    assert.deepEqual(resolvedScope.vmOwnerScope, { type: 'any' })

    // Fail-closed when zero AFO supplier VMs exist
    const emptyScope = resolveAfoBuyerResourceScope({
      keyRecord: buyerRec,
      keyMeta: afoKeyMetaStore.get(buyerKey.id),
      backendModeStore: afoBackendModeStore,
      supplierTagStore,
      vms: [{ id: 'cf-prod-1', owner_user_id: null, provider: 'anthropic' }],
    })
    assert.deepEqual(emptyScope.allowedVms, [])
    assert.deepEqual(emptyScope.allowedNodeKeys, ['__no_eligible_node__'])
    assert.deepEqual(emptyScope.vmOwnerScope, { type: 'none' })

    // 5. Create 2 Mock Gemini envs (Supplier A + Supplier B) and verify Gemini Mock public inference (JSON + SSE)
    const gA = await callInt('POST', '/api/integration/v1/gemini/environments', {
      name: 'gem-sup-a',
      owner_user_id: 'sup-a',
      supplier: { supplier_id: 'sup-a', supplier_name: 'Supplier A' },
      oauth_account: '1//0g_sup_a_refresh_token_1234567890abcd',
    })
    const gB = await callInt('POST', '/api/integration/v1/gemini/environments', {
      name: 'gem-sup-b',
      owner_user_id: 'sup-b',
      supplier: { supplier_id: 'sup-b', supplier_name: 'Supplier B' },
      oauth_account: '1//0g_sup_b_refresh_token_1234567890abcd',
    })
    assert.equal(gA.status, 200)
    assert.equal(gB.status, 200)
    const gAId = gA.body.data.id
    const gBId = gB.body.data.id

    const handleGeminiPublic = createGeminiPublicHandler({
      json: captureJson,
      readBody,
      scheduler: { catalog: async () => ({ models: [], accounts: [] }) },
      requestLog,
      groupsRepo: { rateMultiplier: () => 1 },
      apiKeyStore,
      geminiOwnersRepo,
      afoBackendModeStore,
      supplierTagStore,
      afoKeyMetaStore,
      geminiMockStore,
    })

    const callPublicGemini = async (method, urlPath, keyRec, body) => {
      const req = makeReq({ method, urlPath, headers: { 'content-type': 'application/json' }, body })
      req.apiKeyKind = 'managed'
      req.apiKeyRecord = keyRec
      let sseChunks = ''
      const res = {
        statusCode: 200,
        headers: {},
        headersSent: false,
        body: null,
        setHeader(k, v) {
          this.headers[k.toLowerCase()] = v
        },
        writeHead(status, hdrs) {
          this.statusCode = status
          this.headersSent = true
          for (const [k, v] of Object.entries(hdrs || {})) this.headers[k.toLowerCase()] = v
        },
        write(chunk) {
          sseChunks += String(chunk)
        },
        end() {},
      }
      await handleGeminiPublic(req, res)
      return { status: res.statusCode, headers: res.headers, body: res.body, sse: sseChunks }
    }

    // Buyer calls twice: round-robins across BOTH Supplier A and Supplier B mock Gemini envs (JSON + SSE)
    const r1 = await callPublicGemini('POST', '/v1beta/models/gemini-2.5-pro:generateContent', buyerRec, {
      contents: [{ role: 'user', parts: [{ text: 'Hello from real buyer 1' }] }],
    })
    assert.equal(r1.status, 200, JSON.stringify(r1.body))
    assert.equal(r1.headers['x-vm2api-gemini-mock'], 'true')
    assert.ok(r1.body.candidates[0].content.parts[0].text.includes('Hello from real buyer 1'))

    const r2 = await callPublicGemini('POST', '/v1beta/models/gemini-2.5-pro:streamGenerateContent', buyerRec, {
      contents: [{ role: 'user', parts: [{ text: 'Stream test buyer 2' }] }],
    })
    assert.equal(r2.status, 200)
    assert.ok(r2.sse.includes('Stream test buyer 2'))
    assert.deepEqual([r1.headers['x-vm2api-slot'], r2.headers['x-vm2api-slot']].sort(), [gAId, gBId].sort())

    // Supplier A self-test key can ONLY hit Supplier A's env gAId (never gBId!)
    const supSelfRec = apiKeyStore.getById(supSelfKey.id)
    for (let i = 0; i < 3; i += 1) {
      const rs = await callPublicGemini('POST', '/v1/chat/completions', supSelfRec, {
        model: 'gemini-2.5-pro',
        messages: [{ role: 'user', content: `Supplier A self test #${i}` }],
      })
      assert.equal(rs.status, 200, JSON.stringify(rs.body))
      assert.equal(rs.headers['x-vm2api-slot'], gAId)
    }

    // 6. Verify GET /api/integration/v1/afo/usage accurately separates billable (buyer) vs self_use (supplier)
    const usageAll = await callInt('GET', '/api/integration/v1/afo/usage?hours=24&include_logs=1')
    assert.equal(usageAll.status, 200, JSON.stringify(usageAll.body))
    const u = usageAll.body.data
    assert.equal(u.summary.billable.requests, 2)
    assert.equal(u.summary.self_use.requests, 3)
    assert.equal(u.summary.total.requests, 5)
    assert.ok(u.summary.billable.cost_usd > 0)
    assert.ok(u.summary.self_use.cost_usd > 0)
    assert.equal(u.recent_logs.length, 5)
    assert.equal(u.recent_logs.filter((l) => l.is_self_use).length, 3)
    assert.equal(u.recent_logs.filter((l) => !l.is_self_use).length, 2)
    assert.ok(u.recent_logs.every((l) => l.supplier_id === 'sup-a' || l.supplier_id === 'sup-b'))
    const rawUsageOwners = db.prepare('SELECT vm_owner_user_id FROM usage_logs').all()
    assert.equal(rawUsageOwners.length, 5)
    assert.ok(rawUsageOwners.every((r) => r.vm_owner_user_id === 'sup-a' || r.vm_owner_user_id === 'sup-b'))

    // Filter by afo_user_id=buyer-1 on both /api-keys and /afo/usage
    const buyerKeysList = await callInt('GET', '/api/integration/v1/api-keys?afo_user_id=buyer-1&refresh=1')
    assert.equal(buyerKeysList.status, 200)
    assert.equal(buyerKeysList.body.data.items.length, 1)
    assert.equal(buyerKeysList.body.data.items[0].id, buyerKey.id)
    assert.equal(buyerKeysList.body.data.items[0].requests, 2)
    assert.equal(buyerKeysList.body.data.items[0].quota_usd, 25)

    const buyerUsage = await callInt('GET', '/api/integration/v1/afo/usage?hours=24&afo_user_id=buyer-1&include_logs=1')
    assert.equal(buyerUsage.status, 200)
    assert.equal(buyerUsage.body.data.summary.billable.requests, 2)
    assert.equal(buyerUsage.body.data.summary.self_use.requests, 0)

    // 6b. Supplier-scoped usage MUST NOT leak foreign suppliers' or buyers' keys in by_key
    const supAUsage = await callInt('GET', '/api/integration/v1/afo/usage?hours=24&owner_user_id=sup-a&include_logs=1')
    assert.equal(supAUsage.status, 200)
    assert.equal(supAUsage.body.data.summary.billable.requests, 1)
    assert.equal(supAUsage.body.data.summary.self_use.requests, 3)
    assert.deepEqual(
      supAUsage.body.data.by_key.map((k) => k.api_key_id),
      [supSelfKey.id],
      'owner_user_id=sup-a must never leak buyer-1 or sup-b keys in by_key',
    )

    // 6c. Combined owner_user_id + api_key_id intersects strictly (buyer traffic on sup-a ONLY)
    const combinedUsage = await callInt(
      'GET',
      `/api/integration/v1/afo/usage?hours=24&owner_user_id=sup-a&api_key_id=${buyerKey.id}&include_logs=1`,
    )
    assert.equal(combinedUsage.status, 200)
    assert.equal(combinedUsage.body.data.summary.billable.requests, 1)
    assert.equal(combinedUsage.body.data.summary.self_use.requests, 0)
    assert.equal(combinedUsage.body.data.recent_logs.length, 1)
    assert.equal(combinedUsage.body.data.recent_logs[0].vm_id, gAId)
    assert.equal(combinedUsage.body.data.recent_logs[0].api_key_id, buyerKey.id)

    // 6d. Buyer scope enforces category/group_type and explicit empty geminiEnvs, and blocks pool pins + PATCH escalation
    const anthOnlyScope = resolveAfoBuyerResourceScope({
      keyRecord: { ...buyerRec, group_type: 'anthropic', category: 'oauth' },
      keyMeta: afoKeyMetaStore.get(buyerKey.id),
      backendModeStore: afoBackendModeStore,
      supplierTagStore,
      vms: vmsList,
      geminiEnvs: geminiMockStore.list(),
    })
    assert.deepEqual(anthOnlyScope.allowedGeminiEnvs, [])
    const explicitEmptyGemScope = resolveAfoBuyerResourceScope({
      keyRecord: buyerRec,
      keyMeta: afoKeyMetaStore.get(buyerKey.id),
      backendModeStore: afoBackendModeStore,
      supplierTagStore,
      vms: vmsList,
      geminiEnvs: [],
    })
    assert.deepEqual(explicitEmptyGemScope.allowedGeminiEnvs, [])

    const poolPinAttempt = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'buyer-bad-pool-pin',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-1',
      vm_pool_id: 'pool_prod_forbidden',
    })
    assert.equal(poolPinAttempt.status, 403)

    const patchEscalate = await callInt('PATCH', `/api/integration/v1/api-keys/${buyerKey.id}`, {
      permission_tier: 'platform',
      owner_id: '',
    })
    assert.ok(patchEscalate.status === 200 || patchEscalate.status === 400 || patchEscalate.status === 403)
    const afterPatchRec = apiKeyStore.getById(buyerKey.id)
    assert.equal(afterPatchRec.permission_tier, 'tenant')
    assert.equal(afterPatchRec.owner_id, 'afo-buyer:buyer-1')

    // 6e. Gemini Mock enforces RPM (429) and USD quota exhaustion (402) via acquire/release
    const rpmBuyerRes = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'buyer-rpm-1',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-rpm',
      rpm: 1,
      quota_usd: 10,
    })
    assert.equal(rpmBuyerRes.status, 201)
    const rpmRec = apiKeyStore.getById(rpmBuyerRes.body.data.id)
    const rpmOk = await callPublicGemini('POST', '/v1beta/models/gemini-2.5-pro:generateContent', rpmRec, {
      contents: [{ role: 'user', parts: [{ text: 'rpm 1 ok' }] }],
    })
    assert.equal(rpmOk.status, 200)
    const rpmBlocked = await callPublicGemini('POST', '/v1beta/models/gemini-2.5-pro:generateContent', rpmRec, {
      contents: [{ role: 'user', parts: [{ text: 'rpm 2 blocked' }] }],
    })
    assert.equal(rpmBlocked.status, 429)

    const tinyQuotaRes = await callInt('POST', '/api/integration/v1/api-keys', {
      name: 'buyer-tiny-quota',
      afo_key_role: 'buyer',
      afo_user_id: 'buyer-tiny',
      quota_usd: 0.00001,
    })
    assert.equal(tinyQuotaRes.status, 201)
    const tinyRec = apiKeyStore.getById(tinyQuotaRes.body.data.id)
    const q1 = await callPublicGemini('POST', '/v1beta/models/gemini-2.5-pro:generateContent', tinyRec, {
      contents: [{ role: 'user', parts: [{ text: 'tiny quota 1' }] }],
    })
    assert.equal(q1.status, 200)
    const q2 = await callPublicGemini(
      'POST',
      '/v1beta/models/gemini-2.5-pro:generateContent',
      apiKeyStore.getById(tinyRec.id),
      { contents: [{ role: 'user', parts: [{ text: 'tiny quota 2' }] }] },
    )
    assert.equal(q2.status, 402)

    // 7. DELETE archives afo_key_meta: active get() returns null, yet historical billable/self_use stays accurate!
    const delSupKey = await callInt('DELETE', `/api/integration/v1/api-keys/${supSelfKey.id}`)
    assert.equal(delSupKey.status, 200)
    assert.equal(afoKeyMetaStore.get(supSelfKey.id), null)

    const delKey = await callInt('DELETE', `/api/integration/v1/api-keys/${buyerKey.id}`)
    assert.equal(delKey.status, 200)
    assert.equal(afoKeyMetaStore.get(buyerKey.id), null)

    // Past self-test traffic MUST STILL be self_use=3 (never retroactively flipped to billable!)
    const usageAfterDelete = await callInt(
      'GET',
      '/api/integration/v1/afo/usage?hours=24&owner_user_id=sup-a&include_logs=1',
    )
    assert.equal(usageAfterDelete.status, 200)
    assert.equal(usageAfterDelete.body.data.summary.self_use.requests, 3)
    const buyerUsageAfterDelete = await callInt(
      'GET',
      '/api/integration/v1/afo/usage?hours=24&afo_user_id=buyer-1&include_logs=1',
    )
    assert.equal(buyerUsageAfterDelete.status, 200)
    assert.equal(buyerUsageAfterDelete.body.data.summary.billable.requests, 2)
  } finally {
    await pg.close().catch(() => {})
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('AFO integration overview light=1 skips heavy usage_logs scans and projects proxy_pool online/bound_vms', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-afo-overview-light-'))
  const pg = await openTestDatabase({ global: true, prefix: 'kin_afo_ov_light' })
  seedKernelTemplates(project)
  const settings = memorySettings()
  const afoBackendModeStore = new AfoBackendModeStore({ settings, env: { VM2API_BACKEND_MODE: 'afo' } })
  const supplierTagStore = new SupplierTagStore({ settings })
  const tokenStore = new IntegrationTokenStore({ settings, hashSecret: 'ov-light-secret', env: {} })
  const { token } = tokenStore.createToken({ name: 'afo', scopes: ['overview:read', 'vms:read', 'proxies:read'] })

  fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(project, 'vms', 'vm-light-1.json'),
    JSON.stringify({ id: 'vm-light-1', name: 'light-1', platform: 'anthropic', status: 'running', schedulable: true }),
  )

  const proxyPool = new ProxyPool({ db: pg.db })
  proxyPool.state = {
    config: { bind_limit: 5, ipv6_enabled: false },
    proxies: [
      {
        id: 'px-1',
        enabled: true,
        status: 'ok',
        bind_limit: 5,
        bound_vm_ids: ['vm-light-1'],
        scheme: 'socks5',
        host: '198.51.100.1',
        port: 1080,
      },
      {
        id: 'px-2',
        enabled: true,
        status: 'dead',
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.2',
        port: 1080,
      },
    ],
  }

  let totalsCalls = 0
  let billingCalls = 0
  let windowCalls = 0
  const spyRequestLog = {
    totals() {
      totalsCalls += 1
      return { requests: 999 }
    },
    async totalsAsync() {
      totalsCalls += 1
      return { requests: 999 }
    },
    billingStats() {
      billingCalls += 1
      return { today: { requests: 1, total_cost: 0.1 }, total: { requests: 1, total_cost: 0.1 }, accounts: [] }
    },
    async billingStatsAsync() {
      billingCalls += 1
      return { today: { requests: 1, total_cost: 0.1 }, total: { requests: 1, total_cost: 0.1 }, accounts: [] }
    },
    windowStats() {
      windowCalls += 1
      return { requests: 1 }
    },
    async windowStatsAsync() {
      windowCalls += 1
      return { requests: 1 }
    },
  }

  const captureJson = (res, status, payload) => {
    res.statusCode = status
    res.body = payload
    res.headersSent = true
    return true
  }

  const handlePanel = createPanelHandler({
    cfg: { paths: { project }, base_url: 'http://127.0.0.1:8787' },
    routingConfig: {},
    accountQuota: { snapshot: () => ({ accounts: [{ vm_id: 'vm-light-1', requests: 7 }] }) },
    stickyRouter: { stats: () => ({ active_sessions: 1 }) },
    stats: { requests: 7, inflight: 0 },
    requestLog: spyRequestLog,
    proxyPool,
    afoBackendModeStore,
    supplierTagStore,
    integrationTokenStore: tokenStore,
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      return true
    },
    json: captureJson,
    readBody,
  })
  const handleIntegration = createIntegrationHandler({
    tokenStore,
    backendModeStore: afoBackendModeStore,
    handlePanel,
    json: captureJson,
    readBody,
  })

  try {
    const callInt = async (urlPath) => {
      const req = makeReq({ method: 'GET', urlPath, headers: { authorization: `Bearer ${token}` } })
      const res = { statusCode: 200, headers: {}, headersSent: false, body: null, setHeader() {} }
      await handleIntegration(req, res, new URL(`http://127.0.0.1${urlPath}`))
      return { status: res.statusCode, body: res.body }
    }

    // 1. light=1 MUST skip totals(), billingStats(), and windowStats() while returning real VM & proxy counts
    const lightRes = await callInt('/api/integration/v1/overview?light=1&refresh=1')
    assert.equal(lightRes.status, 200, JSON.stringify(lightRes.body))
    assert.equal(totalsCalls, 0, 'light=1 overview must not scan usage_logs totals()')
    assert.equal(billingCalls, 0, 'light=1 overview must not scan usage_logs billingStats()')
    assert.equal(windowCalls, 0, 'light=1 overview must not scan usage_logs windowStats()')
    assert.equal(lightRes.body.data.summary.vm_count, 1)
    assert.equal(lightRes.body.data.summary.account_count, 1)
    assert.equal(lightRes.body.data.vms.length, 1)
    assert.equal(lightRes.body.data.proxy_pool.total, 2)
    assert.equal(lightRes.body.data.proxy_pool.online, 1)
    assert.equal(lightRes.body.data.proxy_pool.offline, 1)
    assert.equal(lightRes.body.data.proxy_pool.bound_vms, 1)

    // 2. Standard /overview (non-light) MUST STILL skip unused db_totals scan
    const stdRes = await callInt('/api/integration/v1/overview?refresh=1')
    assert.equal(stdRes.status, 200, JSON.stringify(stdRes.body))
    assert.equal(totalsCalls, 0, '/api/integration/v1/overview must never scan unused db_totals')
    assert.equal(billingCalls, 1)
    assert.equal(windowCalls, 1)
    assert.equal(stdRes.body.data.summary.vm_count, 1)
  } finally {
    await pg.close().catch(() => {})
    fs.rmSync(project, { recursive: true, force: true })
  }
})

const unixTest = process.platform === 'win32' ? test.skip : test

unixTest(
  'FormatAPI (format="api") buyer & supplier keys route through api-kernel to mock upstream HTTP server and split billable vs self_use in queryAfoUsage',
  async () => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-afo-api-e2e-'))
    const dataDir = path.join(project, 'data')
    const runDir = path.join(dataDir, 'run')
    fs.mkdirSync(dataDir, { recursive: true })
    fs.mkdirSync(runDir, { recursive: true })
    seedKernelTemplates(project)
    fs.writeFileSync(path.join(project, 'routing.json'), JSON.stringify({}))

    // 1. Local mock upstream Anthropic HTTP server returning real SSE + token usage
    const upstreamRequests = []
    const upstreamSrv = http.createServer(async (req, res) => {
      const chunks = []
      for await (const c of req) chunks.push(c)
      const parsed = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      upstreamRequests.push({
        url: req.url,
        apiKey: req.headers['x-api-key'] || req.headers.authorization || '',
        model: parsed.model,
      })
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      const events = [
        {
          type: 'message_start',
          message: {
            id: `msg_api_e2e_${upstreamRequests.length}`,
            type: 'message',
            role: 'assistant',
            content: [],
            model: parsed.model || 'claude-sonnet-4-5',
            usage: { input_tokens: 1200, output_tokens: 0 },
          },
        },
        { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
        { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'api-kernel-ok' } },
        { type: 'content_block_stop', index: 0 },
        {
          type: 'message_delta',
          delta: { stop_reason: 'end_turn' },
          usage: { output_tokens: 400 },
        },
        { type: 'message_stop' },
      ]
      res.end(events.map((ev) => `event: ${ev.type}\ndata: ${JSON.stringify(ev)}\n\n`).join(''))
    })
    await new Promise((resolve) => upstreamSrv.listen(0, '127.0.0.1', resolve))
    const upstreamBaseUrl = `http://127.0.0.1:${upstreamSrv.address().port}`

    // 2. Real Go `kin-api-kernel` daemon listening on api-kernel.sock with X-Kin-Internal-Token auth
    //    (falls back to token-authenticated socket forwarder only if neither prebuilt binary nor `go` exists)
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
    const apiKernelSock = path.join(runDir, 'api-kernel.sock')
    const apiKernelTokenPath = path.join(runDir, 'api-kernel.token')
    const kernelToken = ensureApiKernelToken(apiKernelTokenPath)
    let kernelProc = null
    let kernelSrv = null
    let usingRealApiKernel = false

    let kernelBin = path.join(repoRoot, 'bin', 'kin-api-kernel')
    if (!fs.existsSync(kernelBin)) {
      const builtBin = path.join(project, 'kin-api-kernel-test')
      try {
        execFileSync('go', ['build', '-o', builtBin, './cmd/kin-api-kernel'], {
          cwd: path.join(repoRoot, 'api-kernel'),
          stdio: 'pipe',
          timeout: 60_000,
        })
        kernelBin = builtBin
      } catch {
        kernelBin = ''
      }
    }
    if (kernelBin && fs.existsSync(kernelBin)) {
      kernelProc = spawn(kernelBin, ['-socket', apiKernelSock, '-token', kernelToken], {
        stdio: 'pipe',
        windowsHide: true,
      })
      const deadline = Date.now() + 8000
      while (Date.now() < deadline) {
        const h = await apiKernelHealth({ paths: { project, data: dataDir } }, { timeoutMs: 300 })
        if (h.ok) {
          usingRealApiKernel = true
          break
        }
        await new Promise((r) => setTimeout(r, 50))
      }
      if (!usingRealApiKernel) {
        try {
          kernelProc.kill('SIGTERM')
        } catch {}
        kernelProc = null
      }
    }
    if (!usingRealApiKernel) {
      kernelSrv = http.createServer(async (req, res) => {
        if (req.headers['x-kin-internal-token'] !== kernelToken) {
          res.writeHead(401, { 'content-type': 'application/json' })
          return res.end(JSON.stringify({ error: { message: 'unauthorized' } }))
        }
        const chunks = []
        for await (const c of req) chunks.push(c)
        const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
        const target = new URL(env.url)
        const fwd = http.request(
          {
            hostname: target.hostname,
            port: target.port,
            path: target.pathname + target.search,
            method: env.method || 'POST',
            headers: env.headers || {},
          },
          (upRes) => {
            res.writeHead(upRes.statusCode || 200, upRes.headers)
            upRes.pipe(res)
          },
        )
        fwd.on('error', (err) => {
          res.writeHead(502, { 'content-type': 'application/json' })
          res.end(JSON.stringify({ error: { message: err.message } }))
        })
        if (env.body) fwd.write(env.body)
        fwd.end()
      })
      await new Promise((resolve) => kernelSrv.listen(apiKernelSock, resolve))
    }

    const pg = await openTestDatabase({ global: true, prefix: 'kin_afo_api_e2e' })
    const db = pg.db
    try {
      const afoBackendModeStore = new AfoBackendModeStore({ db, env: { VM2API_BACKEND_MODE: 'afo' } })
      const supplierTagStore = new SupplierTagStore({ db })
      const afoKeyMetaStore = new AfoKeyMetaStore({ db })
      const apiKeyStore = new ApiKeyStore({ db, hashSecret: 'api-e2e-key-secret', writeBehindUsage: false })
      const apiEndpointStore = new ApiEndpointStore({ db })
      const requestLog = new RequestLogStore({ db, dataDir, mode: 'normal' })
      const tokenStore = new IntegrationTokenStore({
        db,
        hashSecret: 'api-e2e-secret',
        env: {},
      })
      const { token } = tokenStore.createToken({
        name: 'afo-api-e2e',
        scopes: ['overview:read', 'endpoints:read', 'endpoints:write', 'keys:read', 'keys:write'],
      })

      const mockSchedRt = createMockSchedulerRuntime()
      const apiScheduler = new ApiScheduler({ schedulerRuntime: mockSchedRt })
      apiScheduler.acquire = async (requestedModel, opts = {}) => {
        const picked = apiScheduler.matchEndpoints(requestedModel, Date.now(), opts)
        if (!picked?.ok) return picked
        const acquired = await (opts.schedulerRuntime || mockSchedRt).acquireNode({
          ...opts,
          nodeTypes: ['api_endpoint'],
          allowedNodeKeys: [`api_endpoint:${picked.endpoint.id}`],
          model: requestedModel,
        })
        return {
          ...picked,
          leaseId: acquired.lease_id,
          leaseTtlMs: acquired.lease_ttl_ms,
          nodeKey: acquired.selected_node.node_key,
          resolvedPoolId: acquired.resolved_pool_id,
        }
      }

      const captureJson = (res, status, payload) => {
        res.statusCode = status
        res.body = payload
        res.headersSent = true
        return true
      }

      const handlePanel = createPanelHandler({
        cfg: { paths: { project, data: dataDir }, base_url: 'http://127.0.0.1:8787' },
        routingConfig: {},
        accountQuota: { snapshot: () => ({ accounts: [] }) },
        stickyRouter: { snapshot: () => ({}) },
        stats: { snapshot: () => ({}) },
        apiKeyStore,
        apiEndpointStore,
        apiScheduler,
        requestLog,
        afoBackendModeStore,
        supplierTagStore,
        afoKeyMetaStore,
        integrationTokenStore: tokenStore,
        requireAuth(req) {
          req.panelUser = 'admin'
          req.panelRole = 'admin'
          return true
        },
        json: captureJson,
        readBody,
      })

      const handleIntegration = createIntegrationHandler({
        tokenStore,
        apiKeyStore,
        backendModeStore: afoBackendModeStore,
        handlePanel,
        json: captureJson,
        readBody,
      })

      const callInt = async (method, urlPath, body) => {
        const req = makeReq({
          method,
          urlPath,
          headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
          body,
        })
        const res = { statusCode: 200, headers: {}, headersSent: false, body: null, setHeader() {} }
        await handleIntegration(req, res, new URL(`http://127.0.0.1${urlPath}`))
        return { status: res.statusCode, body: res.body }
      }

      // 3. Create Supplier A AFO-tagged API endpoint + non-AFO platform endpoint (must stay isolated!)
      const supEpRes = await callInt('POST', '/api/integration/v1/api-endpoints', {
        name: 'sup-a-anthropic-api',
        kind: 'custom',
        protocol: 'anthropic',
        base_url: upstreamBaseUrl,
        models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
        api_key_entries: [{ api_key: 'sk-ant-supplier-a-secret' }],
        owner_user_id: 'sup-a',
        supplier: { supplier_id: 'sup-a', supplier_name: 'Supplier A', external_source: 'afo' },
      })
      assert.equal(supEpRes.status, 201, JSON.stringify(supEpRes.body))
      const supEpId = supEpRes.body.data.id

      const platformEp = apiEndpointStore.create({
        name: 'platform-only-api',
        kind: 'custom',
        protocol: 'anthropic',
        base_url: 'http://127.0.0.1:1',
        models: [
          { name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' },
          { name: 'platform-secret-model', alias: 'platform-secret-model' },
        ],
        api_key_entries: [{ api_key: 'sk-ant-platform-forbidden' }],
      })
      apiScheduler.reload(apiEndpointStore.listRaw())

      // 4. Create BOTH buyer format="api" key AND supplier_self format="api" key via /api/integration/v1/api-keys
      //    Plus verify format="api" <-> category="oauth" contradiction & PATCH/panel consistency.
      const badComboRes = await callInt('POST', '/api/integration/v1/api-keys', {
        name: 'buyer-api-oauth-conflict',
        category: 'oauth',
        afo_key_role: 'buyer',
        afo_user_id: 'buyer-api-1',
        format: 'api',
      })
      assert.equal(badComboRes.status, 400, JSON.stringify(badComboRes.body))
      assert.equal(badComboRes.body.error.code, 'invalid_afo_key_meta')

      const buyerApiKeyRes = await callInt('POST', '/api/integration/v1/api-keys', {
        name: 'buyer-api-key',
        category: 'api',
        group_type: 'all',
        quota_usd: 50,
        afo_key_role: 'buyer',
        afo_user_id: 'buyer-api-1',
        exclude_from_consumption: false,
        format: 'api',
        dynamic_afo_pool: true,
      })
      assert.equal(buyerApiKeyRes.status, 201, JSON.stringify(buyerApiKeyRes.body))
      assert.equal(buyerApiKeyRes.body.data.format, 'api')
      assert.equal(buyerApiKeyRes.body.data.category, 'api')
      assert.equal(buyerApiKeyRes.body.data.afo_key_role, 'buyer')

      // PATCH attempting to revert a format="api" key to category="oauth" must fail with 400 invalid_afo_key_meta
      const badPatchRes = await callInt('PATCH', `/api/integration/v1/api-keys/${buyerApiKeyRes.body.data.id}`, {
        category: 'oauth',
      })
      assert.equal(badPatchRes.status, 400, JSON.stringify(badPatchRes.body))
      assert.equal(badPatchRes.body.error.code, 'invalid_afo_key_meta')

      // PATCH converting an oauth/anthropic buyer key to format="api" (omitting category) must auto-switch category="api"
      const oauthKeyRes = await callInt('POST', '/api/integration/v1/api-keys', {
        name: 'buyer-upgrade-to-api',
        afo_key_role: 'buyer',
        afo_user_id: 'buyer-api-patch',
        format: 'anthropic',
      })
      assert.equal(oauthKeyRes.status, 201, JSON.stringify(oauthKeyRes.body))
      assert.equal(oauthKeyRes.body.data.category, 'oauth')
      const upgradedRes = await callInt('PATCH', `/api/integration/v1/api-keys/${oauthKeyRes.body.data.id}`, {
        format: 'api',
      })
      assert.equal(upgradedRes.status, 200, JSON.stringify(upgradedRes.body))
      assert.equal(upgradedRes.body.data.format, 'api')
      assert.equal(upgradedRes.body.data.category, 'api')

      // Direct admin POST /api/panel/api-keys with format="api" (omitting category) also auto-defaults category="api"
      const directPanelReq = makeReq({
        method: 'POST',
        urlPath: '/api/panel/api-keys',
        headers: { 'content-type': 'application/json' },
        body: {
          name: 'panel-direct-api-format',
          afo_key_role: 'buyer',
          afo_user_id: 'buyer-panel-direct',
          format: 'api',
        },
      })
      directPanelReq.apiKeyKind = 'master'
      const directPanelRes = { statusCode: 200, headers: {}, headersSent: false, body: null, setHeader() {} }
      await handlePanel(directPanelReq, directPanelRes, new URL('http://127.0.0.1/api/panel/api-keys'))
      assert.equal(directPanelRes.statusCode, 201, JSON.stringify(directPanelRes.body))
      assert.equal(directPanelRes.body.item.category, 'api')
      assert.equal(directPanelRes.body.item.format, 'api')

      const supplierApiKeyRes = await callInt('POST', '/api/integration/v1/api-keys', {
        name: 'sup-a-api-selftest',
        permission_tier: 'resource',
        owner_id: 'sup-a',
        category: 'api',
        group_type: 'all',
        allowed_endpoints: [supEpId],
        afo_key_role: 'supplier_self',
        afo_user_id: 'sup-a',
        exclude_from_consumption: true,
        format: 'api',
      })
      assert.equal(supplierApiKeyRes.status, 201, JSON.stringify(supplierApiKeyRes.body))
      assert.equal(supplierApiKeyRes.body.data.format, 'api')
      assert.equal(supplierApiKeyRes.body.data.category, 'api')
      assert.equal(supplierApiKeyRes.body.data.exclude_from_consumption, true)

      // Also verify direct buyer format="api" WITHOUT explicit category auto-defaults category="api"
      const implicitCatRes = await callInt('POST', '/api/integration/v1/api-keys', {
        name: 'buyer-api-implicit-cat',
        afo_key_role: 'buyer',
        afo_user_id: 'buyer-api-2',
        format: 'api',
      })
      assert.equal(implicitCatRes.status, 201, JSON.stringify(implicitCatRes.body))
      assert.equal(implicitCatRes.body.data.category, 'api')
      assert.equal(implicitCatRes.body.data.format, 'api')

      // Verify buyer scope strictly resolves to AFO supplier endpoint ONLY (never platformEp or VMs)
      const buyerRec = apiKeyStore.getById(buyerApiKeyRes.body.data.id)
      const supRec = apiKeyStore.getById(supplierApiKeyRes.body.data.id)
      const upgradedRec = apiKeyStore.getById(oauthKeyRes.body.data.id)
      const buyerScope = resolveAfoBuyerResourceScope({
        keyRecord: buyerRec,
        keyMeta: afoKeyMetaStore.get(buyerRec.id),
        backendModeStore: afoBackendModeStore,
        supplierTagStore,
        vms: [{ id: 'vm-a', owner_user_id: 'sup-a', provider: 'anthropic' }],
        apiEndpoints: apiEndpointStore.listRaw(),
      })
      assert.equal(buyerScope.category, 'api')
      assert.deepEqual(buyerScope.allowedVms, [])
      assert.deepEqual(buyerScope.allowedEndpoints, [supEpId])
      assert.ok(!buyerScope.allowedEndpoints.includes(platformEp.id))

      // Verify apiScheduler.catalog under buyerScope exposes ONLY AFO supplier models (never platform-secret-model)
      // and fails closed (empty catalog) when no AFO endpoints exist.
      const buyerCatalog = apiScheduler.catalog({
        groupType: 'all',
        ownerScope: buyerScope.endpointOwnerScope,
        allowedEndpointIds: buyerScope.allowedEndpoints,
      })
      const buyerCatalogIds = buyerCatalog.data.map((m) => m.id)
      assert.deepEqual(buyerCatalogIds, ['claude-sonnet-4-5'])
      const emptyScope = resolveAfoBuyerResourceScope({
        keyRecord: buyerRec,
        keyMeta: afoKeyMetaStore.get(buyerRec.id),
        backendModeStore: afoBackendModeStore,
        supplierTagStore,
        vms: [],
        apiEndpoints: [platformEp],
      })
      assert.deepEqual(emptyScope.allowedEndpoints, [])
      assert.equal(emptyScope.endpointOwnerScope.type, 'none')
      const emptyCatalog = apiScheduler.catalog({
        groupType: 'all',
        ownerScope: emptyScope.endpointOwnerScope,
        allowedEndpointIds: emptyScope.allowedEndpoints,
      })
      assert.deepEqual(emptyCatalog.data, [])

      // 5. Execute real Anthropic /v1/messages inference through createHandleProtocol -> api-kernel -> mock upstream HTTP
      const { handleProtocol } = createHandleProtocol({
        cfg: {
          paths: { project, data: dataDir },
          limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 10_000 },
          intercept: { rules: [] },
          rewrite: { enabled: false, rules: [] },
        },
        getRoutingConfig: () => ({}),
        routingConfigPath: path.join(project, 'routing.json'),
        requestLog,
        apiKeyStore,
        apiScheduler,
        apiEndpointStore,
        groupsRepo: { rateMultiplier: () => 1 },
        stats: { requests: 0, errors: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
        afoBackendModeStore,
        supplierTagStore,
        afoKeyMetaStore,
        schedulerRuntime: mockSchedRt,
        requireAuth: () => true,
        readBody: async (req) => req._parsedBody,
        json: (res, status, body) => {
          res.statusCode = status
          res.body = body
          res.headersSent = true
          res.writableEnded = true
          res.emit('finish')
          return true
        },
        writeSSEHeaders: () => {},
      })

      const callAnthropic = async (keyRec, promptText) => {
        const req = makeReq({
          method: 'POST',
          urlPath: '/v1/messages',
          headers: { 'content-type': 'application/json', 'anthropic-version': '2023-06-01' },
        })
        req.apiKeyKind = 'managed'
        req.apiKeyRecord = keyRec
        req._parsedBody = {
          model: 'claude-sonnet-4-5',
          max_tokens: 64,
          stream: false,
          messages: [{ role: 'user', content: promptText }],
        }
        const res = new EventEmitter()
        res.statusCode = 200
        res.headers = {}
        res.headersSent = false
        res.writableEnded = false
        res.body = null
        res.setHeader = (k, v) => {
          res.headers[k.toLowerCase()] = v
        }
        res.getHeader = (k) => res.headers[k.toLowerCase()]
        res.write = () => {}
        res.end = () => {
          res.headersSent = true
          res.writableEnded = true
          res.emit('finish')
        }
        await handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
        return { status: res.statusCode, body: res.body }
      }

      const buyerResp = await callAnthropic(buyerRec, 'hello buyer api-kernel')
      assert.equal(buyerResp.status, 200, JSON.stringify(buyerResp.body))
      const upgradedResp = await callAnthropic(upgradedRec, 'hello patched format=api buyer')
      assert.equal(upgradedResp.status, 200, JSON.stringify(upgradedResp.body))
      const supResp = await callAnthropic(supRec, 'hello supplier api-kernel self-test')
      assert.equal(supResp.status, 200, JSON.stringify(supResp.body))

      assert.equal(upstreamRequests.length, 3)
      assert.ok(upstreamRequests.every((r) => r.apiKey === 'sk-ant-supplier-a-secret'))

      // 6. Verify usage_logs attribution (vm_id = supEpId, vm_owner_user_id = sup-a) & buyer key quota_usd_used > 0
      const rows = db
        .prepare('SELECT vm_id, vm_owner_user_id, api_key_id, input_tokens, output_tokens, total_cost FROM usage_logs')
        .all()
      assert.equal(rows.length, 3)
      for (const r of rows) {
        assert.equal(r.vm_id, supEpId)
        assert.equal(r.vm_owner_user_id, 'sup-a')
        assert.equal(r.input_tokens, 1200)
        assert.equal(r.output_tokens, 400)
        assert.ok(Number(r.total_cost) > 0, `expected total_cost > 0, got ${r.total_cost}`)
      }
      const updatedBuyerKey = apiKeyStore.getById(buyerRec.id)
      assert.ok(updatedBuyerKey.quota_used > 0, `expected buyer key quota_used > 0, got ${updatedBuyerKey.quota_used}`)

      // 7. Verify GET /api/integration/v1/afo/usage cleanly splits billable (buyers) vs self_use (supplier)
      const usageRes = await callInt('GET', '/api/integration/v1/afo/usage?hours=24&owner_user_id=sup-a&include_logs=1')
      assert.equal(usageRes.status, 200, JSON.stringify(usageRes.body))
      const u = usageRes.body.data
      assert.equal(u.summary.billable.requests, 2)
      assert.equal(u.summary.self_use.requests, 1)
      assert.equal(u.summary.total.requests, 3)
      assert.ok(u.summary.billable.cost_usd > 0)
      assert.ok(u.summary.self_use.cost_usd > 0)
      assert.equal(u.by_resource.length, 1)
      assert.equal(u.by_resource[0].resource_id, supEpId)
      assert.equal(u.by_resource[0].kind, 'endpoint')
      assert.equal(u.by_resource[0].billable.requests, 2)
      assert.equal(u.by_resource[0].self_use.requests, 1)
      assert.equal(u.by_supplier.length, 1)
      assert.equal(u.by_supplier[0].supplier_id, 'sup-a')
      assert.equal(u.by_supplier[0].billable.requests, 2)
      assert.equal(u.by_supplier[0].self_use.requests, 1)
      assert.equal(u.recent_logs.length, 3)
      assert.equal(u.recent_logs.filter((l) => l.is_self_use).length, 1)
      assert.equal(u.recent_logs.filter((l) => !l.is_self_use).length, 2)
    } finally {
      await pg.close().catch(() => {})
      if (kernelProc) {
        try {
          kernelProc.kill('SIGTERM')
        } catch {}
        await new Promise((resolve) => {
          const t = setTimeout(resolve, 1500)
          kernelProc.once('exit', () => {
            clearTimeout(t)
            resolve()
          })
        })
      }
      if (kernelSrv) {
        await new Promise((resolve) => kernelSrv.close(resolve))
      }
      await new Promise((resolve) => upstreamSrv.close(resolve))
      fs.rmSync(project, { recursive: true, force: true })
    }
  },
)

test('tag-only AFO platform VM onboarding includes external_source=afo while keeping owner_user_id=null for PLATFORM_SCOPE', () => {
  const settings = memorySettings()
  const backendModeStore = new AfoBackendModeStore({ settings, env: { VM2API_BACKEND_MODE: 'afo' } })
  const supplierTagStore = new SupplierTagStore({ settings })

  const vms = [
    { id: 'cf-afo-tagged', owner_user_id: null, provider: 'anthropic' },
    { id: 'cf-manual-tagged', owner_user_id: null, provider: 'anthropic' },
    { id: 'cf-untagged', owner_user_id: null, provider: 'anthropic' },
    { id: 'other-inst-vm', owner_user_id: 'other-user-99', provider: 'anthropic' },
  ]
  supplierTagStore.set('vm', 'cf-afo-tagged', {
    supplier_id: 'sup-a',
    supplier_name: 'Supplier A',
    external_source: 'afo',
  })
  supplierTagStore.set('vm', 'cf-manual-tagged', {
    supplier_id: 'sup-a',
    supplier_name: 'Supplier A',
    external_source: 'manual',
  })

  const scope = resolveAfoBuyerResourceScope({
    keyRecord: { id: 'key_buyer_1', category: 'all', group_type: 'anthropic' },
    keyMeta: { role: 'buyer', afo_user_id: 'buyer-1', exclude_from_consumption: false },
    backendModeStore,
    supplierTagStore,
    vms,
  })
  assert.deepEqual(scope.allowedVms, ['cf-afo-tagged'])
  assert.deepEqual(scope.allowedNodeKeys, ['claude_vm:cf-afo-tagged'])
  assert.deepEqual(scope.vmOwnerScope, { type: 'any' })
  assert.equal(ownerMatchesScope(null, PLATFORM_SCOPE), true)

  for (const badId of ['cf-untagged', 'cf-manual-tagged', 'other-inst-vm']) {
    assert.throws(
      () =>
        assertAfoBuyerKeyResourcePins({
          vms,
          supplierTagStore,
          policy: { allowed_vms: [badId] },
        }),
      (err) => err?.status === 403 && err?.code === 'scope_owner_mismatch',
    )
  }

  assert.doesNotThrow(() =>
    assertAfoBuyerKeyResourcePins({
      vms,
      supplierTagStore,
      policy: { allowed_vms: ['cf-afo-tagged'] },
    }),
  )
})
