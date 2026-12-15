import '../../../../test/fixtures/kin-computer-test-env.mjs'
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import {
  createIntegrationHandler,
  INTEGRATION_DELEGATED,
  INTEGRATION_TOKEN_ID,
} from '../../src/lib/admin/integration-routes.mjs'
import { IntegrationTokenStore } from '../../src/lib/admin/integration-tokens.mjs'
import { SupplierTagStore } from '../../src/lib/afo/supplier-tags.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { readWorkerCredentialFile, writeWorkerCredentialFile } from '../../src/lib/oauth/oauth-credentials.mjs'
import { readCodexAccounts } from '../../src/lib/vm/codex-slot.mjs'
import { isLocalEgressProxy } from '../../src/lib/vm/egress.mjs'
import { stopSharedCodexKernel } from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import {
  buildGeminiPackage,
  buildVmPackage,
  collectSlotComputerFiles,
  commitVmPackage,
  exportVmPackage,
  isGeminiPackageDoc,
  parseVmPackage,
  restoreSlotComputerFiles,
  VM_PACKAGE_VERSION,
} from '../../src/lib/vm/vm-package.mjs'
import {
  deriveSlotMachineProfile,
  ensureVmSlotMachineProfile,
  exportPortableSlotMachineProfile,
  restoreSlotMachineProfile,
} from '../../src/lib/identity/slot-machine-profile.mjs'
import { materializeUnifiedComputerIdentity } from '../../src/lib/identity/unified-identity.mjs'
import { buildRecreatedVmRecord } from '../../src/lib/vm/vm-recreate.mjs'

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
  assert.equal(got.response.body.data.version, 2)
  assert.equal(got.response.body.data.stateless, true)
  assert.equal(got.response.body.data.vm.id, undefined)
  assert.equal(got.response.body.data.account?.email, 'slot@example.com')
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

test('stateless v2 Docker/KVM Anthropic round-trip preserves email, subscription, HTTP proxy flags, fingerprint & sequential IDs', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-v2-round-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)

  const srcId = 'vm-07'
  const fpDir = path.join(root, 'vms', srcId, 'kvm', 'fingerprint')
  fs.mkdirSync(path.join(fpDir, 'system', 'etc', 'claude-code', 'managed-settings.d'), { recursive: true })
  fs.mkdirSync(path.join(fpDir, 'system', 'hardware'), { recursive: true })
  fs.mkdirSync(path.join(fpDir, 'runtime-etc'), { recursive: true })
  fs.writeFileSync(path.join(fpDir, 'identity.json'), JSON.stringify({ vm_id: srcId, hostname: 'ws-kvm-07' }))
  fs.writeFileSync(path.join(fpDir, 'hardware.json'), JSON.stringify({ mac: '52:54:00:aa:bb:07', cpu: 'EPYC' }))
  fs.writeFileSync(path.join(fpDir, 'qemu-smbios.args'), '-smbios type=1,serial=KVM-SER-07\n')
  fs.writeFileSync(path.join(fpDir, 'system', 'etc', 'os-release'), 'ID=debian\nVERSION_ID="13"\n')
  fs.writeFileSync(path.join(fpDir, 'system', 'etc', 'localtime'), Buffer.from([0x54, 0x5a, 0x69, 0x66, 0x00]))
  fs.writeFileSync(path.join(fpDir, 'runtime-etc', 'passwd'), 'kincli:x:10007:987::/home/kincli:/bin/bash\n')
  fs.writeFileSync(path.join(fpDir, 'stale.tmp'), 'skip-me')
  fs.writeFileSync(path.join(root, 'vms', srcId, 'machine-id'), '0123456789abcdef0123456789abcdef\n')

  const srcHome = path.join(root, 'vms', srcId, 'cli-home')
  fs.mkdirSync(path.join(srcHome, '.claude'), { recursive: true })
  fs.writeFileSync(
    path.join(srcHome, '.claude', 'credentials.json'),
    JSON.stringify({
      type: 'oauth',
      authScheme: 'authorization_bearer',
      claudeAiOauth: {
        accessToken: 'sk-ant-oat01-KVM-SRC',
        refreshToken: 'sk-ant-ort01-KVM-SRC',
        expiresAt: 1_900_000_000_000,
        accountUuid: 'acct-kvm-7',
        orgUuid: 'org-kvm-7',
        scopes: ['user:inference', 'user:profile'],
        subscriptionType: 'max',
        rateLimitTier: 'default_claude_max_20x',
      },
    }),
  )
  fs.writeFileSync(
    path.join(srcHome, '.claude.json'),
    JSON.stringify({
      userID: 'c'.repeat(64),
      hasCompletedOnboarding: true,
      firstStartTime: '2026-01-02T03:04:05.000Z',
      email: 'leak@example.com',
    }),
  )

  const ensuredProxy = pool.ensureSocks({
    scheme: 'http',
    host: '198.51.100.77',
    port: 8080,
    username: 'httpu',
    password: 'httpp',
  })
  assert.equal(ensuredProxy.ok, true)
  pool.update(ensuredProxy.proxy.id, { domain_forward: true, dns_disable_svcb_https: true })

  const srcMp = deriveSlotMachineProfile({
    accountUuid: 'acct-kvm-7',
    email: 'kvm7@example.com',
    osFamily: 'darwin',
    pepper: 'host-a-secret-pepper',
  })

  fs.writeFileSync(
    path.join(root, 'vms', `${srcId}.json`),
    JSON.stringify({
      id: srcId,
      name: 'vm-a-07',
      slot_code: 'vm-a-07',
      slot_seq: 7,
      platform: 'anthropic',
      family: 'claude',
      runtime: { type: 'kvm' },
      kernel: 'ubuntu-24.04',
      timezone: 'America/New_York',
      locale: 'en_US.UTF-8',
      status: 'stopped',
      schedulable: true,
      machine: { disk_serial: 'DSK-77', vcpus: 4, memory: 4096 },
      fingerprint: { username: 'kincli', guest_machine_id: '0123456789abcdef0123456789abcdef' },
      machine_profile_opt_in: true,
      machine_profile: srcMp,
      proxy: { id: ensuredProxy.proxy.id, scheme: 'http', host: '198.51.100.77', port: 8080 },
      claude: {
        email: 'kvm7@example.com',
        account_uuid: 'acct-kvm-7',
        org_uuid: 'org-kvm-7',
        mode: 'oauth',
        auth_scheme: 'authorization_bearer',
        subscription_type: 'max',
        rate_limit_tier: 'default_claude_max_20x',
        account_tier: 'max',
        account_tier_source: 'profile',
        oauth_registration: 'oauth',
        subscription_profile: { tier: 'max_20x' },
        subscription_expires_at: '2027-06-01T00:00:00Z',
      },
    }),
  )

  const exported = exportVmPackage(root, srcId, pool)
  assert.equal(exported.ok, true)
  const pkg = exported.package
  assert.equal(pkg.version, VM_PACKAGE_VERSION)
  assert.equal(pkg.stateless, true)
  assert.equal(pkg.vm.id, undefined)
  assert.equal(pkg.vm.slot_code, undefined)
  assert.equal(pkg.vm.name, null) // auto slot-code name stripped
  assert.equal(pkg.proxy.id, undefined)
  assert.equal(pkg.proxy.kind, 'http')
  assert.equal(pkg.proxy.domain_forward, true)
  assert.equal(pkg.proxy.dns_disable_svcb_https, true)
  assert.equal(pkg.account.email, 'kvm7@example.com')
  assert.equal(pkg.account.account_tier, 'max')
  assert.equal(pkg.credential.export.accounts[0].name, 'kvm7@example.com')
  assert.equal(pkg.environment.machine.mac, '52:54:00:aa:bb:07') // backfilled from hardware.json
  assert.equal(pkg.environment.machine_profile.account_key, undefined) // stripped!
  assert.equal(pkg.environment.machine_profile.device_id, srcMp.device_id)
  assert.equal(pkg.environment.computer_files['runtime-etc/passwd'], undefined)
  assert.equal(pkg.environment.computer_files['system/etc/localtime'], undefined)
  assert.equal(pkg.environment.computer_files['stale.tmp'], undefined)
  assert.equal(JSON.parse(pkg.environment.computer_files['identity.json']).vm_id, undefined)
  assert.equal(pkg.environment.claude_profile.email, undefined)
  assert.equal(pkg.environment.claude_profile.firstStartTime, '2026-01-02T03:04:05.000Z')

  // Import into a brand-new host root + fresh proxy pool with sequential IDs vm-01, vm-02
  const destRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-v2-dest-'))
  t.after(() => fs.rmSync(destRoot, { recursive: true, force: true }))
  const destPool = await makePool(t)

  const h1 = makeHandler(destRoot, pkg, { pool: destPool })
  await h1.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(h1.response.status, 201, JSON.stringify(h1.response.body))
  assert.equal(h1.response.body.data.vm.id, 'vm-01')
  assert.equal(h1.response.body.data.fingerprint_preserved, true)
  assert.equal(h1.response.body.data.proxy_created, true)

  const vm01 = JSON.parse(fs.readFileSync(path.join(destRoot, 'vms', 'vm-01.json'), 'utf8'))
  assert.equal(vm01.runtime.type, 'kvm')
  assert.equal(vm01.claude.email, 'kvm7@example.com')
  assert.equal(vm01.claude.subscription_type, 'max')
  assert.equal(vm01.claude.rate_limit_tier, 'default_claude_max_20x')
  assert.equal(vm01.claude.account_tier, 'max')
  assert.equal(vm01.claude.account_tier_source, 'profile')
  assert.deepEqual(vm01.claude.subscription_profile, { tier: 'max_20x' })
  assert.equal(vm01.claude.subscription_expires_at, '2027-06-01T00:00:00Z')
  assert.equal(vm01.machine.mac, '52:54:00:aa:bb:07')
  assert.equal(vm01.machine.disk_serial, 'DSK-77')
  assert.equal(vm01.machine_profile.device_id, srcMp.device_id)
  assert.equal(vm01.machine_profile.cwd_seed, srcMp.cwd_seed)
  assert.equal(vm01.machine_profile.os_family, 'darwin')
  assert.equal(vm01.fingerprint.username, 'kincli')
  assert.equal(
    fs.readFileSync(path.join(destRoot, 'vms', 'vm-01', 'kvm', 'fingerprint', 'qemu-smbios.args'), 'utf8'),
    '-smbios type=1,serial=KVM-SER-07\n',
  )
  assert.equal(
    fs.readFileSync(path.join(destRoot, 'vms', 'vm-01', 'machine-id'), 'utf8').trim(),
    '0123456789abcdef0123456789abcdef',
  )
  // Email MUST remain stripped inside VM's on-disk credentials.json
  const diskCred = JSON.parse(
    fs.readFileSync(path.join(destRoot, 'vms', 'vm-01', 'cli-home', '.claude', 'credentials.json'), 'utf8'),
  )
  assert.equal(diskCred.claudeAiOauth.email, undefined)
  assert.equal(diskCred.claudeAiOauth.emailAddress, undefined)
  // HTTP proxy flags preserved
  const destPx = destPool.getProxyByIdWithAuth(vm01.proxy.id)
  assert.equal(destPx.scheme, 'http')
  assert.equal(destPx.domain_forward, true)
  assert.equal(destPx.dns_disable_svcb_https, true)

  // Importing the same stateless package again allocates sequential vm-02
  const h2 = makeHandler(destRoot, pkg, { pool: destPool })
  await h2.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(h2.response.status, 201, JSON.stringify(h2.response.body))
  assert.equal(h2.response.body.data.vm.id, 'vm-02')
  assert.equal(h2.response.body.data.renamed_from, null)
})

