import '../../../../test/fixtures/kin-computer-test-env.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { createIntegrationHandler } from '../../src/lib/admin/integration-routes.mjs'
import { IntegrationTokenStore } from '../../src/lib/admin/integration-tokens.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import {
  AfoBackendModeStore,
  hasCragDebian13ErofsAssets,
  resolveDefaultAnthropicRuntime,
} from '../../src/lib/afo/backend-mode.mjs'
import { GeminiMockStore } from '../../src/lib/afo/gemini-mock.mjs'
import { parseSupplierTagInput, SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'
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

function makeHarness({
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
  // The pool only needs somewhere to persist; the PG18 singleton is not opened in this unit.
  const stubDb = {
    prepare: () => ({ all: () => [], get: () => undefined, run: () => ({ changes: 1 }) }),
    exec: () => {},
  }
  const proxyPool = new ProxyPool({ db: stubDb, geoLookup: offlineGeo, geoV6Lookup: offlineGeo })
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
    cleanup() {
      fs.rmSync(project, { recursive: true, force: true })
    },
  }
}

test('AfoBackendModeStore defaults to standalone, respects env locks, and exposes mode on /me, /ping, /overview, and /afo/mode', async () => {
  const h = makeHarness({ env: {} })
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
    h.cleanup()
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
  const h = makeHarness({
    env: {
      VM2API_BACKEND_MODE: 'afo',
      VM2API_AFO_PANEL_URL: 'https://afo.vm2api.org',
    },
    withErofs: true,
    kvmProbeResult: { ok: true, accel: 'kvm', error: null },
    proxies: [
      { id: 'px-plat-1', owner_user_id: null },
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
    h.cleanup()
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
    const h = makeHarness({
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
      h.cleanup()
    }
  }

  // A refusal that is not about CRAG authorization is a real start failure: the slot is marked
  // failed, but it is still a CRAG slot and not a cli-node one.
  const h = makeHarness({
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
    h.cleanup()
  }
})

test('AFO create without KVM may fall back to docker but never to the free kernel, and an explicit kvm request fails closed', async () => {
  const noKvm = { ok: false, accel: null, error: 'no /dev/kvm' }
  // No runtime requested: auto resolves to docker. That is a runtime fallback, the kernel stays CRAG.
  const auto = makeHarness({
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
    auto.cleanup()
  }

  // runtime_type kvm asked for explicitly: no silent docker, no half-created record.
  const explicit = makeHarness({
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
    explicit.cleanup()
  }
})

test('integration credential/clear only works on slots created by the same token', async () => {
  const h = makeHarness({ env: { VM2API_BACKEND_MODE: 'afo' }, proxies: [{ id: 'px-plat-1', owner_user_id: null }] })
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
    h.cleanup()
  }
})

test('standalone mode preserves native VM defaults and rejects unknown owner_user_id on PATCH /owner', async () => {
  const h = makeHarness({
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
    h.cleanup()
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

  const h = makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    proxies: [{ id: 'px-plat-g1', owner_user_id: null }],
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
    h.cleanup()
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

  const h = makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo' },
    proxies: [{ id: 'px-plat-g2', owner_user_id: null }],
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
    h.cleanup()
  }
})

test('Experimental Gemini Mock Mode serves full lifecycle on integration & panel APIs without touching real host daemon', async () => {
  let hostCalled = false
  const h = makeHarness({
    env: { VM2API_BACKEND_MODE: 'afo', VM2API_AFO_GEMINI_MOCK: '1' },
    proxies: [{ id: 'px-plat-m1', owner_user_id: null }],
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
    h.cleanup()
  }
})
