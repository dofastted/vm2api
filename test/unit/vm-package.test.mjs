import '../fixtures/kin-computer-test-env.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { readWorkerCredentialFile } from '../../src/lib/oauth/oauth-credentials.mjs'
import { readCodexAccounts } from '../../src/lib/vm/codex-slot.mjs'
import { isLocalEgressProxy } from '../../src/lib/vm/egress.mjs'
import { stopSharedCodexKernel } from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import { buildVmPackage, parseVmPackage } from '../../src/lib/vm/vm-package.mjs'

function claudePackage(id, token = 'sk-ant-oat01-PACKAGE') {
  return buildVmPackage({
    vm: {
      id,
      name: 'finished',
      platform: 'anthropic',
      family: 'claude',
      kernel: 'ubuntu-24.04',
      timezone: 'Asia/Tokyo',
      timezone_source: 'manual',
      locale: 'en_US.UTF-8',
      note: 'ready',
      region: 'ap-northeast-1',
      persona_preset: 'official',
      inference_engine: 'rust',
      dataplane: 'wrap',
      proxy_cli_enabled: true,
      schedulable: true,
      schedule_manual: false,
      policy: {
        maxConcurrency: 3,
        concurrencyOverride: true,
        maxRpm: 12,
        rpmOverride: true,
        weight: 4,
        inflight: 9,
        active_hours: { start: '20:00', end: '08:00', timezone: 'asia/tokyo', days: [5, 1] },
      },
      claude: { auth_scheme: 'authorization_bearer', mode: 'oauth' },
      stats: { requests: 40 },
    },
    proxy: { host: '10.2.2.2', port: 1080, username: 'alice', password: 's3cret' },
    proxyLabel: 'exit-a',
    claudeCred: {
      type: 'oauth',
      access_token: token,
      refresh_token: 'sk-ant-ort01-PACKAGE',
      expires_at: 1_900_000_000,
      email: 'slot@example.com',
    },
  })
}

function makeHandler(project, body, { pool, role = 'admin', panelUsers = null, codexKernelOps = null } = {}) {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project } },
    proxyPool: pool,
    panelUsers,
    ...(codexKernelOps ? { codexKernelOps } : {}),
    packageImportBringUp: false,
    requireAuth(req) {
      if (role === 'admin') {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
      } else {
        req.panelUser = 'member'
        req.panelRole = 'user'
        req.panelUserId = 'user-1'
      }
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
  })
  return { handlePanel, response }
}

async function makePool(t) {
  const { db, close } = await openTestDatabase({ prefix: 'vm_pkg_pool' })
  const pool = new ProxyPool({ db })
  t.after(async () => {
    pool.stopScheduler()
    await close()
  })
  return pool
}

test('package keeps traits, SOCKS password and token, and drops runtime', () => {
  const doc = claudePackage('vm-pkg')
  assert.equal(doc.type, 'vm2api-vm-package')
  assert.equal(doc.proxy.password, 's3cret')
  assert.equal(doc.credential.export.accounts[0].credentials.access_token, 'sk-ant-oat01-PACKAGE')
  assert.equal(doc.vm.stats, undefined)
  assert.equal(doc.vm.policy.inflight, undefined)
  assert.equal(doc.vm.timezone, 'Asia/Tokyo')
  const parsed = parseVmPackage(doc)
  assert.equal(parsed.ok, true, parsed.error?.message)
  assert.equal(parsed.value.proxy.password, 's3cret')
  assert.equal(parsed.value.vm.policy.maxConcurrency, 3)
  assert.deepEqual(parsed.value.vm.policy.active_hours, {
    start: '20:00',
    end: '08:00',
    timezone: 'Asia/Tokyo',
    days: [1, 5],
  })
  assert.equal(parsed.value.vm.persona_preset, 'official')
})