test('cross-host machine_profile re-binds account_key to target pepper and still detects account swap', () => {
  const hostAProfile = deriveSlotMachineProfile({
    accountUuid: 'acct-cross-1',
    email: 'alice@example.com',
    osFamily: 'win32',
    pepper: 'pepper-host-A',
  })
  const portable = exportPortableSlotMachineProfile(hostAProfile)
  assert.equal(portable.account_key, undefined)

  const restored = restoreSlotMachineProfile(
    portable,
    { accountUuid: 'acct-cross-1', email: 'alice@example.com' },
    { pepper: 'pepper-host-B' },
  )
  assert.ok(restored)
  assert.equal(restored.device_id, hostAProfile.device_id)
  assert.equal(restored.cwd_seed, hostAProfile.cwd_seed)
  assert.equal(restored.git_persona.feistel_seed, hostAProfile.git_persona.feistel_seed)
  assert.notEqual(restored.account_key, hostAProfile.account_key)

  const vm = { id: 'vm-01', machine_profile_opt_in: true, machine_profile: restored, fingerprint: {} }
  const sameAccount = ensureVmSlotMachineProfile(
    vm,
    { accountUuid: 'acct-cross-1', email: 'alice@example.com' },
    { pepper: 'pepper-host-B' },
  )
  assert.equal(sameAccount.changed, false)
  assert.equal(sameAccount.accountChanged, false)
  assert.equal(sameAccount.profile.device_id, hostAProfile.device_id)

  const swapped = ensureVmSlotMachineProfile(
    vm,
    { accountUuid: 'acct-cross-2', email: 'bob@example.com' },
    { pepper: 'pepper-host-B' },
  )
  assert.equal(swapped.changed, true)
  assert.equal(swapped.accountChanged, true)
  assert.notEqual(swapped.profile.device_id, hostAProfile.device_id)
})

