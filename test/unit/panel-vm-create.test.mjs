import '../fixtures/kin-computer-test-env.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { verifyCragV2Tree } from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { seedEncryptedPackage } from '../fixtures/crag-license.mjs'

function makeCreateHandler(project, body, proxyPool, accountQuota, extra = {}) {
  if (extra.missing !== 'crag') seedEncryptedPackage(project)
  if (extra.missing !== 'wrap') {
    const template = path.join(project, 'share/wrap-cli')
    fs.mkdirSync(template, { recursive: true })
    for (const name of ['kin-kernel.bin', 'cli-node']) fs.writeFileSync(path.join(template, name), 'fixture')
  }
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project } },
    ...(accountQuota ? { accountQuota } : {}),
    ...(extra.routingConfig ? { routingConfig: extra.routingConfig } : {}),
    ...(extra.probeLocalKvm ? { probeLocalKvm: extra.probeLocalKvm } : {}),
    ...(extra.panelUsers ? { panelUsers: extra.panelUsers } : {}),
    ...(extra.slotRegistry ? { slotRegistry: extra.slotRegistry } : {}),
    requireAuth(req) {
      if (extra.role && extra.role !== 'admin') {
        req.panelUser = 'tenant'
        req.apiKeyKind = 'session'
        req.panelRole = extra.role
        req.panelUserId = 'u-1'
        return true
      }
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
    proxyPool: proxyPool || {
      allocateForVm() {
        throw new Error('no healthy SOCKS5')
      },
      getProxyForVm() {
        return null
      },
    },
  })
  return { handlePanel, response }
}

test('empty slot create preserves the name and option-looking ID without redrawing identity', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-option-id-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const id = '--1-lisa-69552171'
  const name = '美国-西雅图-1-lisa-69.5.52.171'
  const { handlePanel, response } = makeCreateHandler(root, {
    id,
    name,
    runtime_type: 'docker',
    start: false,
    auto_allocate_proxy: false,
  })
  const url = new URL('http://localhost/api/panel/vms/create')
  await handlePanel({ method: 'POST' }, {}, url)
  assert.equal(response.status, 200, response.body?.error?.message)
  const vmPath = path.join(root, 'vms', `${id}.json`)
  const saved = fs.readFileSync(vmPath)
  const vm = JSON.parse(saved)
  assert.equal(vm.id, id)
  assert.equal(vm.name, name)
  // Runtime package preparation is a separate boundary; this regression pins
  // the original name, ID and computer even when the runtime is not started.
  assert.equal(vm.runtime.type, 'docker')
  const identityPath = path.join(root, 'vms', id, 'kvm', 'fingerprint', 'identity.json')
  const identity = fs.readFileSync(identityPath)
  await handlePanel({ method: 'POST' }, {}, url)
  assert.equal(response.status, 409)
  assert.deepEqual(fs.readFileSync(vmPath), saved)
  assert.deepEqual(fs.readFileSync(identityPath), identity)
})