test('package export keeps a window whose stored fields are partly invalid', () => {
  const doc = buildVmPackage({
    vm: {
      id: 'vm-loose',
      platform: 'anthropic',
      family: 'claude',
      policy: { active_hours: { start: '08:00', end: '22:00', days: [], timezone: 'Bad/Zone' } },
    },
  })
  assert.deepEqual(doc.vm.policy.active_hours, { start: '08:00', end: '22:00' })
  const plain = buildVmPackage({ vm: { id: 'vm-plain', platform: 'anthropic', family: 'claude', policy: {} } })
  assert.equal(plain.vm.policy.active_hours, null)
  const parsed = parseVmPackage(plain)
  assert.equal(parsed.ok, true, parsed.error?.message)
  assert.equal(parsed.value.vm.policy.active_hours, null)
})

test('import creates the slot and rolls a colliding id forward', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const doc = claudePackage('vm-pkg')
  const first = makeHandler(root, doc, { pool })
  await first.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(first.response.status, 201, first.response.body?.error?.message)
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-pkg.json'), 'utf8'))
  assert.equal(saved.id, 'vm-pkg')
  assert.equal(saved.status, 'stopped')
  assert.equal(saved.name, 'finished')
  assert.equal(saved.timezone, 'Asia/Tokyo')
  assert.equal(saved.persona_preset, 'official')
  assert.equal(saved.runtime.type, 'docker')
  assert.equal(saved.machine.memory, '512m')
  assert.equal(saved.policy.maxConcurrency, 3)
  assert.equal(saved.stats.requests, undefined)
  assert.equal(saved.proxy.host, '10.2.2.2')
  assert.equal(saved.proxy.password, 's3cret')
  assert.equal(saved.proxy_cli_enabled, true)
  assert.equal(saved.claude.access_token, undefined)
  const cred = readWorkerCredentialFile(path.join(root, 'vms', 'vm-pkg', 'cli-home'))
  assert.equal(cred.access_token, 'sk-ant-oat01-PACKAGE')
  assert.equal(pool.ensureSocks({ host: '10.2.2.2', port: 1080, username: 'alice', password: 's3cret' }).created, false)

  const again = makeHandler(root, doc, { pool })
  await again.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(again.response.status, 201, again.response.body?.error?.message)
  assert.equal(again.response.body.data.renamed_from, 'vm-pkg')
  const nextId = again.response.body.data.vm.id
  assert.equal(nextId, 'vm-01')
  const still = readWorkerCredentialFile(path.join(root, 'vms', 'vm-pkg', 'cli-home'))
  assert.equal(still.access_token, 'sk-ant-oat01-PACKAGE')
  const moved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${nextId}.json`), 'utf8'))
  assert.equal(moved.proxy.host, '10.2.2.2')
  assert.equal(moved.timezone, 'Asia/Tokyo')
  assert.equal(moved.name, 'finished')
})

test('write-back updates the current slot and leaves runtime counters', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-put-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const created = makeHandler(root, claudePackage('vm-pkg'), { pool })
  await created.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(created.response.status, 201, created.response.body?.error?.message)
  const file = path.join(root, 'vms', 'vm-pkg.json')
  const before = JSON.parse(fs.readFileSync(file, 'utf8'))
  before.stats = { requests: 40 }
  before.policy.inflight = 7
  before.status = 'running'
  fs.writeFileSync(file, JSON.stringify(before))

  const edited = claudePackage('other-id', 'sk-ant-oat01-REPLACED')
  edited.vm.name = 'renamed'
  const put = makeHandler(root, edited, { pool })
  await put.handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/vms/vm-pkg/package'))
  assert.equal(put.response.status, 200, put.response.body?.error?.message)
  const saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.id, 'vm-pkg')
  assert.equal(saved.name, 'renamed')
  assert.equal(saved.status, 'running')
  assert.equal(saved.stats.requests, 40)
  assert.equal(saved.policy.inflight, 7)
  assert.equal(fs.existsSync(path.join(root, 'vms', 'other-id.json')), false)
  const cred = readWorkerCredentialFile(path.join(root, 'vms', 'vm-pkg', 'cli-home'))
  assert.equal(cred.access_token, 'sk-ant-oat01-REPLACED')
})

test('local egress imports as px-local and codex tokens stay out of vm.json', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-kind-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pool = await makePool(t)
  const local = claudePackage('vm-local')
  local.proxy = { kind: 'local' }
  const localRes = makeHandler(root, local, { pool })
  await localRes.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(localRes.response.status, 201, localRes.response.body?.error?.message)
  const localVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-local.json'), 'utf8'))
  assert.equal(isLocalEgressProxy(localVm.proxy), true)
  assert.equal(localVm.proxy_cli_enabled, true)

  const codex = {
    type: 'vm2api-vm-package',
    version: 1,
    vm: {
      id: 'vm-gpt',
      name: 'gpt',
      platform: 'openai',
      family: 'codex',
      kernel: 'ubuntu-24.04',
      timezone: 'America/Los_Angeles',
      timezone_source: 'manual',
    },
    proxy: { kind: 'local' },
    credential: {
      platform: 'openai',
      accounts: [{ access_token: 'oa-access', refresh_token: 'oa-refresh', email: 'gpt@example.com' }],
    },
  }
  const gpt = makeHandler(root, codex, { pool })
  await gpt.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(gpt.response.status, 201, gpt.response.body?.error?.message)
  const gptVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-gpt.json'), 'utf8'))
  assert.equal(gptVm.platform, 'openai')
  assert.equal(gptVm.runtime?.type, 'host')
  assert.equal(gptVm.kernel, null)
  assert.equal(gptVm.machine, undefined)
  assert.ok(gptVm.device_id)
  assert.equal(fs.existsSync(path.join(root, 'data', 'computers', 'vm-gpt', 'computer-profile.json')), true)
  assert.equal(gptVm.codex.access_token, undefined)
  assert.equal(readCodexAccounts(root, 'vm-gpt')[0].access_token, 'oa-access')
  const mismatch = makeHandler(root, codex, { pool })
  await mismatch.handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/vms/vm-local/package'))
  assert.equal(mismatch.response.status, 409)
  assert.equal(mismatch.response.body.error.code, 'credential_kind_mismatch')
})

test('user cannot download a package and cannot import past the create quota', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-user-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const admin = makeHandler(root, claudePackage('vm-pkg'), { pool })
  await admin.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(admin.response.status, 201, admin.response.body?.error?.message)

  const reader = makeHandler(root, null, { pool, role: 'user' })
  await reader.handlePanel({ method: 'GET' }, {}, new URL('http://localhost/api/panel/vms/vm-pkg/package'))
  assert.equal(reader.response.status, 403)

  const importer = makeHandler(root, claudePackage('vm-other'), {
    pool,
    role: 'user',
    panelUsers: {
      getById() {
        return { vm_create_quota: 0 }
      },
    },
  })
  await importer.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(importer.response.status, 403)
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-other.json')), false)
})

test('admin export returns the SOCKS password', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-get-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const created = makeHandler(root, claudePackage('vm-pkg'), { pool })
  await created.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  const got = makeHandler(root, null, { pool })
  await got.handlePanel({ method: 'GET' }, {}, new URL('http://localhost/api/panel/vms/vm-pkg/package'))
  assert.equal(got.response.status, 200, got.response.body?.error?.message)
  assert.equal(got.response.body.data.proxy.password, 's3cret')
  assert.equal(got.response.body.data.credential.export.accounts[0].credentials.access_token, 'sk-ant-oat01-PACKAGE')
  assert.equal(got.response.body.data.vm.id, 'vm-pkg')
})

test('Claude family session limits round-trip through package export, import, and unpinned write-back', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-family-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const unpinnedDoc = claudePackage('vm-family')
  assert.equal(unpinnedDoc.vm.policy.maxPrimarySessions, null)
  assert.equal(unpinnedDoc.vm.policy.maxPrimarySessionsOverride, false)
  assert.equal(unpinnedDoc.vm.policy.maxSubagentsPerSession, null)
  assert.equal(unpinnedDoc.vm.policy.maxSubagentsPerSessionOverride, false)

  const pinnedDoc = buildVmPackage({
    vm: {
      id: 'vm-family',
      name: 'family-slot',
      platform: 'anthropic',
      family: 'claude',
      kernel: 'ubuntu-24.04',
      policy: {
        sessionSlots: 8,
        sessionSlotsOverride: true,
        maxPrimarySessions: 3,
        maxPrimarySessionsOverride: true,
        maxSubagentsPerSession: 0,
        maxSubagentsPerSessionOverride: true,
      },
      claude: { auth_scheme: 'authorization_bearer', mode: 'oauth' },
    },
    proxy: { kind: 'local' },
    claudeCred: {
      type: 'oauth',
      access_token: 'sk-ant-oat01-FAMILY',
      refresh_token: 'sk-ant-ort01-FAMILY',
      expires_at: 1_900_000_000,
    },
  })
  assert.equal(pinnedDoc.vm.policy.maxPrimarySessions, 3)
  assert.equal(pinnedDoc.vm.policy.maxPrimarySessionsOverride, true)
  assert.equal(pinnedDoc.vm.policy.maxSubagentsPerSession, 0)
  assert.equal(pinnedDoc.vm.policy.maxSubagentsPerSessionOverride, true)

  assert.equal(parseVmPackage({ ...pinnedDoc, vm: { ...pinnedDoc.vm, policy: { maxPrimarySessions: 0 } } }).ok, false)
  assert.equal(
    parseVmPackage({ ...pinnedDoc, vm: { ...pinnedDoc.vm, policy: { maxSubagentsPerSession: 21 } } }).ok,
    false,
  )

  const created = makeHandler(root, pinnedDoc, { pool })
  await created.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(created.response.status, 201, created.response.body?.error?.message)
  const file = path.join(root, 'vms', 'vm-family.json')
  let saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.policy.sessionSlots, 8)
  assert.equal(saved.policy.maxPrimarySessions, 3)
  assert.equal(saved.policy.maxPrimarySessionsOverride, true)
  assert.equal(saved.policy.maxSubagentsPerSession, 0)
  assert.equal(saved.policy.maxSubagentsPerSessionOverride, true)

  unpinnedDoc.proxy = { kind: 'local' }
  const cleared = makeHandler(root, unpinnedDoc, { pool })
  await cleared.handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/vms/vm-family/package'))
  assert.equal(cleared.response.status, 200, cleared.response.body?.error?.message)
  saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.policy.maxPrimarySessions, null)
  assert.equal(saved.policy.maxPrimarySessionsOverride, false)
  assert.equal(saved.policy.maxSubagentsPerSession, null)
  assert.equal(saved.policy.maxSubagentsPerSessionOverride, false)
})

test('crag-debian13 & debian-13 package import auto-closes to dataplane=crag, rejects openai, and honors deferredCrag on bring-up', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-cd13-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)

  // 1. Both canonical crag-debian13 and alias debian-13 auto-close to dataplane='crag' + crag_kernel_version='v2' even when dataplane='wrap'
  for (const [id, kernel] of [
    ['vm-cd13-a', 'crag-debian13'],
    ['vm-cd13-b', 'debian-13'],
  ]) {
    const doc = claudePackage(id)
    doc.vm.kernel = kernel
    doc.vm.dataplane = 'wrap'
    const parsed = parseVmPackage(doc)
    assert.equal(parsed.ok, true, parsed.error?.message)
    assert.equal(parsed.value.vm.kernel, 'crag-debian13')
    assert.equal(parsed.value.vm.dataplane, 'crag')
    assert.equal(parsed.value.vm.crag_kernel_version, 'v2')
  }

  // 2. OpenAI/Codex package with crag-debian13 is rejected cleanly
  const badCodex = {
    type: 'vm2api-vm-package',
    version: 1,
    vm: { id: 'vm-bad-gpt', platform: 'openai', family: 'codex', kernel: 'crag-debian13' },
  }
  const badParsed = parseVmPackage(badCodex)
  assert.equal(badParsed.ok, false)
  assert.equal(badParsed.error.code, 'invalid_create_dataplane')

  // 3. POST /api/panel/vms/package bringUpImportedVm keeps status='stopped' (deferredCrag) when CRAG slot quota is full
  const doc = claudePackage('vm-cd13-deferred')
  doc.vm.kernel = 'crag-debian13'
  doc.vm.dataplane = ''
  doc.proxy = { kind: 'local' }
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root } },
    proxyPool: pool,
    accountQuota: {
      ensure() {},
      rebindToVm() {},
      ingestOAuthUsage() {},
      snapshot: () => ({ accounts: [] }),
      repo: { get: () => ({ unified: {} }), save() {} },
    },
    startSlotReady: async () => ({ ok: false, code: 'slot_limit_reached', error: 'CRAG 槽位额度不足' }),
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => doc,
  })
  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(response.status, 201, JSON.stringify(response.body))
  assert.equal(response.body.data.vm.kernel, 'crag-debian13')
  assert.equal(response.body.data.vm.dataplane, 'crag')
  assert.equal(response.body.data.vm.status, 'stopped')
  assert.equal(response.body.data.start_error, 'CRAG 槽位额度不足')
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-cd13-deferred.json'), 'utf8'))
  assert.equal(saved.kernel, 'crag-debian13')
  assert.equal(saved.dataplane, 'crag')
  assert.equal(saved.crag_kernel_version, 'v2')
  assert.equal(saved.status, 'stopped')
})

test('commitVmPackage persists slot_code/slot_seq and migrates legacy default names while keeping custom names', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-slotcode-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { commitVmPackage } = await import('../../src/lib/vm/vm-package.mjs')
  const { db, close } = await openTestDatabase({ prefix: 'vm_pkg_slot_reg' })
  t.after(async () => await close())
  const slotRegistry = createSlotIdentityRegistry({ db })

  const legacyDoc = claudePackage('vm-01')
  legacyDoc.vm.name = '01'
  legacyDoc.proxy = { kind: 'local' }
  const r1 = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage(legacyDoc),
    mode: 'create',
    proxyPool: pool,
    slotRegistry,
  })
  assert.equal(r1.ok, true, JSON.stringify(r1))
  const disk1 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8'))
  assert.equal(disk1.slot_code, 'vm-a-01')
  assert.equal(disk1.slot_seq, 1)
  assert.equal(disk1.name, 'vm-a-01')

  const customDoc = claudePackage('vm-02')
  customDoc.vm.name = '包内主号'
  customDoc.proxy = { kind: 'local' }
  const r2 = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage(customDoc),
    mode: 'create',
    proxyPool: pool,
    slotRegistry,
  })
  assert.equal(r2.ok, true, JSON.stringify(r2))
  const disk2 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-02.json'), 'utf8'))
  assert.equal(disk2.slot_code, 'vm-a-02')
  assert.equal(disk2.slot_seq, 2)
  assert.equal(disk2.name, '包内主号')

  // #2987: custom non-auto slot ID (`gpt-demo`) keeps explicit `name === id` across create and credential re-import
  const sameIdDoc = claudePackage('gpt-demo')
  sameIdDoc.vm.name = 'gpt-demo'
  sameIdDoc.proxy = { kind: 'local' }
  const r3 = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage(sameIdDoc),
    mode: 'create',
    proxyPool: pool,
    slotRegistry,
  })
  assert.equal(r3.ok, true, JSON.stringify(r3))
  const disk3 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'gpt-demo.json'), 'utf8'))
  assert.equal(disk3.slot_code, 'vm-a-03')
  assert.equal(disk3.name, 'gpt-demo')

  const reimportDoc = claudePackage('gpt-demo')
  delete reimportDoc.vm.name
  reimportDoc.proxy = { kind: 'local' }
  const r4 = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage(reimportDoc),
    mode: 'update',
    targetId: 'gpt-demo',
    proxyPool: pool,
    slotRegistry,
  })
  assert.equal(r4.ok, true, JSON.stringify(r4))
  const disk4 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'gpt-demo.json'), 'utf8'))
  assert.equal(disk4.name, 'gpt-demo')
})

test('codex package supports host service mode by default, allows explicit docker/kvm override, exports runtime_type, and rejects host for anthropic', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-codex-host-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pool = await makePool(t)

  // 1. Exported host codex slot keeps runtime_type=host and kernel=null
  const exportedHost = buildVmPackage({
    vm: {
      id: 'vm-c-host',
      name: 'vm-c-01',
      platform: 'openai',
      family: 'codex',
      runtime: { type: 'host' },
      kernel: null,
      timezone: 'America/Los_Angeles',
      locale: 'en_US.UTF-8',
    },
    proxy: { kind: 'local' },
    codexAccounts: [{ access_token: 'oa-a', refresh_token: 'oa-r', email: 'host@openai.example' }],
  })
  assert.equal(exportedHost.vm.runtime_type, 'host')
  assert.equal(exportedHost.vm.kernel, null)

  const hostRes = makeHandler(root, exportedHost, { pool })
  await hostRes.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(hostRes.response.status, 201, JSON.stringify(hostRes.response.body))
  const hostDisk = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-host.json'), 'utf8'))
  assert.equal(hostDisk.runtime?.type, 'host')
  assert.equal(hostDisk.kernel, null)
  assert.equal(hostDisk.machine, undefined)
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-c-host', 'machine-id')), false)
  assert.equal(fs.existsSync(path.join(root, 'data', 'computers', 'vm-c-host', 'computer-profile.json')), true)

  // 2. Explicit docker override on codex package creates docker slot with kernel & machine
  const dockerDoc = {
    ...exportedHost,
    runtime_type: 'docker',
    vm: { ...exportedHost.vm, id: 'vm-c-docker', runtime_type: 'docker', kernel: 'ubuntu-24.04' },
  }
  const dockerRes = makeHandler(root, dockerDoc, { pool })
  await dockerRes.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(dockerRes.response.status, 201, JSON.stringify(dockerRes.response.body))
  const dockerDisk = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-docker.json'), 'utf8'))
  assert.equal(dockerDisk.runtime?.type, 'docker')
  assert.equal(dockerDisk.kernel, 'ubuntu-24.04')
  assert.equal(dockerDisk.machine?.memory, '512m')

  // 3. Flat geo_* fields on bound proxy sync into host Codex computer-profile.json and timezone
  const geoProxy = pool.ensureSocks({ host: '198.51.100.77', port: 1080 })
  assert.equal(geoProxy.ok, true)
  const rawProxy = pool.state.proxies.find((p) => p.id === geoProxy.proxy.id)
  assert.ok(rawProxy)
  Object.assign(rawProxy, {
    geo_ip: '203.0.113.77',
    geo_country: 'Japan',
    geo_country_code: 'JP',
    geo_region: 'Tokyo',
    geo_city: 'Tokyo',
    geo_timezone: 'Asia/Tokyo',
  })
  const flatGeoDoc = {
    type: 'vm2api-vm-package',
    version: 1,
    vm: {
      id: 'vm-c-flat-geo',
      name: 'vm-c-flat-geo',
      platform: 'openai',
      family: 'codex',
    },
    proxy: { scheme: 'socks5', host: '198.51.100.77', port: 1080 },
    credential: {
      platform: 'openai',
      accounts: [{ access_token: 'oa-a2', refresh_token: 'oa-r2', email: 'geo@openai.example' }],
    },
  }
  const geoRes = makeHandler(root, flatGeoDoc, { pool })
  await geoRes.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(geoRes.response.status, 201, JSON.stringify(geoRes.response.body))
  const geoProfile = JSON.parse(
    fs.readFileSync(path.join(root, 'data', 'computers', 'vm-c-flat-geo', 'computer-profile.json'), 'utf8'),
  )
  assert.equal(geoProfile.egress?.request_ip_address, '203.0.113.77')
  assert.equal(geoProfile.egress?.geo?.iso3166, 'JP')
  assert.equal(geoProfile.egress?.geo?.timezone, 'Asia/Tokyo')
  const geoDisk = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-flat-geo.json'), 'utf8'))
  assert.equal(geoDisk.timezone, 'Asia/Tokyo')
  assert.equal(geoDisk.timezone_source, 'proxy_geo')

  // 4. Anthropic package rejects runtime_type=host
  const badClaude = claudePackage('vm-bad-host')
  badClaude.runtime_type = 'host'
  const parsedBad = parseVmPackage(badClaude)
  assert.equal(parsedBad.ok, false)
  assert.equal(parsedBad.error.code, 'invalid_runtime_type')
})

test('codex package create and online PUT write-back use ABI 2 shared credential import with env_generation and never write codex-credentials.json from Node', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-codex-sw-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pool = await makePool(t)
  const upserts = []
  const imports = []
  const codexKernelOps = {
    getCodexKernelMode: () => 'shared',
    upsertSharedCodexAccount: async (vm) => {
      const envGeneration = upserts.length + 10
      upserts.push({ id: vm.id, proxyHost: vm.proxy?.host || null, envGeneration })
      return {
        ok: true,
        mode: 'shared',
        ref: vm.id,
        envGeneration,
        socketPath: '/tmp/shared-pkg.sock',
        tokenPath: '/tmp/shared-pkg.token',
        token: 'tok',
      }
    },
    importCodexAccountCredential: async (_target, ref, payload) => {
      imports.push({ ref, env_generation: payload.env_generation, credential: payload.credential })
      return { ok: true, credential_generation: imports.length }
    },
  }

  // 1. POST /api/panel/vms/package (create) routes credentials through shared kernel import
  const createDoc = buildVmPackage({
    vm: {
      id: 'vm-c-sw',
      name: 'SW Pkg',
      platform: 'openai',
      family: 'codex',
      runtime: { type: 'host' },
      kernel: null,
    },
    proxy: { scheme: 'socks5', host: '198.51.100.31', port: 1080 },
    codexAccounts: [{ access_token: 'oa-create-at', refresh_token: 'oa-create-rt', email: 'create@openai.example' }],
  })
  const created = makeHandler(root, createDoc, { pool, codexKernelOps })
  await created.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(created.response.status, 201, JSON.stringify(created.response.body))
  assert.equal(upserts.length, 1)
  assert.equal(upserts[0].id, 'vm-c-sw')
  assert.equal(upserts[0].proxyHost, '198.51.100.31')
  assert.equal(imports.length, 1)
  assert.equal(imports[0].ref, 'vm-c-sw')
  assert.equal(imports[0].env_generation, 10)
  assert.equal(imports[0].credential.access_token, 'oa-create-at')
  assert.equal(imports[0].credential.refresh_token, 'oa-create-rt')
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-c-sw', 'codex-credentials.json')), false)

  // 2. Online PUT /api/panel/vms/:id/package write-back on a running slot keeps Rust as single writer
  const vmPath = path.join(root, 'vms', 'vm-c-sw.json')
  const onDisk = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  onDisk.status = 'running'
  fs.writeFileSync(vmPath, JSON.stringify(onDisk, null, 2))
  const credPath = path.join(root, 'vms', 'vm-c-sw', 'codex-credentials.json')
  fs.mkdirSync(path.dirname(credPath), { recursive: true })
  const sentinel = JSON.stringify({ accounts: [{ access_token: 'rust-owned-sentinel' }] })
  fs.writeFileSync(credPath, sentinel, 'utf8')

  const updateDoc = buildVmPackage({
    vm: {
      id: 'vm-c-sw',
      name: 'SW Pkg Updated',
      platform: 'openai',
      family: 'codex',
      runtime: { type: 'host' },
      kernel: null,
    },
    proxy: { scheme: 'socks5', host: '203.0.113.42', port: 1080 },
    codexAccounts: [{ access_token: 'oa-updated-at', refresh_token: 'oa-updated-rt', email: 'updated@openai.example' }],
  })
  const updated = makeHandler(root, updateDoc, { pool, codexKernelOps })
  await updated.handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/vms/vm-c-sw/package'))
  assert.equal(updated.response.status, 200, JSON.stringify(updated.response.body))
  assert.equal(upserts.length, 2)
  assert.equal(upserts[1].proxyHost, '203.0.113.42')
  assert.equal(imports.length, 2)
  assert.equal(imports[1].ref, 'vm-c-sw')
  assert.equal(imports[1].env_generation, 11)
  assert.equal(imports[1].credential.access_token, 'oa-updated-at')
  assert.equal(imports[1].credential.refresh_token, 'oa-updated-rt')
  assert.equal(imports[1].credential.email, 'updated@openai.example')
  // Node must NOT overwrite Rust's credential file on disk
  assert.equal(fs.readFileSync(credPath, 'utf8'), sentinel)
  const updatedVm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(updatedVm.codex?.email, 'updated@openai.example')
  assert.equal(updatedVm.codex?.has_access, true)
})