test('host Codex stateless v2 round-trip preserves installation_id & system_files without env_id/seed_id', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-codex-v2-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const prevMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  t.after(() => {
    if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = prevMock
  })

  const v1 = buildVmPackage({
    vm: {
      id: 'vm-c-src',
      name: 'My Codex',
      platform: 'openai',
      family: 'codex',
      runtime: { type: 'host' },
      kernel: null,
    },
    proxy: { kind: 'local' },
    codexAccounts: [{ access_token: 'oa-1', refresh_token: 'or-1', email: 'codex@example.com' }],
  })
  const c1 = makeHandler(root, v1, { pool })
  await c1.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(c1.response.status, 201, JSON.stringify(c1.response.body))
  const srcVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-src.json'), 'utf8'))
  const srcInstallId = srcVm.device_id
  assert.ok(srcInstallId)

  const exp = exportVmPackage(root, 'vm-c-src', pool)
  assert.equal(exp.ok, true)
  assert.equal(exp.package.version, 2)
  assert.equal(exp.package.stateless, true)
  assert.equal(exp.package.vm.id, undefined)
  assert.equal(exp.package.vm.name, 'My Codex')
  assert.equal(exp.package.environment.computer_profile.env_id, undefined)
  assert.equal(exp.package.environment.computer_profile.seed_id, undefined)
  assert.equal(exp.package.environment.computer_profile.device.installation_id, srcInstallId)

  const c2 = makeHandler(root, exp.package, { pool })
  await c2.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(c2.response.status, 201, JSON.stringify(c2.response.body))
  assert.equal(c2.response.body.data.fingerprint_preserved, true)
  const dstId = c2.response.body.data.vm.id
  assert.notEqual(dstId, 'vm-c-src')
  const dstVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${dstId}.json`), 'utf8'))
  assert.equal(dstVm.device_id, srcInstallId)
  const dstProfile = JSON.parse(
    fs.readFileSync(path.join(root, 'data', 'computers', dstId, 'computer-profile.json'), 'utf8'),
  )
  assert.equal(dstProfile.env_id, dstId)
  assert.equal(dstProfile.seed_id, undefined)
  assert.equal(dstProfile.device.installation_id, srcInstallId)
})

test('parseVmPackage security anti-cases reject single-rule violations fail-closed', (t) => {
  const baseV2 = () => ({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker', kernel: 'ubuntu-24.04' },
    proxy: { kind: 'local' },
    credential: {
      platform: 'anthropic',
      claudeAiOauth: { accessToken: 'sk-ant-oat01-OK', refreshToken: 'sk-ant-ort01-OK' },
    },
  })
  assert.equal(parseVmPackage(baseV2()).ok, true)

  // Path traversal
  const pTrav = { ...baseV2(), environment: { computer_files: { '../escape': 'x' } } }
  assert.equal(parseVmPackage(pTrav).ok, false)

  // Absolute path
  const pAbs = { ...baseV2(), environment: { computer_files: { '/etc/passwd': 'x' } } }
  assert.equal(parseVmPackage(pAbs).ok, false)

  // Protected runtime-etc path
  const pProt = { ...baseV2(), environment: { computer_files: { 'runtime-etc/passwd': 'x' } } }
  assert.equal(parseVmPackage(pProt).ok, false)

  // Oversized file (> 64 KiB)
  const pBig = { ...baseV2(), environment: { computer_files: { 'big.txt': 'a'.repeat(65 * 1024) } } }
  assert.equal(parseVmPackage(pBig).ok, false)

  // Invalid base64
  const pB64 = {
    ...baseV2(),
    environment: { computer_files: { 'bin.dat': { encoding: 'base64', data: '!!!not-b64!!' } } },
  }
  assert.equal(parseVmPackage(pB64).ok, false)

  // Invalid os_family
  const pOs = {
    ...baseV2(),
    environment: { machine_profile: { os_family: 'solaris', device_id: 'a'.repeat(64), machine_home: '/home/u' } },
  }
  assert.equal(parseVmPackage(pOs).ok, false)

  // Invalid device_id
  const pDev = {
    ...baseV2(),
    environment: { machine_profile: { os_family: 'linux', device_id: 'short', machine_home: '/home/u' } },
  }
  assert.equal(parseVmPackage(pDev).ok, false)

  // Gemini local proxy rejected
  const pGemLocal = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'gemini', family: 'gemini', auth_method: 'oauth' },
    proxy: { kind: 'local' },
    credential: null,
  }
  assert.equal(parseVmPackage(pGemLocal).ok, false)

  // Cross-platform mismatch
  const pCross = {
    ...baseV2(),
    credential: { platform: 'gemini', auth_method: 'api_key', api_key: 'AIzaSyTestKey1234567890' },
  }
  assert.equal(parseVmPackage(pCross).error.code, 'credential_kind_mismatch')

  // Symlink skipped on collect & rejected on restore
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-sym-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const target = path.join(tmp, 'secret.txt')
  fs.writeFileSync(target, 'top-secret')
  const fpSrc = path.join(tmp, 'src', 'kvm', 'fingerprint')
  fs.mkdirSync(fpSrc, { recursive: true })
  fs.writeFileSync(path.join(fpSrc, 'ok.txt'), 'hello')
  try {
    fs.symlinkSync(target, path.join(fpSrc, 'link.txt'))
    const collected = collectSlotComputerFiles(fpSrc)
    assert.deepEqual(collected, { 'ok.txt': 'hello' })

    const fpDst = path.join(tmp, 'dst', 'kvm', 'fingerprint')
    fs.mkdirSync(fpDst, { recursive: true })
    fs.symlinkSync(target, path.join(fpDst, 'evil.txt'))
    assert.throws(() => restoreSlotComputerFiles(fpDst, { 'evil.txt': 'overwrite' }), /symlink/i)
  } catch (err) {
    if (err?.code !== 'EPERM') throw err
  }
})

test('PUT /api/panel/vms/:id/package rejects Gemini package with 409', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-put-gem-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const created = makeHandler(root, claudePackage('vm-claude'), { pool })
  await created.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(created.response.status, 201)

  const gemPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'gemini', family: 'gemini', auth_method: 'oauth' },
    proxy: { kind: 'socks5', host: '203.0.113.10', port: 1080 },
    credential: null,
  }
  const putRes = makeHandler(root, gemPkg, { pool })
  await putRes.handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/vms/vm-claude/package'))
  assert.equal(putRes.response.status, 409)
  assert.equal(putRes.response.body.error.code, 'credential_kind_mismatch')
})

test('external integration POST /vms/package forces stateless sequential IDs and stamps integration_token_id', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-int-seq-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)

  const v1WithId = claudePackage('vm-99')
  const h1 = makeHandler(root, v1WithId, { pool })
  await h1.handlePanel(
    { method: 'POST', [INTEGRATION_DELEGATED]: true, [INTEGRATION_TOKEN_ID]: 'tok_ext_1' },
    {},
    new URL('http://localhost/api/panel/vms/package'),
  )
  assert.equal(h1.response.status, 201, JSON.stringify(h1.response.body))
  assert.equal(h1.response.body.data.vm.id, 'vm-01')
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-99.json')), false)
  const disk1 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8'))
  assert.equal(disk1.integration_token_id, 'tok_ext_1')

  const h2 = makeHandler(root, v1WithId, { pool })
  await h2.handlePanel(
    { method: 'POST', [INTEGRATION_DELEGATED]: true, [INTEGRATION_TOKEN_ID]: 'tok_ext_2' },
    {},
    new URL('http://localhost/api/panel/vms/package'),
  )
  assert.equal(h2.response.status, 201, JSON.stringify(h2.response.body))
  assert.equal(h2.response.body.data.vm.id, 'vm-02')
  const disk2 = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-02.json'), 'utf8'))
  assert.equal(disk2.integration_token_id, 'tok_ext_2')
})

test('POST /api/panel/vms/package rejects Gemini package for non-admin with 403', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-gem-acl-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)
  const gemPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'gemini', family: 'gemini', auth_method: 'oauth' },
    proxy: { kind: 'socks5', host: '203.0.113.10', port: 1080 },
    credential: null,
  }
  const userH = makeHandler(root, gemPkg, { pool, role: 'user' })
  await userH.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(userH.response.status, 403)
})

test('regression: apikey base_url, claudeAiOauth build, base64 vm_id strip, 32-hex machine-id, custom pepper, PUT swap/404, immutability & partial env', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-reg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pool = await makePool(t)

  // 1. Custom Anthropic apikey base_url round-trips through readWorkerCredentialFile & exportVmPackage
  const keyHome = path.join(root, 'vms', 'vm-key', 'cli-home')
  writeWorkerCredentialFile(keyHome, {
    type: 'apikey',
    api_key: 'sk-ant-api03-CUSTOMURL12345',
    base_url: 'https://relay.example.com/v1',
  })
  assert.equal(readWorkerCredentialFile(keyHome)?.base_url, 'https://relay.example.com/v1')
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-key.json'),
    JSON.stringify({
      id: 'vm-key',
      platform: 'anthropic',
      family: 'claude',
      claude: { mode: 'apikey', email: 'k@example.com' },
    }),
  )
  const expKey = exportVmPackage(root, 'vm-key', pool)
  assert.equal(expKey.ok, true)
  assert.equal(expKey.package.account.base_url, 'https://relay.example.com/v1')
  assert.equal(expKey.package.credential.export.accounts[0].credentials.base_url, 'https://relay.example.com/v1')

  // 2. buildVmPackage unwraps direct claudeAiOauth shape
  const directPkg = buildVmPackage({
    vm: { platform: 'anthropic', family: 'claude' },
    claudeCred: {
      claudeAiOauth: {
        accessToken: 'sk-ant-oat01-DIRECT',
        refreshToken: 'sk-ant-ort01-DIRECT',
        subscriptionType: 'max',
      },
      email: 'direct@example.com',
    },
    stateless: true,
  })
  assert.equal(directPkg.credential?.export?.accounts?.[0]?.credentials?.access_token, 'sk-ant-oat01-DIRECT')
  assert.equal(directPkg.account?.email, 'direct@example.com')

  // 3. Base64-encoded identity.json strips vm_id; 64-hex guest_machine_id & Gemini concurrency > 64 rejected
  const b64Id = Buffer.from(JSON.stringify({ vm_id: 'vm-99', hostname: 'ws-b64' }), 'utf8').toString('base64')
  const parsedB64 = parseVmPackage({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude' },
    environment: { computer_files: { 'identity.json': { encoding: 'base64', data: b64Id } } },
  })
  assert.equal(parsedB64.ok, true)
  const b64FpDir = path.join(root, 'tmp-b64', 'kvm', 'fingerprint')
  restoreSlotComputerFiles(b64FpDir, parsedB64.value.environment.computer_files)
  assert.equal(JSON.parse(fs.readFileSync(path.join(b64FpDir, 'identity.json'), 'utf8')).vm_id, undefined)

  assert.equal(
    parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      environment: { guest_machine_id: 'a'.repeat(64) },
    }).ok,
    false,
  )
  assert.equal(
    parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'gemini', family: 'gemini', auth_method: 'oauth', max_concurrency: 100 },
    }).ok,
    false,
  )
  const gemAutoName = buildGeminiPackage({
    env: { id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', name: 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb' },
  })
  assert.equal(gemAutoName.vm.name, null)

  // Cross-platform Anthropic package carrying Gemini cred is NOT misrouted as a Gemini package
  const badCross = {
    type: 'vm2api-vm-package',
    version: 2,
    vm: { platform: 'anthropic', family: 'claude' },
    credential: { platform: 'gemini', auth_method: 'api_key', api_key: 'AIzaSyTestKey1234567890' },
  }
  assert.equal(isGeminiPackageDoc(badCross), false)
  const crossCommit = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage(badCross),
    mode: 'create',
    proxyPool: pool,
  })
  assert.equal(crossCommit.status, 409)

  // 4. Custom machineProfileOptions.pepper preserved through persistOauthToVm
  const srcMp = deriveSlotMachineProfile({
    accountUuid: 'acct-pep',
    email: 'pep@example.com',
    osFamily: 'darwin',
    pepper: 'pepper-host-A',
  })
  const portableMp = { ...srcMp }
  delete portableMp.account_key
  const pepParsed = parseVmPackage({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
    account: {
      email: 'pep@example.com',
      account_uuid: 'acct-pep',
      account_tier: 'max',
      account_tier_source: 'profile',
    },
    proxy: { kind: 'local' },
    environment: { machine_profile: portableMp },
    credential: {
      platform: 'anthropic',
      claudeAiOauth: {
        accessToken: 'sk-ant-oat01-PEP',
        refreshToken: 'sk-ant-ort01-PEP',
        accountUuid: 'acct-pep',
        orgUuid: 'org-old',
        subscriptionType: 'max',
      },
    },
  })
  const pepRes = await commitVmPackage({
    projectRoot: root,
    parsed: pepParsed,
    mode: 'create',
    proxyPool: pool,
    machineProfileOptions: { pepper: 'pepper-host-B' },
  })
  assert.equal(pepRes.ok, true)
  assert.equal(pepRes.vm.machine_profile.device_id, srcMp.device_id)
  assert.equal(pepRes.vm.machine_profile.os_family, 'darwin')

  // 5. PUT with nonexistent proxy_id returns 404 WITHOUT mutating existing vm.json
  const vmPath = path.join(root, 'vms', `${pepRes.vm.id}.json`)
  const beforeDisk = fs.readFileSync(vmPath, 'utf8')
  const missProxy = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', note: 'should-not-write' },
    }),
    mode: 'update',
    targetId: pepRes.vm.id,
    proxyPool: pool,
    proxyIdOverride: 'px-does-not-exist',
  })
  assert.equal(missProxy.status, 404)
  assert.equal(fs.readFileSync(vmPath, 'utf8'), beforeDisk)

  // 6. PUT account swap to new email without uuid clears stale account_uuid/org_uuid/max tier
  const swapRes = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      account: { email: 'new@example.com' },
      proxy: { kind: 'local' },
      credential: {
        platform: 'anthropic',
        claudeAiOauth: { accessToken: 'sk-ant-oat01-NEW', refreshToken: 'sk-ant-ort01-NEW' },
      },
    }),
    mode: 'update',
    targetId: pepRes.vm.id,
    proxyPool: pool,
  })
  assert.equal(swapRes.ok, true)
  assert.equal(swapRes.vm.claude.email, 'new@example.com')
  assert.equal(swapRes.vm.claude.account_uuid, undefined)
  assert.equal(swapRes.vm.claude.org_uuid, undefined)
  assert.notEqual(swapRes.vm.claude.account_tier, 'max')
  const swappedHome = path.join(root, 'vms', pepRes.vm.id, 'cli-home')
  const swappedCredDisk = JSON.parse(fs.readFileSync(path.join(swappedHome, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(swappedCredDisk.claudeAiOauth?.subscriptionType, undefined)
  for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
    const profileDisk = JSON.parse(fs.readFileSync(path.join(swappedHome, rel), 'utf8'))
    assert.equal(profileDisk.oauthAccount, undefined)
  }

  // 7. Partial environment (only machine spec) still generates base fingerprint; parsed.value not mutated
  const partialParsed = parseVmPackage({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker', seed_policy: { enabled: true } },
    proxy: { kind: 'local' },
    environment: { machine: { vcpus: 4, memory: 4096 } },
  })
  const snapshotBefore = JSON.stringify(partialParsed.value)
  const partialRes = await commitVmPackage({
    projectRoot: root,
    parsed: partialParsed,
    mode: 'create',
    proxyPool: pool,
    owner: { role: 'user', userId: 'u1' },
  })
  assert.equal(JSON.stringify(partialParsed.value), snapshotBefore)
  assert.equal(partialRes.status, 403) // user cannot bind local proxy
  const partialAdmin = await commitVmPackage({
    projectRoot: root,
    parsed: partialParsed,
    mode: 'create',
    proxyPool: pool,
  })
  assert.equal(partialAdmin.ok, true)
  assert.ok(partialAdmin.vm.fingerprint?.hostname)
  assert.equal(partialAdmin.vm.machine_profile_opt_in, true)
})

test('regression: POST /vms/package forwards Gemini via integration, handles flat supplier fields, auto_allocate_proxy, concurrency & 413', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-fwd-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const { db, close } = await openTestDatabase({ prefix: 'vm_pkg_fwd' })
  const pool = new ProxyPool({ db })
  pool.detectGeo = async () => ({
    ok: true,
    geo: { ip: '198.51.100.40', timezone: 'America/Los_Angeles', country: 'US', country_code: 'US' },
  })
  t.after(async () => {
    pool.stopScheduler()
    await close()
  })

  const px = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.40', port: 1080 })
  let seq = 0
  const slots = new Map()
  const slotRegistry = {
    ensureSlot({ rawId, provider }) {
      if (!slots.has(rawId)) {
        seq += 1
        const prefix = provider === 'gemini' ? 'g-' : 'vm-a-'
        slots.set(rawId, { slot_code: `${prefix}${String(seq).padStart(2, '0')}`, slot_seq: seq })
      }
      return slots.get(rawId)
    },
    resolveSlotIdentity: (id) => slots.get(id) || null,
    syncSlotMetadata() {},
  }
  const envs = []
  const notified = []
  const supplierTagStore = new SupplierTagStore({ db })
  const panelHandler = createPanelHandler({
    cfg: { paths: { project: root }, base_url: 'http://127.0.0.1' },
    routingConfig: {},
    proxyPool: pool,
    slotRegistry,
    supplierTagStore,
    packageImportBringUp: false,
    apiKeyStore: { db },
    schedulerRuntime: {
      syncConfigNow: async (reason) => {
        notified.push(reason)
      },
    },
    callGeminiHost: async (op, payload) => {
      if (op === 'list') return { environments: envs }
      if (op === 'create') {
        const e = {
          id: payload.id,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_method: payload.auth_method || 'oauth',
          auth_state: 'authorized',
          computer_profile: payload.computer_profile,
          account: { email: payload.oauth_account?.principal_email || null },
        }
        envs.push(e)
        return e
      }
      return {}
    },
    requireAuth: async () => true,
    json: (res, status, body) => {
      res._out = { status, body }
    },
    readBody: async (req) => {
      if (req._tooLarge) throw Object.assign(new Error('too large'), { status: 413, code: 'payload_too_large' })
      return req.body
    },
  })

  const settingsMap = new Map()
  const tokenStore = new IntegrationTokenStore({
    settings: { get: (k) => settingsMap.get(k) ?? null, set: (k, v) => settingsMap.set(k, v) },
    hashSecret: 'fwd-secret',
    env: {},
  })
  const noProxyTok = tokenStore.createToken({ name: 'np', scopes: ['vms:write', 'credentials:write'] })
  const results = []
  const intHandler = createIntegrationHandler({
    tokenStore,
    handlePanel: panelHandler,
    json: (_r, status, body) => results.push({ status, body }),
    readBody: async (req) => req.body,
  })

  // Integration POST /vms/package forwards Gemini with proxy_id override (no proxies:write needed)
  const gemPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'gemini', family: 'gemini', auth_method: 'oauth' },
    account: { email: 'gem-fwd@gmail.com' },
    proxy: { kind: 'socks5', host: '198.51.100.99', port: 1080, username: 'u', password: 'secret' },
    environment: {
      runtime_type: 'host',
      computer_profile: {
        schema_version: 1,
        provider: 'gemini',
        platform: 'windows',
        device: {
          hostname: 'WIN-FWD',
          installation_id: '11111111-2222-4333-8444-555555555555',
          machine_id: 'b'.repeat(32),
        },
      },
    },
    credential: { platform: 'gemini', auth_method: 'oauth', data: { refresh_token: '1//06TestGemFwd_123' } },
  }
  const gemReq = {
    method: 'POST',
    socket: { remoteAddress: '127.0.0.1' },
    headers: { authorization: `Bearer ${noProxyTok.token}` },
    body: { package: gemPkg, proxy_id: px.proxy.id },
  }
  await intHandler(gemReq, { setHeader() {} }, new URL('http://127.0.0.1/api/integration/v1/vms/package'))
  assert.equal(results.at(-1).status, 201, JSON.stringify(results.at(-1).body))
  assert.equal(results.at(-1).body.data.platform, 'gemini')
  assert.equal(results.at(-1).body.data.environment.slot_code, 'g-01')
  assert.equal(gemReq._integrationReadBody, undefined)
  assert.ok(notified.includes('gemini:POST:/api/panel/gemini/package'))

  // Flat supplier_email/supplier_tier validated on Anthropic import (requires supplier_id or owner fallback)
  const anthPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
    proxy: null,
  }
  const supBadRes = { setHeader() {} }
  await panelHandler(
    {
      method: 'POST',
      panelRole: 'admin',
      panelUser: 'admin',
      apiKeyKind: 'master',
      body: { package: anthPkg, supplier_email: { invalid: true } },
    },
    supBadRes,
    new URL('http://127.0.0.1/api/panel/vms/package'),
  )
  assert.equal(supBadRes._out.status, 400)

  // Anthropic auto_allocate_proxy: true allocates pool proxy and saves flat supplier_id/supplier_email
  const supOkRes = { setHeader() {} }
  await panelHandler(
    {
      method: 'POST',
      panelRole: 'admin',
      panelUser: 'admin',
      apiKeyKind: 'master',
      body: { package: anthPkg, auto_allocate_proxy: true, supplier_id: 'sup-1', supplier_email: 'sup@example.com' },
    },
    supOkRes,
    new URL('http://127.0.0.1/api/panel/vms/package'),
  )
  assert.equal(supOkRes._out.status, 201)
  const createdId = supOkRes._out.body.data.vm.id
  assert.equal(supOkRes._out.body.data.vm.proxy?.id, px.proxy.id)
  assert.equal(supplierTagStore.get('vm', createdId)?.supplier_email, 'sup@example.com')

  // Concurrent integration imports allocate distinct sequential VM IDs
  const concStart = results.length
  const localAnth = { ...anthPkg, proxy: { kind: 'local' } }
  await Promise.all([
    intHandler(
      {
        method: 'POST',
        socket: { remoteAddress: '127.0.0.1' },
        headers: { authorization: `Bearer ${noProxyTok.token}` },
        body: localAnth,
      },
      { setHeader() {} },
      new URL('http://127.0.0.1/api/integration/v1/vms/package'),
    ),
    intHandler(
      {
        method: 'POST',
        socket: { remoteAddress: '127.0.0.1' },
        headers: { authorization: `Bearer ${noProxyTok.token}` },
        body: localAnth,
      },
      { setHeader() {} },
      new URL('http://127.0.0.1/api/integration/v1/vms/package'),
    ),
  ])
  const concOuts = results.slice(concStart)
  assert.equal(concOuts.length, 2)
  assert.equal(concOuts[0].status, 201)
  assert.equal(concOuts[1].status, 201)
  assert.notEqual(concOuts[0].body.data.vm.id, concOuts[1].body.data.vm.id)

  // 413 payload_too_large is preserved instead of flattened to 400
  const bigRes = { setHeader() {} }
  await panelHandler(
    { method: 'POST', panelRole: 'admin', panelUser: 'admin', apiKeyKind: 'master', _tooLarge: true },
    bigRes,
    new URL('http://127.0.0.1/api/panel/vms/package'),
  )
  assert.equal(bigRes._out.status, 413)
})

test('vm package export and create default unset slot weight to 10 while preserving explicit weight 1', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-weight-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  const exportedDefault = buildVmPackage({
    vm: {
      id: 'vm-c-def-w',
      name: 'Default Weight',
      platform: 'openai',
      family: 'codex',
      runtime: { type: 'host' },
      policy: {},
    },
  })
  assert.equal(exportedDefault.vm.policy.weight, 10)

  const exportedOne = buildVmPackage({
    vm: {
      id: 'vm-one-w',
      name: 'Explicit One',
      platform: 'anthropic',
      family: 'claude',
      policy: { weight: 1 },
    },
  })
  assert.equal(exportedOne.vm.policy.weight, 1)

  const strippedDoc = structuredClone(exportedDefault)
  delete strippedDoc.vm.policy.weight
  const parsed = parseVmPackage(strippedDoc)
  assert.equal(parsed.ok, true, JSON.stringify(parsed))
  const committed = await commitVmPackage({
    projectRoot: root,
    parsed,
    mode: 'create',
    proxyPool: { unbindVm: async () => null },
    bringUp: false,
  })
  assert.equal(committed.ok, true, JSON.stringify(committed))
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${committed.vm.id}.json`), 'utf8'))
  assert.equal(saved.policy.weight, 10)
})