test('Docker create persists only an explicitly requested CPU quota, never legacy vcpus', async () => {
  for (const machine of [{ vcpus: 4 }, { docker_cpus: 0 }, { docker_cpus: 0.5 }]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-cpu-'))
    try {
      const { handlePanel, response } = makeCreateHandler(root, {
        runtime_type: 'docker',
        machine,
        start: false,
        auto_allocate_proxy: false,
      })
      await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
      assert.equal(response.status, 200, JSON.stringify(response.body))
      const vm = response.body.data.vm
      const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
      assert.equal(saved.machine.docker_cpus, machine.docker_cpus)
      assert.equal(Object.hasOwn(saved.machine, 'docker_cpus'), Object.hasOwn(machine, 'docker_cpus'))
      assert.equal(saved.status, 'stopped')
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
})

test('Docker create rejects invalid CPU quotas before persisting a slot', async () => {
  for (const docker_cpus of [-1, 0.001, 17, '0.5', null]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-cpu-invalid-'))
    try {
      const { handlePanel, response } = makeCreateHandler(root, {
        runtime_type: 'docker',
        machine: { docker_cpus },
        start: false,
        auto_allocate_proxy: false,
      })
      await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
      assert.equal(response.status, 400)
      assert.equal(response.body.error.code, 'invalid_machine')
      assert.deepEqual(
        fs.readdirSync(path.join(root, 'vms')).filter((name) => name.endsWith('.json')),
        [],
      )
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
})

test('import-style create succeeds without seed_policy or SOCKS5', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      name: 'import-slot',
      start: false,
      auto_allocate_proxy: false,
    })
    const handled = await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(handled, true)
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    assert.equal(response.body?.ok, true)
    const vm = response.body?.data?.vm
    assert.ok(vm?.id, 'created vm id')
    assert.equal(vm.status, 'stopped')
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(saved.proxy_required, false)
    assert.equal(saved.proxy, null)
    assert.equal(saved.timezone, null)
    assert.equal(saved.timezone_source, 'auto')
    assert.equal(saved.fingerprint.timezone, '')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create preserves Tokyo in the slot, fingerprint and settings', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-tokyo-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      name: 'tokyo-slot',
      timezone: ' asia/tokyo ',
      start: false,
      auto_allocate_proxy: false,
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const id = response.body?.data?.vm?.id
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
    assert.equal(saved.timezone, 'Asia/Tokyo')
    assert.equal(saved.fingerprint.timezone, 'Asia/Tokyo')
    assert.equal(saved.locale, 'en_US.UTF-8')
    const settings = JSON.parse(
      fs.readFileSync(path.join(root, 'vms', id, 'cli-home', '.claude', 'settings.json'), 'utf8'),
    )
    assert.equal(settings.env.TZ, 'Asia/Tokyo')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create does not 409 when proxy allocation fails', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-proxy-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      name: 'no-proxy',
      start: true,
      auto_allocate_proxy: true,
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.notEqual(response.status, 409)
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    assert.equal(response.body?.data?.vm?.status, 'stopped')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create preserves Tokyo timezone in the VM, fingerprint, and CLI seed files', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-tokyo-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      name: 'tokyo-slot',
      timezone: 'Asia/Tokyo',
      start: false,
      auto_allocate_proxy: false,
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const vm = response.body?.data?.vm
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(saved.timezone, 'Asia/Tokyo')
    assert.equal(saved.timezone_source, 'manual')
    assert.equal(saved.fingerprint.timezone, 'Asia/Tokyo')
    assert.equal(saved.locale, 'en_US.UTF-8')
    const claudeDir = path.join(root, 'vms', vm.id, 'cli-home', '.claude')
    const settings = JSON.parse(fs.readFileSync(path.join(claudeDir, 'settings.json'), 'utf8'))
    const seed = JSON.parse(fs.readFileSync(path.join(claudeDir, 'kin-seed.json'), 'utf8'))
    assert.equal(settings.env.TZ, 'Asia/Tokyo')
    assert.equal(seed.timezone, 'Asia/Tokyo')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create returns the persisted VM when runtime start fails', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-boot-'))
  const proxy = {
    id: 'px-boot',
    host: '127.0.0.1',
    port: 1080,
    url: 'socks5://127.0.0.1:1080',
  }
  const prevPath = process.env.PATH
  process.env.PATH = '/var/empty'
  try {
    const { handlePanel, response } = makeCreateHandler(
      root,
      { name: 'boot-fail', start: true, auto_allocate_proxy: true },
      {
        allocateForVm() {
          return proxy
        },
        getProxyForVm() {
          return proxy
        },
        // A new slot without a requested zone takes its exit's.
        proxyTimezone() {
          return 'Europe/Berlin'
        },
      },
    )
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    assert.equal(response.body?.ok, true)
    const vm = response.body?.data?.vm
    assert.ok(vm?.id)
    assert.equal(vm.status, 'error')
    assert.equal(typeof response.body?.data?.start_error, 'string')
    assert.ok(response.body.data.start_error)
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(saved.status, 'error')
    assert.ok(saved.schedule_disabled_reason)
    assert.equal(saved.proxy_cli_enabled, true)
    assert.equal(saved.timezone, 'Europe/Berlin')
    assert.equal(saved.timezone_source, 'proxy_geo')
  } finally {
    process.env.PATH = prevPath
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('auto-numbering skips ids a deleted VM left behind in account history', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-history-'))
  try {
    fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
    fs.writeFileSync(path.join(root, 'vms', 'vm-01.json'), JSON.stringify({ id: 'vm-01', name: '01' }))
    // vm-02 was deleted; its account row (with email and spend) still carries vm_id 'vm-02'.
    const accountQuota = { snapshot: () => ({ accounts: [{ account_id: 'uuid-old', vm_id: 'vm-02' }] }) }
    const { handlePanel, response } = makeCreateHandler(
      root,
      { start: false, auto_allocate_proxy: false },
      undefined,
      accountQuota,
    )
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    assert.equal(response.body?.data?.vm?.id, 'vm-03', 'a fresh slot must not inherit vm-02 history')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create binds an explicitly chosen exit instead of auto-allocating', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-exit-'))
  const pool = new ProxyPool({ dataDir: root, geoLookup: async () => ({ ok: false, error: 'offline' }) })
  pool.stopScheduler()
  try {
    const socks = pool.importLines('1.2.3.4:1080').items[0].id
    const local = pool.ensureLocal().proxy.id
    const { handlePanel, response } = makeCreateHandler(root, { start: false, proxy_id: local }, pool)
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const id = response.body?.data?.vm?.id
    assert.equal(pool.getProxyForVm(id)?.id, local)
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
    assert.equal(saved.proxy.id, local)
    assert.equal(saved.proxy_cli_enabled, true)
    assert.deepEqual(
      pool.snapshot().proxies.find((p) => p.id === socks).bound_vm_ids,
      [],
      'the healthier SOCKS row must stay free',
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create stamps docker machine from routing defaults', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-machine-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      name: 'docker-slot',
      start: false,
      auto_allocate_proxy: false,
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const id = response.body?.data?.vm?.id
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
    assert.equal(saved.runtime.type, 'docker')
    assert.equal(saved.machine.memory, '512m')
    assert.equal(saved.machine.vcpus, 2)
    assert.equal(response.body.data.vm.runtime_type, 'docker')
    assert.equal(response.body.data.vm.machine.memory, '512m')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create refuses an unknown or full exit before writing the slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-exit-bad-'))
  const pool = new ProxyPool({ dataDir: root, geoLookup: async () => ({ ok: false, error: 'offline' }) })
  pool.stopScheduler()
  try {
    const missing = makeCreateHandler(root, { id: 'vm-x', start: false, proxy_id: 'px-nope' }, pool)
    await missing.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(missing.response.status, 404)

    const local = pool.ensureLocal().proxy.id
    pool.updateConfig({ bind_limit: 1 })
    pool.stopScheduler()
    pool.bind(local, 'vm-other')
    const full = makeCreateHandler(root, { id: 'vm-x', start: false, proxy_id: local }, pool)
    await full.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(full.response.status, 409)
    assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-x.json')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create kvm returns 409 when local probe is unavailable', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-kvm-denied-'))
  try {
    const { handlePanel, response } = makeCreateHandler(
      root,
      { name: 'kvm-slot', runtime_type: 'kvm', start: false, auto_allocate_proxy: false },
      undefined,
      undefined,
      { probeLocalKvm: async () => ({ ok: false, accel: null, error: '本机没有可用的 /dev/kvm' }) },
    )
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 409)
    assert.equal(response.body?.error?.code, 'kvm_unavailable')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-01.json')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create kvm persists runtime and preinstalls original Claude Code when probe succeeds', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-kvm-ok-'))
  try {
    const factory = seedEncryptedPackage(root)
    const { handlePanel, response } = makeCreateHandler(
      root,
      {
        name: 'kvm-slot',
        runtime_type: 'kvm',
        start: false,
        auto_allocate_proxy: false,
        machine: { memory: '4g', vcpus: 4, disk_gb: 40 },
      },
      undefined,
      undefined,
      { probeLocalKvm: async () => ({ ok: true, accel: 'tcg', error: null }) },
    )
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const id = response.body?.data?.vm?.id
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
    assert.equal(saved.runtime.type, 'kvm')
    assert.equal(saved.machine.memory, '4g')
    assert.equal(saved.machine.vcpus, 4)
    assert.equal(saved.machine.disk_gb, 40)
    assert.match(saved.machine.mac, /^52:54:00:/)
    assert.ok(saved.machine.smbios.uuid)
    assert.equal(response.body.data.vm.runtime_type, 'kvm')
    assert.equal(response.body.data.start_error, undefined)
    const home = path.join(root, 'vms', id, 'cli-home')
    const claude = 'claude-code-2.1.321/claude'
    assert.deepEqual(
      fs.readFileSync(path.join(home, '.kin/crag-v2', claude)),
      fs.readFileSync(path.join(factory, claude)),
    )
    assert.doesNotMatch(fs.readFileSync(path.join(home, '.kin/kin-kernel'), 'utf8'), /crag-v2/)
    assert.ok(fs.existsSync(path.join(home, '.claude/settings.json')))
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('both Anthropic choices install both packages with a cold standard wrapper', async (t) => {
  for (const dataplane of [undefined, 'crag']) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-crag-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const { handlePanel, response } = makeCreateHandler(
      root,
      { runtime_type: 'docker', start: dataplane === 'crag', ...(dataplane ? { dataplane } : {}) },
      undefined,
      undefined,
      { routingConfig: { inference: { dataplane: 'crag' } } },
    )
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, JSON.stringify(response.body))
    const { vm, start_error } = response.body.data
    assert.equal(vm.status, 'stopped')
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(saved.dataplane, dataplane || 'wrap')
    assert.equal(saved.crag_kernel_version, dataplane === 'crag' ? 'v2' : undefined)
    if (dataplane) {
      assert.equal(vm.schedulable, false)
      assert.equal(start_error, undefined)
    } else assert.equal(start_error, undefined)
    const kin = path.join(root, 'vms', vm.id, 'cli-home', '.kin')
    assert.equal(fs.readFileSync(path.join(kin, 'kin-kernel.bin'), 'utf8'), 'fixture')
    assert.equal(fs.readFileSync(path.join(kin, 'cli-node'), 'utf8'), 'fixture')
    assert.doesNotMatch(fs.readFileSync(path.join(kin, 'kin-kernel'), 'utf8'), /crag-v2/)
    assert.equal(verifyCragV2Tree(path.join(kin, 'crag-v2')).ok, true)
  }
})

test('create rejects missing required packages before persisting a slot', async (t) => {
  for (const [missing, code] of [
    ['wrap', 'kernel_package_missing'],
    ['crag', 'crag_v2_package_missing'],
  ]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-package-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const { handlePanel, response } = makeCreateHandler(root, { start: false }, undefined, undefined, { missing })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 409)
    assert.equal(response.body.error.code, code)
    assert.deepEqual(
      fs.readdirSync(path.join(root, 'vms')).filter((name) => name.endsWith('.json')),
      [],
    )
  }
})

test('create rejects explicit invalid or OpenAI inference selections', async (t) => {
  for (const body of [
    { dataplane: '' },
    { dataplane: null },
    { dataplane: 'cc' },
    { platform: 'openai', dataplane: 'wrap' },
  ]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-dataplane-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const { handlePanel, response } = makeCreateHandler(root, body)
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'invalid_create_dataplane')
  }
})

test('create rejects an invalid machine override with 400', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-machine-bad-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      start: false,
      auto_allocate_proxy: false,
      machine: { memory: '3g' },
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 400)
    assert.equal(response.body?.error?.code, 'invalid_machine')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create writes the requested locale into the slot and its fingerprint', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-locale-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, {
      start: false,
      auto_allocate_proxy: false,
      locale: 'ja_JP.UTF-8',
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${response.body.data.vm.id}.json`), 'utf8'))
    assert.equal(saved.locale, 'ja_JP.UTF-8')
    assert.equal(saved.fingerprint.locale, 'ja_JP.UTF-8')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('create rejects an unknown locale before writing the slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-locale-bad-'))
  try {
    const { handlePanel, response } = makeCreateHandler(root, { id: 'vm-x', start: false, locale: 'xx_YY' })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
    assert.equal(response.status, 400)
    assert.equal(response.body?.error?.code, 'invalid_locale')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-x.json')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('GET /vms/create-options is available to a tenant user', async () => {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: os.tmpdir() } },
    routingConfig: { vm: { memory: '4g', default_runtime: 'kvm', allow_tcg: true } },
    probeLocalKvm: async () => ({ ok: true, accel: 'tcg', error: null }),
    requireAuth(req) {
      req.panelUser = 'tenant'
      req.apiKeyKind = 'session'
      req.panelRole = 'user'
      req.panelUserId = 'u-1'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({}),
  })
  const handled = await handlePanel({ method: 'GET' }, {}, new URL('http://localhost/api/panel/vms/create-options'))
  assert.equal(handled, true)
  assert.equal(response.status, 200, response.body?.error?.message || JSON.stringify(response.body))
  assert.equal(response.body?.ok, true)
  assert.equal(response.body.data.vm.memory, '4g')
  assert.equal(response.body.data.vm.default_runtime, 'kvm')
  assert.deepEqual(response.body.data.kvm, { ok: true, accel: 'tcg', error: null })
})

test('create enables the browser desktop only for an admin docker slot', async () => {
  const cases = [
    { role: 'admin', expect: true },
    { role: 'user', expect: false },
  ]
  for (const { role, expect } of cases) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-desktop-'))
    try {
      const { handlePanel, response } = makeCreateHandler(
        root,
        { runtime_type: 'docker', start: false, auto_allocate_proxy: false, desktop: true },
        null,
        null,
        { role, panelUsers: { getById: () => ({ vm_create_quota: 5 }), getByUsername: () => null } },
      )
      await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
      assert.equal(response.status, 200, `${role}: ${JSON.stringify(response.body)}`)
      const vm = response.body.data.vm
      const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
      assert.equal(saved.desktop?.enabled === true, expect, `${role} desktop`)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
})

test('POST /vms/create persists slot_code/slot_seq and defaults name to slot_code while keeping explicit names', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-create-slotcode-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const { createDatabase } = await import('../../src/lib/db/database.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const db = createDatabase({ dbPath: path.join(root, 'create.sqlite') })
  t.after(() => db.close())
  const slotRegistry = createSlotIdentityRegistry({ db })

  // 1. Anthropic without explicit name -> name defaults to vm-a-01
  const claude1 = makeCreateHandler(root, { start: false, auto_allocate_proxy: false }, null, null, { slotRegistry })
  await claude1.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
  assert.equal(claude1.response.status, 200, JSON.stringify(claude1.response.body))
  const c1Vm = claude1.response.body.data.vm
  assert.equal(c1Vm.slot_code, 'vm-a-01')
  assert.equal(c1Vm.slot_seq, 1)
  assert.equal(c1Vm.name, 'vm-a-01')
  const c1Disk = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${c1Vm.id}.json`), 'utf8'))
  assert.equal(c1Disk.slot_code, 'vm-a-01')
  assert.equal(c1Disk.slot_seq, 1)
  assert.equal(c1Disk.name, 'vm-a-01')

  // 2. OpenAI/Codex without explicit name -> name defaults to vm-c-01
  const codex1 = makeCreateHandler(
    root,
    { platform: 'openai', family: 'codex', start: false, auto_allocate_proxy: false },
    null,
    null,
    { slotRegistry },
  )
  await codex1.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
  assert.equal(codex1.response.status, 200, JSON.stringify(codex1.response.body))
  const o1Vm = codex1.response.body.data.vm
  assert.equal(o1Vm.slot_code, 'vm-c-01')
  assert.equal(o1Vm.slot_seq, 1)
  assert.equal(o1Vm.name, 'vm-c-01')
  const o1Disk = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${o1Vm.id}.json`), 'utf8'))
  assert.equal(o1Disk.slot_code, 'vm-c-01')
  assert.equal(o1Disk.slot_seq, 1)
  assert.equal(o1Disk.name, 'vm-c-01')

  // 3. Anthropic with explicit custom name -> keeps custom name and persists vm-a-02
  const claude2 = makeCreateHandler(root, { name: '主号-Pro', start: false, auto_allocate_proxy: false }, null, null, {
    slotRegistry,
  })
  await claude2.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/create'))
  assert.equal(claude2.response.status, 200, JSON.stringify(claude2.response.body))
  const c2Vm = claude2.response.body.data.vm
  assert.equal(c2Vm.slot_code, 'vm-a-02')
  assert.equal(c2Vm.slot_seq, 2)
  assert.equal(c2Vm.name, '主号-Pro')
  const c2Disk = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${c2Vm.id}.json`), 'utf8'))
  assert.equal(c2Disk.slot_code, 'vm-a-02')
  assert.equal(c2Disk.slot_seq, 2)
  assert.equal(c2Disk.name, '主号-Pro')
})