test('regression: platform parity, /vms/import metadata account, umask 077 modes, reseed_nonce, PUT swap/rollback & proxy override', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-7fix-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pool = await makePool(t)
  pool.detectGeo = async () => ({
    ok: true,
    geo: { ip: '198.51.100.52', timezone: 'America/Los_Angeles', country: 'US', country_code: 'US' },
  })
  const px1 = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.51', port: 1080 }).proxy
  const px2 = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.52', port: 1080 }).proxy
  const pxFull = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.53', port: 1080 }).proxy
  const limit = pool.bindLimit()
  for (let i = 0; i < limit; i++) {
    assert.equal(pool.bind(pxFull.id, `vm-blocker-${i}`).ok, true)
  }

  // 1. Platform determination parity & conflict 409 (non-admin gets 409, not 403)
  const inferredGem = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { auth_method: 'api_key' },
    proxy: { kind: 'socks5', host: '198.51.100.60', port: 1080 },
    credential: { platform: 'gemini', auth_method: 'api_key', api_key: 'AIzaSyTestInferredKey123456' },
  }
  assert.equal(isGeminiPackageDoc(inferredGem), true)
  const parsedInferredGem = parseVmPackage(inferredGem)
  assert.equal(parsedInferredGem.ok, true)
  assert.equal(parsedInferredGem.value.gemini, true)
  assert.equal(parsedInferredGem.value.platform, 'gemini')
  assert.equal(isGeminiPackageDoc({ type: 'vm2api-vm-package', version: 2, credential: { platform: 'gemini' } }), false)

  for (const vmPair of [
    { platform: 'anthropic', family: 'gemini' },
    { platform: 'gemini', family: 'claude' },
    { platform: 'anthropic', family: 'codex' },
    { platform: 'openai', family: 'claude' },
  ]) {
    const conflictDoc = { type: 'vm2api-vm-package', version: 2, stateless: true, vm: vmPair }
    assert.equal(isGeminiPackageDoc(conflictDoc), false)
    const parsedConflict = parseVmPackage(conflictDoc)
    assert.equal(parsedConflict.ok, false)
    assert.equal(parsedConflict.error.code, 'credential_kind_mismatch')
  }
  // Admin POST with conflicting vm.platform/vm.family returns 409 directly without forwarding to Gemini
  const adminConflict = makeHandler(
    root,
    { type: 'vm2api-vm-package', version: 2, stateless: true, vm: { platform: 'anthropic', family: 'gemini' } },
    { pool, role: 'admin' },
  )
  await adminConflict.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(adminConflict.response.status, 409)
  assert.equal(adminConflict.response.body.error.code, 'credential_kind_mismatch')
  assert.match(adminConflict.response.body.error.message, /vm\.platform 与 vm\.family 冲突/)

  // Admin POST with omitted vm.platform/vm.family + credential.platform === 'gemini' forwards to Gemini route cleanly
  let forwardedGeminiCreate = null
  const gemFwdPanel = createPanelHandler({
    cfg: { paths: { project: root }, base_url: 'http://127.0.0.1' },
    routingConfig: {},
    proxyPool: pool,
    packageImportBringUp: false,
    callGeminiHost: async (op, payload) => {
      if (op === 'list') return { environments: [] }
      if (op === 'create') {
        forwardedGeminiCreate = payload
        return {
          id: payload.id || 'gemini-inferred-0001',
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_method: payload.auth_method || 'api_key',
          auth_state: 'authorized',
          computer_profile: payload.computer_profile || null,
          account: {},
        }
      }
      return {}
    },
    requireAuth: async (req) => {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json: (res, status, body) => {
      res._out = { status, body }
    },
    readBody: async (req) => req.body,
  })
  const inferredGemRes = { setHeader() {} }
  await gemFwdPanel(
    { method: 'POST', body: { package: inferredGem, proxy_id: px2.id } },
    inferredGemRes,
    new URL('http://localhost/api/panel/vms/package'),
  )
  assert.equal(inferredGemRes._out.status, 201, JSON.stringify(inferredGemRes._out.body))
  assert.equal(inferredGemRes._out.body.data.platform, 'gemini')
  assert.equal(forwardedGeminiCreate?.auth_method, 'api_key')

  // 6. machine_profile reseed_nonce synced into vm.profile_reseed_nonce on create & PUT
  const mpWithNonce = deriveSlotMachineProfile({
    accountUuid: 'acct-nonce-1',
    email: 'nonce@example.com',
    osFamily: 'linux',
    reseedNonce: 'gen-3-deadbeef',
    pepper: 'pep-nonce',
  })
  const createdAnth = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      stateless: true,
      vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker', note: 'orig-note' },
      account: { email: 'nonce@example.com', account_uuid: 'acct-nonce-1', subscription_type: 'max' },
      proxy: null,
      environment: {
        machine_profile: exportPortableSlotMachineProfile(mpWithNonce),
        guest_machine_id: '1'.repeat(32),
        computer_files: {
          'identity.json': JSON.stringify({ hostname: 'orig-host' }),
          'stale.txt': 'remove-me',
          'system/dmi/id/stale_field': 'old-dmi',
        },
      },
      credential: {
        platform: 'anthropic',
        claudeAiOauth: {
          accessToken: 'sk-ant-oat01-ORIG',
          refreshToken: 'sk-ant-ort01-ORIG',
          accountUuid: 'acct-nonce-1',
          orgUuid: 'org-nonce-1',
          subscriptionType: 'max',
        },
      },
    }),
    mode: 'create',
    proxyPool: pool,
    proxyIdOverride: px1.id,
    machineProfileOptions: { pepper: 'pep-nonce' },
  })
  assert.equal(createdAnth.ok, true)
  const anthId = createdAnth.vm.id
  assert.equal(createdAnth.vm.profile_reseed_nonce, 'gen-3-deadbeef')
  assert.equal(createdAnth.vm.machine_profile.reseed_nonce, 'gen-3-deadbeef')

  // Seed host runtime-etc inside kvm/fingerprint to verify PUT preserves it while dropping stale fingerprint files
  const anthFpDir = path.join(root, 'vms', anthId, 'kvm', 'fingerprint')
  fs.mkdirSync(path.join(anthFpDir, 'runtime-etc'), { recursive: true })
  fs.writeFileSync(path.join(anthFpDir, 'runtime-etc', 'passwd'), 'root:x:0:0::/root:/bin/bash\n')

  // 4c. PUT failure on proxy_bind_limit rolls back vm.json, kvm/fingerprint, machine-id, cli-home & proxy binding
  const anthVmPath = path.join(root, 'vms', `${anthId}.json`)
  const anthMidPath = path.join(root, 'vms', anthId, 'machine-id')
  const anthHome = path.join(root, 'vms', anthId, 'cli-home')
  const vmBeforeFail = fs.readFileSync(anthVmPath, 'utf8')
  const midBeforeFail = fs.readFileSync(anthMidPath, 'utf8')
  const credBeforeFail = fs.readFileSync(path.join(anthHome, '.claude', 'credentials.json'), 'utf8')
  const failedPut = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', note: 'mutated-note' },
      account: { email: 'fail@example.com' },
      environment: {
        guest_machine_id: '2'.repeat(32),
        computer_files: { 'identity.json': JSON.stringify({ hostname: 'bad-host' }) },
        claude_profile: { theme: 'light', firstStartTime: '2026-01-01T00:00:00Z' },
      },
      credential: {
        platform: 'anthropic',
        claudeAiOauth: { accessToken: 'sk-ant-oat01-FAIL', refreshToken: 'sk-ant-ort01-FAIL' },
      },
    }),
    mode: 'update',
    targetId: anthId,
    proxyPool: pool,
    proxyIdOverride: pxFull.id,
  })
  assert.equal(failedPut.ok, false)
  assert.equal(failedPut.error.code, 'proxy_bind_limit')
  assert.equal(fs.readFileSync(anthVmPath, 'utf8'), vmBeforeFail)
  assert.equal(fs.readFileSync(anthMidPath, 'utf8'), midBeforeFail)
  assert.equal(fs.readFileSync(path.join(anthHome, '.claude', 'credentials.json'), 'utf8'), credBeforeFail)
  assert.equal(fs.readFileSync(path.join(anthFpDir, 'stale.txt'), 'utf8'), 'remove-me')
  assert.equal(JSON.parse(fs.readFileSync(path.join(anthFpDir, 'identity.json'), 'utf8')).hostname, 'orig-host')
  const boundVmIdsOf = (proxyId) => pool.snapshot().proxies.find((p) => p.id === proxyId)?.bound_vm_ids || []
  assert.ok(boundVmIdsOf(px1.id).includes(anthId))
  assert.equal(
    fs.readdirSync(path.join(root, 'vms', anthId, 'kvm')).filter((n) => n.startsWith('.fingerprint.')).length,
    0,
  )

  // 4b + 4c + 6. Successful PUT swaps to API key, clears oauthAccount, keeps claude_profile, drops stale fp files & clears empty reseed_nonce
  const mpNoNonce = deriveSlotMachineProfile({
    accountUuid: '',
    email: '',
    osFamily: 'darwin',
    fallbackSeed: 'no-nonce-seed',
    pepper: 'pep-nonce',
  })
  const okPut = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', note: 'swapped-apikey' },
      environment: {
        machine_profile: exportPortableSlotMachineProfile(mpNoNonce),
        computer_files: { 'identity.json': JSON.stringify({ hostname: 'clean-host' }) },
        claude_profile: { theme: 'light', firstStartTime: '2026-02-02T00:00:00Z' },
      },
      credential: {
        platform: 'anthropic',
        anthropicApiKey: { apiKey: 'sk-ant-api03-TESTKEY1234567890' },
      },
    }),
    mode: 'update',
    targetId: anthId,
    proxyPool: pool,
    proxyIdOverride: px1.id,
    machineProfileOptions: { pepper: 'pep-nonce' },
  })
  assert.equal(okPut.ok, true)
  assert.equal(okPut.vm.profile_reseed_nonce, undefined)
  assert.equal(fs.existsSync(path.join(anthFpDir, 'stale.txt')), false)
  assert.equal(fs.existsSync(path.join(anthFpDir, 'system', 'dmi', 'id', 'stale_field')), false)
  assert.equal(JSON.parse(fs.readFileSync(path.join(anthFpDir, 'identity.json'), 'utf8')).hostname, 'clean-host')
  assert.equal(fs.existsSync(path.join(anthFpDir, 'runtime-etc', 'passwd')), true)
  for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
    const pDoc = JSON.parse(fs.readFileSync(path.join(anthHome, rel), 'utf8'))
    assert.equal(pDoc.oauthAccount, undefined)
    assert.equal(pDoc.firstStartTime, '2026-02-02T00:00:00Z')
    assert.equal(pDoc.theme, 'light')
  }

  // 4a. writeWorkerCredentialFile does not inherit previousType across different account_uuid, does for same uuid
  const credTestHome = path.join(root, 'cred-inherit-home')
  writeWorkerCredentialFile(credTestHome, {
    access_token: 'sk-ant-oat01-A',
    account_uuid: 'uuid-A',
    subscription_type: 'max',
  })
  writeWorkerCredentialFile(credTestHome, {
    access_token: 'sk-ant-oat01-A2',
    account_uuid: 'uuid-A',
  })
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(credTestHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    'max',
  )
  writeWorkerCredentialFile(credTestHome, {
    access_token: 'sk-ant-oat01-B',
    account_uuid: 'uuid-B',
  })
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(credTestHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    undefined,
  )

  // 4c. Host Codex PUT failure on shared kernel 502 rolls back vm.json, computerDir & proxy pool (incl. created proxy)
  const codexCreate = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      stateless: true,
      vm: { platform: 'openai', family: 'codex', runtime_type: 'host', note: 'codex-orig' },
      environment: {
        runtime_type: 'host',
        computer_profile: {
          schema_version: 1,
          provider: 'codex',
          platform: 'linux',
          device: {
            hostname: 'codex-orig-host',
            installation_id: '11111111-2222-4333-8444-555555555551',
            machine_id: 'c'.repeat(32),
          },
        },
        system_files: { hostname: 'codex-orig-host', machine_id: 'c'.repeat(32) },
      },
      credential: {
        platform: 'openai',
        accounts: [{ access_token: 'oa-orig', refresh_token: 'or-orig', email: 'c1@example.com' }],
      },
    }),
    mode: 'create',
    proxyPool: pool,
    proxyIdOverride: px1.id,
  })
  assert.equal(codexCreate.ok, true)
  const codexId = codexCreate.vm.id
  const codexVmPath = path.join(root, 'vms', `${codexId}.json`)
  const codexCompDir = path.join(root, 'data', 'computers', codexId)
  const codexVmBefore = fs.readFileSync(codexVmPath, 'utf8')
  const codexProfileBefore = fs.readFileSync(path.join(codexCompDir, 'computer-profile.json'), 'utf8')
  const proxyCountBefore = pool.snapshot().proxies.length
  const codexPutFail = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'openai', family: 'codex', runtime_type: 'host', note: 'codex-new' },
      proxy: { kind: 'socks5', host: '198.51.100.77', port: 1080 },
      environment: {
        runtime_type: 'host',
        computer_profile: {
          schema_version: 1,
          provider: 'codex',
          platform: 'linux',
          device: {
            hostname: 'codex-new-host',
            installation_id: '11111111-2222-4333-8444-555555555552',
            machine_id: 'd'.repeat(32),
          },
        },
        system_files: { hostname: 'codex-new-host', machine_id: 'd'.repeat(32) },
      },
      credential: {
        platform: 'openai',
        accounts: [{ access_token: 'oa-new', refresh_token: 'or-new', email: 'c2@example.com' }],
      },
    }),
    mode: 'update',
    targetId: codexId,
    proxyPool: pool,
    codexKernelOps: {
      getCodexKernelMode: () => 'shared',
      upsertSharedCodexAccount: async () => ({
        ok: true,
        mode: 'shared',
        socketPath: '/tmp/fake.sock',
        tokenPath: '/tmp/fake.tok',
        token: 'tok',
        envGeneration: 2,
      }),
      importCodexAccountCredential: async () => ({ ok: false, status: 502, code: 'kernel_down', error: 'boom' }),
    },
  })
  assert.equal(codexPutFail.ok, false)
  assert.equal(codexPutFail.status, 502)
  assert.equal(fs.readFileSync(codexVmPath, 'utf8'), codexVmBefore)
  assert.equal(fs.readFileSync(path.join(codexCompDir, 'computer-profile.json'), 'utf8'), codexProfileBefore)
  assert.equal(fs.readFileSync(path.join(codexCompDir, 'system', 'etc', 'hostname'), 'utf8').trim(), 'codex-orig-host')
  assert.equal(pool.snapshot().proxies.length, proxyCountBefore)
  assert.ok(boundVmIdsOf(px1.id).includes(codexId))
  assert.equal(fs.readdirSync(path.join(root, 'data', 'computers')).filter((n) => n.includes('.bak.')).length, 0)

  // 2. POST /api/panel/vms/import accepts v2 vm2api-vm-package, claudeAiOauth with metadata-only account, and legacy body.account wrapper
  const prevMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  t.after(() => {
    if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = prevMock
  })
  const importedOauths = []
  const runVmsImport = async (body) => {
    const out = {}
    const h = createPanelHandler({
      cfg: { paths: { project: root } },
      routingConfig: {},
      proxyPool: pool,
      supplierTagStore: { get: () => null },
      requireSlotProxy: () => ({ ok: true, proxyUrl: '' }),
      commitImportedOauth: async ({ existing, oauth }) => {
        importedOauths.push(oauth)
        existing.claude = { ...(existing.claude || {}), email: oauth.email, has_refresh: Boolean(oauth.refresh_token) }
        return { ok: true }
      },
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, payload) {
        out.status = status
        out.body = payload
        return true
      },
      readBody: async () => body,
    })
    await h({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/import'))
    return out
  }
  const v2ImportRes = await runVmsImport({
    vm_id: anthId,
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude' },
    account: { email: 'v2-import@example.com', subscription_type: 'pro' },
    credential: {
      platform: 'anthropic',
      export: {
        type: 'sub2api-data',
        version: 1,
        accounts: [
          {
            platform: 'anthropic',
            type: 'oauth',
            credentials: { access_token: 'sk-ant-oat01-V2IMP', refresh_token: 'sk-ant-ort01-V2IMP' },
          },
        ],
      },
    },
  })
  assert.equal(v2ImportRes.status, 200, JSON.stringify(v2ImportRes.body))
  assert.equal(v2ImportRes.body.data.oauth_email, 'v2-import@example.com')
  assert.equal(importedOauths.at(-1).access_token, 'sk-ant-oat01-V2IMP')

  const oauthMetaImportRes = await runVmsImport({
    vm_id: anthId,
    account: { email: 'meta-only@example.com' },
    claudeAiOauth: { accessToken: 'sk-ant-oat01-META', refreshToken: 'sk-ant-ort01-META' },
  })
  assert.equal(oauthMetaImportRes.status, 200, JSON.stringify(oauthMetaImportRes.body))
  assert.equal(oauthMetaImportRes.body.data.oauth_email, 'meta-only@example.com')
  assert.equal(importedOauths.at(-1).access_token, 'sk-ant-oat01-META')

  const legacyAccountWrapRes = await runVmsImport({
    vm_id: anthId,
    account: {
      credentials: { access_token: 'sk-ant-oat01-LEG', refresh_token: 'sk-ant-ort01-LEG', email: 'leg@example.com' },
    },
  })
  assert.equal(legacyAccountWrapRes.status, 200, JSON.stringify(legacyAccountWrapRes.body))
  assert.equal(legacyAccountWrapRes.body.data.oauth_email, 'leg@example.com')
  assert.equal(importedOauths.at(-1).access_token, 'sk-ant-oat01-LEG')

  // 7b. Explicit envelope proxy_id / auto_allocate_proxy skips invalid package.proxy on POST & PUT; bare fails closed
  const badProxyPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
    proxy: { kind: 'ftp', host: 'not-valid', port: -1 },
  }
  const bareBad = makeHandler(root, { ...badProxyPkg, proxy_id: px1.id }, { pool })
  await bareBad.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(bareBad.response.status, 400)

  const envNoOverride = makeHandler(root, { package: badProxyPkg }, { pool })
  await envNoOverride.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(envNoOverride.response.status, 400)

  const postOverrideId = makeHandler(root, { package: badProxyPkg, proxy_id: px2.id }, { pool })
  await postOverrideId.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(postOverrideId.response.status, 201, JSON.stringify(postOverrideId.response.body))
  assert.equal(postOverrideId.response.body.data.vm.proxy?.id, px2.id)

  const postOverrideAuto = makeHandler(root, { package: badProxyPkg, auto_allocate_proxy: true }, { pool })
  await postOverrideAuto.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/package'))
  assert.equal(postOverrideAuto.response.status, 201, JSON.stringify(postOverrideAuto.response.body))

  const putOverrideId = makeHandler(root, { package: { ...badProxyPkg, proxy: 'broken' }, proxy_id: px2.id }, { pool })
  await putOverrideId.handlePanel({ method: 'PUT' }, {}, new URL(`http://localhost/api/panel/vms/${anthId}/package`))
  assert.equal(putOverrideId.response.status, 200, JSON.stringify(putOverrideId.response.body))
  assert.equal(putOverrideId.response.body.data.vm.proxy?.id, px2.id)

  const putOverrideAuto = makeHandler(root, { package: badProxyPkg, auto_allocate_proxy: true }, { pool })
  await putOverrideAuto.handlePanel({ method: 'PUT' }, {}, new URL(`http://localhost/api/panel/vms/${anthId}/package`))
  assert.equal(putOverrideAuto.response.status, 200, JSON.stringify(putOverrideAuto.response.body))

  // 3. Under restrictive umask 077, restored fingerprint & unified identity dirs/files get 0755/0644
  if (process.platform !== 'win32') {
    const prevUmask = process.umask(0o077)
    try {
      const umaskFp = path.join(root, 'umask-slot', 'kvm', 'fingerprint')
      restoreSlotComputerFiles(umaskFp, {
        'identity.json': '{"hostname":"u-host"}\n',
        'system/etc/kin-computer': 'source=linux-pc\n',
        'system/dmi/id/product_name': 'ThinkPad\n',
      })
      assert.equal(fs.statSync(umaskFp).mode & 0o777, 0o755)
      assert.equal(fs.statSync(path.join(umaskFp, 'system', 'etc')).mode & 0o777, 0o755)
      assert.equal(fs.statSync(path.join(umaskFp, 'system', 'dmi', 'id')).mode & 0o777, 0o755)
      assert.equal(fs.statSync(path.join(umaskFp, 'identity.json')).mode & 0o777, 0o644)
      assert.equal(fs.statSync(path.join(umaskFp, 'system', 'etc', 'kin-computer')).mode & 0o777, 0o644)
      assert.equal(fs.statSync(path.join(umaskFp, 'system', 'dmi', 'id', 'product_name')).mode & 0o777, 0o644)

      const umaskComp = path.join(root, 'umask-computer')
      materializeUnifiedComputerIdentity({
        outDir: umaskComp,
        envId: 'gemini-umask-test',
        provider: 'gemini',
        computerProfile: {
          schema_version: 1,
          provider: 'gemini',
          platform: 'windows',
          device: {
            hostname: 'WIN-UMASK',
            installation_id: '11111111-2222-4333-8444-555555555559',
            machine_id: 'e'.repeat(32),
          },
        },
        systemFiles: {
          hostname: 'WIN-UMASK',
          machine_id: 'e'.repeat(32),
          dmi: { product_name: 'Surface' },
          hardware: { mac: '52:54:00:aa:bb:cc' },
        },
        identityJson: { hostname: 'WIN-UMASK', vm_id: 'strip-me' },
      })
      for (const dir of [
        umaskComp,
        path.join(umaskComp, 'system'),
        path.join(umaskComp, 'system', 'etc'),
        path.join(umaskComp, 'system', 'dmi', 'id'),
        path.join(umaskComp, 'system', 'hardware'),
      ]) {
        assert.equal(fs.statSync(dir).mode & 0o777, 0o755, dir)
      }
      for (const file of [
        path.join(umaskComp, 'computer-profile.json'),
        path.join(umaskComp, 'identity.json'),
        path.join(umaskComp, 'system', 'etc', 'hostname'),
        path.join(umaskComp, 'system', 'dmi', 'id', 'product_name'),
        path.join(umaskComp, 'system', 'hardware', 'mac'),
      ]) {
        assert.equal(fs.statSync(file).mode & 0o777, 0o644, file)
      }
      const umaskMid = await commitVmPackage({
        projectRoot: root,
        parsed: parseVmPackage({
          type: 'vm2api-vm-package',
          version: 2,
          vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
          proxy: { kind: 'local' },
          environment: {
            guest_machine_id: 'f'.repeat(32),
            computer_files: { 'identity.json': '{}' },
          },
        }),
        mode: 'create',
        proxyPool: pool,
      })
      assert.equal(umaskMid.ok, true)
      assert.equal(fs.statSync(path.join(root, 'vms', umaskMid.vm.id, 'machine-id')).mode & 0o777, 0o644)
    } finally {
      process.umask(prevUmask)
    }
  }
})

test('regression: codex cred alias, claude_profile oauthAccount strip, legacy/desync/anon swap cleanup, org_uuid inherit guard, native apikey import, keepData recreate & rollback edge cases', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-pkg-review-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pool = await makePool(t)
  pool.detectGeo = async (pid) => {
    const row = pool.getProxyByIdWithAuth(pid)
    return {
      ok: true,
      geo: { ip: row?.host || '198.51.100.91', timezone: 'Europe/Berlin', country: 'DE', country_code: 'DE' },
    }
  }
  const pxOrig = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.91', port: 1080 }).proxy
  const pxUnbound = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.92', port: 1080 }).proxy

  // 1. credential.platform === 'codex' alias agrees with resolvePackagePlatform
  const parsedCodexAlias = parseVmPackage({
    type: 'vm2api-vm-package',
    version: 2,
    vm: {},
    credential: { platform: 'codex', accounts: [{ access_token: 'oa-alias', refresh_token: 'or-alias' }] },
  })
  assert.equal(parsedCodexAlias.ok, true, JSON.stringify(parsedCodexAlias.error))
  assert.equal(parsedCodexAlias.value.codex, true)
  const badAnthCodexAlias = parseVmPackage({
    type: 'vm2api-vm-package',
    version: 2,
    vm: { platform: 'anthropic' },
    credential: { platform: 'codex', accounts: [{ access_token: 'oa-alias' }] },
  })
  assert.equal(badAnthCodexAlias.ok, false)
  assert.equal(badAnthCodexAlias.error.code, 'credential_kind_mismatch')

  // 2. Imported reseed_nonce survives keepData recreate (buildRecreatedVmRecord mode='keep')
  const mpNonce = deriveSlotMachineProfile({
    accountUuid: 'acct-keep-1',
    email: 'keep@example.com',
    osFamily: 'linux',
    reseedNonce: 'gen-9-cafebabe',
    pepper: 'pep-keep',
  })
  const created = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
      account: { email: 'keep@example.com', account_uuid: 'acct-keep-1', subscription_type: 'max' },
      proxy: { kind: 'local' },
      environment: {
        machine_profile: exportPortableSlotMachineProfile(mpNonce),
        claude_profile: { theme: 'dark', oauthAccount: { accountUuid: 'acct-keep-1', organizationUuid: 'org-keep-1' } },
      },
      credential: {
        platform: 'anthropic',
        claudeAiOauth: {
          accessToken: 'sk-ant-oat01-KEEP',
          refreshToken: 'sk-ant-ort01-KEEP',
          accountUuid: 'acct-keep-1',
          orgUuid: 'org-keep-1',
          subscriptionType: 'max',
        },
      },
    }),
    mode: 'create',
    proxyPool: pool,
    machineProfileOptions: { pepper: 'pep-keep' },
  })
  assert.equal(created.ok, true)
  const kept = buildRecreatedVmRecord(created.vm, null, { mode: 'keep' })
  assert.equal(kept.profile_reseed_nonce, 'gen-9-cafebabe')
  assert.equal(kept.machine_profile.reseed_nonce, 'gen-9-cafebabe')

  // 3. PUT swap carrying exported claude_profile.oauthAccount must NOT re-inject stale oauthAccount,
  //    and swapping from OAuth (with refresh_token) to access-token-only clears stale has_refresh
  const swapped = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      account: { email: 'new-b@example.com' },
      proxy: { kind: 'local' },
      environment: {
        claude_profile: {
          theme: 'light',
          firstStartTime: '2026-03-03T00:00:00Z',
          oauthAccount: { accountUuid: 'acct-keep-1', organizationUuid: 'org-keep-1' },
        },
      },
      credential: {
        platform: 'anthropic',
        claudeAiOauth: { accessToken: 'sk-ant-oat01-NEWB-ONLY' },
      },
    }),
    mode: 'update',
    targetId: created.vm.id,
    proxyPool: pool,
  })
  assert.equal(swapped.ok, true)
  assert.equal(swapped.vm.claude.has_refresh, undefined)
  for (const rel of ['.claude.json', path.join('.claude', '.claude.json')]) {
    const doc = JSON.parse(fs.readFileSync(path.join(root, 'vms', created.vm.id, 'cli-home', rel), 'utf8'))
    assert.equal(doc.oauthAccount, undefined)
    assert.equal(doc.theme, 'light')
    assert.equal(doc.firstStartTime, '2026-03-03T00:00:00Z')
  }

  // Create API key with stale claude_profile.oauthAccount strips oauthAccount
  const cApi = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker' },
      proxy: { kind: 'local' },
      environment: { claude_profile: { theme: 'dark', oauthAccount: { accountUuid: 'acct-stale' } } },
      credential: { platform: 'anthropic', anthropicApiKey: { apiKey: 'sk-ant-api03-CLEAN1234567890' } },
    }),
    mode: 'create',
    proxyPool: pool,
  })
  assert.equal(cApi.ok, true)
  const cApiProfile = JSON.parse(
    fs.readFileSync(path.join(root, 'vms', cApi.vm.id, 'cli-home', '.claude.json'), 'utf8'),
  )
  assert.equal(cApiProfile.oauthAccount, undefined)

  // 4. Legacy OAuth slot (missing vm.claude.mode + top-level vm.account_uuid) swapped to API key clears all stale fields
  const legId = 'vm-leg-swap'
  const legHome = path.join(root, 'vms', legId, 'cli-home')
  fs.mkdirSync(path.join(legHome, '.claude'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', `${legId}.json`),
    JSON.stringify({
      id: legId,
      platform: 'anthropic',
      family: 'claude',
      status: 'stopped',
      email: 'leg@example.com',
      account_uuid: 'uuid-leg',
      org_uuid: 'org-leg',
      claude: {
        has_access: true,
        has_refresh: true,
        account_uuid: 'uuid-leg',
        subscription_type: 'max',
        account_tier: 'max',
      },
    }),
  )
  fs.writeFileSync(path.join(legHome, '.claude.json'), JSON.stringify({ oauthAccount: { accountUuid: 'uuid-leg' } }))
  fs.writeFileSync(
    path.join(legHome, '.claude', '.claude.json'),
    JSON.stringify({ oauthAccount: { accountUuid: 'uuid-leg' } }),
  )
  writeWorkerCredentialFile(legHome, {
    access_token: 'sk-ant-oat01-LEG',
    account_uuid: 'uuid-leg',
    subscription_type: 'max',
  })
  const swapLeg = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      proxy: { kind: 'local' },
      credential: { platform: 'anthropic', anthropicApiKey: { apiKey: 'sk-ant-api03-LEGNEW123456' } },
    }),
    mode: 'update',
    targetId: legId,
    proxyPool: pool,
  })
  assert.equal(swapLeg.ok, true)
  assert.equal(swapLeg.vm.account_uuid, undefined)
  assert.equal(swapLeg.vm.org_uuid, undefined)
  assert.equal(swapLeg.vm.email, undefined)
  assert.equal(swapLeg.vm.claude.account_uuid, undefined)
  assert.equal(swapLeg.vm.claude.account_tier, undefined)
  assert.equal(JSON.parse(fs.readFileSync(path.join(legHome, '.claude.json'), 'utf8')).oauthAccount, undefined)

  // 5. Desynced disk credentials.json (accountUuid + max) swapped via email-only PUT clears subscriptionType & oauthAccount
  const desyncId = 'vm-desync-swap'
  const desyncHome = path.join(root, 'vms', desyncId, 'cli-home')
  fs.mkdirSync(path.join(desyncHome, '.claude'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', `${desyncId}.json`),
    JSON.stringify({
      id: desyncId,
      platform: 'anthropic',
      family: 'claude',
      status: 'stopped',
      claude: { mode: 'oauth', has_access: true },
    }),
  )
  fs.writeFileSync(
    path.join(desyncHome, '.claude.json'),
    JSON.stringify({ oauthAccount: { accountUuid: 'uuid-disk' } }),
  )
  writeWorkerCredentialFile(desyncHome, {
    access_token: 'sk-ant-oat01-DISK',
    account_uuid: 'uuid-disk',
    subscription_type: 'max',
  })
  const swapDesync = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      proxy: { kind: 'local' },
      account: { email: 'fresh@example.com' },
      credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-FRESH' } },
    }),
    mode: 'update',
    targetId: desyncId,
    proxyPool: pool,
  })
  assert.equal(swapDesync.ok, true)
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(desyncHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    undefined,
  )
  assert.equal(JSON.parse(fs.readFileSync(path.join(desyncHome, '.claude.json'), 'utf8')).oauthAccount, undefined)

  // 6. Anonymous different-token PUT clears previous Max identity; same-token anonymous PUT preserves it
  const anonId = 'vm-anon-swap'
  const anonHome = path.join(root, 'vms', anonId, 'cli-home')
  fs.mkdirSync(path.join(anonHome, '.claude'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', `${anonId}.json`),
    JSON.stringify({
      id: anonId,
      platform: 'anthropic',
      family: 'claude',
      status: 'stopped',
      claude: {
        mode: 'oauth',
        has_access: true,
        email: 'max@example.com',
        account_uuid: 'uuid-max',
        subscription_type: 'max',
        account_tier: 'max',
      },
    }),
  )
  fs.writeFileSync(path.join(anonHome, '.claude.json'), JSON.stringify({ oauthAccount: { accountUuid: 'uuid-max' } }))
  writeWorkerCredentialFile(anonHome, {
    access_token: 'sk-ant-oat01-MAXSAME',
    account_uuid: 'uuid-max',
    subscription_type: 'max',
  })
  const sameTok = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', note: 'keep-same' },
      proxy: { kind: 'local' },
      credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-MAXSAME' } },
    }),
    mode: 'update',
    targetId: anonId,
    proxyPool: pool,
  })
  assert.equal(sameTok.ok, true)
  assert.equal(sameTok.vm.claude.email, 'max@example.com')
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(anonHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    'max',
  )
  const diffTok = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude' },
      proxy: { kind: 'local' },
      credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-OTHER-ANON' } },
    }),
    mode: 'update',
    targetId: anonId,
    proxyPool: pool,
  })
  assert.equal(diffTok.ok, true)
  assert.equal(diffTok.vm.claude.email, undefined)
  assert.notEqual(diffTok.vm.claude.account_tier, 'max')
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(anonHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    undefined,
  )
  assert.equal(JSON.parse(fs.readFileSync(path.join(anonHome, '.claude.json'), 'utf8')).oauthAccount, undefined)

  // 7. writeWorkerCredentialFile does not inherit subscriptionType across different org_uuid
  const orgHome = path.join(root, 'org-inherit-home')
  writeWorkerCredentialFile(orgHome, { access_token: 'sk-ant-oat01-O1', org_uuid: 'org-1', subscription_type: 'max' })
  writeWorkerCredentialFile(orgHome, { access_token: 'sk-ant-oat01-O2', org_uuid: 'org-2' })
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(orgHome, '.claude', 'credentials.json'), 'utf8')).claudeAiOauth
      .subscriptionType,
    undefined,
  )

  // 8. POST /api/panel/vms/import accepts native type='apikey' + anthropicApiKey + metadata-only account
  let impOut = null
  let impOauth = null
  const ph = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    proxyPool: pool,
    supplierTagStore: { get: () => null },
    requireSlotProxy: () => ({ ok: true, proxyUrl: 'socks5h://198.51.100.91:1080' }),
    commitImportedOauth: async ({ oauth }) => {
      impOauth = oauth
      return { ok: true }
    },
    requireAuth: (req) => {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json: (_r, status, body) => {
      impOut = { status, body }
    },
    readBody: async () => ({
      vm_id: created.vm.id,
      type: 'apikey',
      account: { email: 'native-key@example.com' },
      anthropicApiKey: { apiKey: 'sk-ant-api03-NATIVEKEY12345', baseUrl: 'https://relay.example.com' },
    }),
  })
  await ph({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/import'))
  assert.equal(impOut.status, 200, JSON.stringify(impOut))
  assert.equal(impOauth.mode, 'apikey')
  assert.equal(impOauth.email, 'native-key@example.com')
  assert.equal(impOauth.base_url, 'https://relay.example.com')

  // 9. PUT rollback fault injection: (a) 0o400 sealed credentials.json restored with mode,
  //    (b) attachProxy throw after bind restores existing unbound proxy's domain_forward flag & rebinds prevProxyId
  const rbVm = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'anthropic', family: 'claude', runtime_type: 'docker', note: 'before-rb' },
      credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-SEALED' } },
    }),
    mode: 'create',
    proxyPool: pool,
    proxyIdOverride: pxOrig.id,
  })
  assert.equal(rbVm.ok, true)
  const sealedCredPath = path.join(root, 'vms', rbVm.vm.id, 'cli-home', '.claude', 'credentials.json')
  const sealedCredBefore = fs.readFileSync(sealedCredPath, 'utf8')
  if (process.platform !== 'win32') fs.chmodSync(sealedCredPath, 0o400)
  const origGet = pool.getProxyByIdWithAuth.bind(pool)
  pool.getProxyByIdWithAuth = (pid) => {
    if (pid === pxUnbound.id) throw new Error('injected-after-bind')
    return origGet(pid)
  }
  await assert.rejects(
    () =>
      commitVmPackage({
        projectRoot: root,
        parsed: parseVmPackage({
          type: 'vm2api-vm-package',
          version: 2,
          vm: { platform: 'anthropic', family: 'claude', note: 'should-revert' },
          proxy: { kind: 'socks5', host: '198.51.100.92', port: 1080, domain_forward: true },
          credential: { platform: 'anthropic', claudeAiOauth: { accessToken: 'sk-ant-oat01-NEVER' } },
        }),
        mode: 'update',
        targetId: rbVm.vm.id,
        proxyPool: pool,
      }),
    /injected-after-bind/,
  )
  pool.getProxyByIdWithAuth = origGet
  const pxUnboundAfter = pool.snapshot().proxies.find((p) => p.id === pxUnbound.id)
  const pxOrigAfter = pool.snapshot().proxies.find((p) => p.id === pxOrig.id)
  assert.equal(Boolean(pxUnboundAfter?.domain_forward), false)
  assert.equal(pxUnboundAfter?.bound_vm_ids?.includes(rbVm.vm.id), false)
  assert.equal(pxOrigAfter?.bound_vm_ids?.includes(rbVm.vm.id), true)
  assert.equal(fs.readFileSync(sealedCredPath, 'utf8'), sealedCredBefore)
  if (process.platform !== 'win32') assert.equal(fs.statSync(sealedCredPath).mode & 0o777, 0o400)

  // (c) Overwrite sealed 0o400 credentials.json via writeWorkerCredentialFile, then throw inside persistOauthToVm
  let pepperReads = 0
  const throwingMpOpts = {
    get pepper() {
      pepperReads += 1
      if (pepperReads >= 2) throw new Error('injected-persist-fail')
      return 'pep-rb'
    },
  }
  await assert.rejects(
    () =>
      commitVmPackage({
        projectRoot: root,
        parsed: parseVmPackage({
          type: 'vm2api-vm-package',
          version: 2,
          vm: { platform: 'anthropic', family: 'claude', note: 'should-revert-cred' },
          credential: {
            platform: 'anthropic',
            claudeAiOauth: { accessToken: 'sk-ant-oat01-OVERWRITTEN', email: 'rb-new@example.com' },
          },
        }),
        mode: 'update',
        targetId: rbVm.vm.id,
        proxyPool: pool,
        proxyIdOverride: pxOrig.id,
        machineProfileOptions: throwingMpOpts,
      }),
    /injected-persist-fail/,
  )
  assert.equal(fs.readFileSync(sealedCredPath, 'utf8'), sealedCredBefore)
  if (process.platform !== 'win32') assert.equal(fs.statSync(sealedCredPath).mode & 0o777, 0o400)
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', `${rbVm.vm.id}.json`), 'utf8')).note, 'before-rb')

  // 10. Host Codex PUT without computer_profile restores computer-profile.json mutated by syncUnifiedIdentityNetwork on 502
  const cxCreated = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'openai', family: 'codex', runtime_type: 'host', note: 'cx-orig' },
      environment: {
        runtime_type: 'host',
        computer_profile: {
          schema_version: 1,
          provider: 'codex',
          platform: 'linux',
          egress: { bound_ip: '198.51.100.91', geo: { timezone: 'America/New_York', locale: 'en-US' } },
          device: {
            hostname: 'cx-net-host',
            installation_id: '22222222-3333-4444-8555-666666666666',
            machine_id: 'd'.repeat(32),
          },
        },
        system_files: { hostname: 'cx-net-host', machine_id: 'd'.repeat(32) },
      },
      credential: { platform: 'openai', accounts: [{ access_token: 'oa-1', refresh_token: 'or-1' }] },
    }),
    mode: 'create',
    proxyPool: pool,
    proxyIdOverride: pxOrig.id,
  })
  assert.equal(cxCreated.ok, true)
  const cxProfPath = path.join(root, 'data', 'computers', cxCreated.vm.id, 'computer-profile.json')
  const cxProfBefore = fs.readFileSync(cxProfPath, 'utf8')
  const cxFail = await commitVmPackage({
    projectRoot: root,
    parsed: parseVmPackage({
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'openai', family: 'codex', runtime_type: 'host', note: 'cx-fail' },
      proxy: { kind: 'socks5', host: '198.51.100.92', port: 1080, geo: { timezone: 'Asia/Tokyo', country_code: 'JP' } },
      credential: { platform: 'openai', accounts: [{ access_token: 'oa-2', refresh_token: 'or-2' }] },
    }),
    mode: 'update',
    targetId: cxCreated.vm.id,
    proxyPool: pool,
    codexKernelOps: {
      getCodexKernelMode: () => 'shared',
      upsertSharedCodexAccount: async () => ({ ok: false, status: 502, code: 'kernel_down', error: 'down' }),
    },
  })
  assert.equal(cxFail.ok, false)
  assert.equal(cxFail.status, 502)
  assert.equal(fs.readFileSync(cxProfPath, 'utf8'), cxProfBefore)
  assert.equal(fs.readdirSync(path.join(root, 'data', 'computers')).filter((n) => n.includes('.bak.')).length, 0)
})
