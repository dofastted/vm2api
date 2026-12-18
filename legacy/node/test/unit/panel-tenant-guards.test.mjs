import '../../../../test/fixtures/kin-computer-test-env.mjs'
import test, { after } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'

// Panel sessions persist under KIN_DATA_DIR at module load; keep them in an owned temp dir.
const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tenant-guards-data-'))
const previousDataDir = process.env.KIN_DATA_DIR
process.env.KIN_DATA_DIR = dataDir
after(() => {
  if (previousDataDir == null) delete process.env.KIN_DATA_DIR
  else process.env.KIN_DATA_DIR = previousDataDir
  fs.rmSync(dataDir, { recursive: true, force: true })
})

const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
const { authorizePanelRoute } = await import('../../src/lib/admin/panel-acl.mjs')
const { ApiKeyStore } = await import('../../src/lib/admin/api-keys.mjs')
const { PanelUserStore } = await import('../../src/lib/admin/panel-users.mjs')
const { parseAllowedVms } = await import('../../src/lib/admin/key-scope.mjs')
const { parseKeyAllowedModels } = await import('../../src/lib/admin/key-models.mjs')
const { createVmPool } = await import('../../src/lib/admin/vm-pools.mjs')
const { VmPoolsRepo } = await import('../../src/lib/db/repos/vm-pools-repo.mjs')
const { openTestDatabase } = await import('../lib/pg-test-db.mjs')
const { createPanelSession, verifyPanelSession } = await import('../../src/lib/core/security.mjs')
const { beginTwoFactorSetup, clearAttempts, confirmTwoFactorSetup, isTwoFactorEnabled, twoFactorStatus } = await import(
  '../../src/lib/core/panel-2fa.mjs'
)
const { generateCode } = await import('../../src/lib/core/totp.mjs')
const { readCodexAccounts, upsertCodexAccount } = await import('../../src/lib/vm/codex-slot.mjs')
const { ProxyPool } = await import('../../src/lib/vm/proxy-pool.mjs')

const TENANT = { panelUser: 'tenant', panelRole: 'user', panelUserId: 'u-1' }
const ADMIN = { panelUser: 'boss', panelRole: 'admin', panelUserId: 'u-1' }

function makeProject(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tenant-guards-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  return root
}

function writeVm(root, vm) {
  fs.mkdirSync(path.join(root, 'vms', vm.id), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
}

function codexVm(root, id, owner) {
  writeVm(root, {
    id,
    platform: 'openai',
    family: 'codex',
    owner_user_id: owner,
    codex: { email: `${id}@example.com`, has_access: true, has_refresh: true },
  })
  upsertCodexAccount(root, id, { email: `${id}@example.com`, access_token: `old-${id}`, refresh_token: 'rt' })
}

function claudeVm(root, id, owner) {
  writeVm(root, { id, platform: 'anthropic', family: 'claude', owner_user_id: owner })
}

function makeHandler(root, who, body, extra = {}) {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    ...extra,
    requireAuth(req) {
      Object.assign(req, who)
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
  })
  const call = (method, url) =>
    handlePanel({ method, headers: {} }, {}, new URL(`http://localhost${url}`)).then(() => response)
  return { call, response }
}

test('tenant cannot import credentials into any slot', async (t) => {
  const root = makeProject(t)
  codexVm(root, 'vm-mine', 'u-1')
  codexVm(root, 'vm-other', 'u-2')
  const body = (vm_id) => ({ vm_id, mode: 'access_token', raw: 'tenant-at' })

  const foreign = await makeHandler(root, TENANT, body('vm-other')).call('POST', '/api/panel/vms/import')
  assert.equal(foreign.status, 403)
  const missing = await makeHandler(root, TENANT, body('vm-nope')).call('POST', '/api/panel/vms/import')
  assert.equal(missing.status, 403)
  const own = await makeHandler(root, TENANT, body('vm-mine')).call('POST', '/api/panel/vms/import')
  assert.equal(own.status, 403)
  assert.equal(readCodexAccounts(root, 'vm-other')[0].access_token, 'old-vm-other')
  assert.equal(readCodexAccounts(root, 'vm-mine')[0].access_token, 'old-vm-mine')
})

test('admin import still reaches any slot', async (t) => {
  const root = makeProject(t)
  codexVm(root, 'vm-other', 'u-2')
  const out = await makeHandler(root, ADMIN, { vm_id: 'vm-other', mode: 'access_token', raw: 'admin-at' }).call(
    'POST',
    '/api/panel/vms/import',
  )
  assert.equal(out.status, 200, JSON.stringify(out.body))
  assert.equal(readCodexAccounts(root, 'vm-other')[0].access_token, 'admin-at')
})

test('tenant proxy import cannot bind a slot it does not own', async (t) => {
  const root = makeProject(t)
  claudeVm(root, 'vm-other', 'u-2')
  const calls = []
  const proxyPool = {
    importLines(...args) {
      calls.push(['import', ...args])
      return { items: [{ id: 'px-1' }] }
    },
    bind(...args) {
      calls.push(['bind', ...args])
      return { ok: false, error: 'stub' }
    },
  }
  const tenant = await makeHandler(root, TENANT, { text: 'h:1080', bind_vm_id: 'vm-other' }, { proxyPool }).call(
    'POST',
    '/api/panel/proxies/import',
  )
  assert.equal(tenant.status, 403)
  assert.deepEqual(calls, [])

  const admin = await makeHandler(root, ADMIN, { text: 'h:1080', bind_vm_id: 'vm-other' }, { proxyPool }).call(
    'POST',
    '/api/panel/proxies/import',
  )
  assert.equal(admin.status, 200, JSON.stringify(admin.body))
  assert.deepEqual(
    calls.map((c) => c[0]),
    ['import', 'bind'],
  )
})

async function keyFixture(t) {
  const root = makeProject(t)
  claudeVm(root, 'vm-mine', 'u-1')
  claudeVm(root, 'vm-other', 'u-2')
  const pgHandle = await openTestDatabase({ prefix: 'vm2api_t_kfix' })
  t.after(() => pgHandle.close())
  const store = new ApiKeyStore({ dataDir: fs.mkdtempSync(path.join(root, 'keys-')), db: pgHandle.db })
  const key = store.create({ name: 'mine', user_id: 'u-1', group_id: 1 })
  return { root, store, key }
}

for (const role of ['user', 'admin']) {
  test(`${role} personal key endpoints isolate ownership and ignore forged owners`, async (t) => {
    const { root, store, key } = await keyFixture(t)
    const who = { panelUser: 'owner', panelRole: role, panelUserId: 'u-1' }
    const foreign = store.create({ name: 'foreign', user_id: 'u-2' })
    const unowned = store.create({ name: 'platform' })
    const list = await makeHandler(root, who, null, { apiKeyStore: store }).call(
      'GET',
      '/api/panel/api-keys?user_id=u-2',
    )
    assert.equal(list.status, 200)
    assert.equal(list.body.total, 1)
    assert.equal(list.body.active, 1)
    assert.deepEqual(
      list.body.keys.map((item) => item.id),
      [key.id],
    )
    const empty = await makeHandler(root, { ...who, panelUserId: 'empty' }, null, { apiKeyStore: store }).call(
      'GET',
      '/api/panel/api-keys',
    )
    assert.equal(empty.body.total, 0)
    assert.equal(empty.body.active, 0)
    assert.deepEqual(empty.body.keys, [])

    const actions = [
      ['GET', '/stats'],
      ['POST', '/reveal'],
      ['PATCH', ''],
      ['POST', '/rotate'],
      ['POST', '/reset-quota'],
      ['DELETE', ''],
    ]
    for (const [method, suffix] of actions) {
      for (const id of [foreign.id, unowned.id, 'missing']) {
        const denied = await makeHandler(root, who, { name: 'hijacked', user_id: 'u-1' }, { apiKeyStore: store }).call(
          method,
          `/api/panel/api-keys/${id}${suffix}`,
        )
        assert.equal(denied.status, 404, `${role} ${method} ${suffix} ${id}`)
        assert.deepEqual(denied.body, { ok: false, error: { message: 'api key not found' } })
      }
    }
    assert.equal(store.getById(foreign.id).name, 'foreign')
    const created = await makeHandler(root, who, { name: 'own', user_id: 'u-2' }, { apiKeyStore: store }).call(
      'POST',
      '/api/panel/api-keys',
    )
    assert.equal(created.status, 201, JSON.stringify(created.body))
    assert.equal(store.getById(created.body.item.id).user_id, 'u-1')
    for (const [method, suffix] of actions) {
      const own = await makeHandler(root, who, { name: 'renamed', user_id: 'u-2' }, { apiKeyStore: store }).call(
        method,
        `/api/panel/api-keys/${created.body.item.id}${suffix}`,
      )
      assert.equal(own.status, 200, `${role} ${method} ${suffix}: ${JSON.stringify(own.body)}`)
      if (method !== 'DELETE') assert.equal(store.getById(created.body.item.id).user_id, 'u-1')
    }
  })
}

test('super retains its existing denial of personal key management', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const who = { panelUser: 'super', panelRole: 'super', panelUserId: 'u-1' }
  for (const [method, path] of [
    ['GET', '/api/panel/api-keys'],
    ['POST', '/api/panel/api-keys'],
    ['POST', `/api/panel/api-keys/${key.id}/reveal`],
  ]) {
    const denied = await makeHandler(root, who, {}, { apiKeyStore: store }).call(method, path)
    assert.equal(denied.status, 403)
  }
})

test('master manages only unowned platform keys; a session without a user id owns nothing', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const platform = store.create({ name: 'platform' })
  const master = { apiKeyKind: 'master', panelRole: 'admin' }
  const list = await makeHandler(root, master, null, { apiKeyStore: store }).call('GET', '/api/panel/api-keys')
  assert.deepEqual(
    list.body.keys.map((item) => item.id),
    [platform.id],
  )
  const denied = await makeHandler(root, master, null, { apiKeyStore: store }).call(
    'POST',
    `/api/panel/api-keys/${key.id}/reveal`,
  )
  assert.equal(denied.status, 404)
  const own = await makeHandler(root, master, null, { apiKeyStore: store }).call(
    'POST',
    `/api/panel/api-keys/${platform.id}/reveal`,
  )
  assert.equal(own.status, 200)
  const created = await makeHandler(
    root,
    master,
    { name: 'platform-new', user_id: 'u-2' },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(created.status, 201)
  assert.equal(store.getById(created.body.item.id).user_id, null)
  const noId = { panelUser: 'missing', panelRole: 'admin' }
  const empty = await makeHandler(root, noId, null, { apiKeyStore: store }).call('GET', '/api/panel/api-keys')
  assert.deepEqual(empty.body.keys, [])
  const noReveal = await makeHandler(root, noId, null, { apiKeyStore: store }).call(
    'POST',
    `/api/panel/api-keys/${platform.id}/reveal`,
  )
  assert.equal(noReveal.status, 404)
  const noCreate = await makeHandler(root, noId, { name: 'must-not-create' }, { apiKeyStore: store }).call(
    'POST',
    '/api/panel/api-keys',
  )
  assert.equal(noCreate.status, 403)
})

test('tenant key PATCH drops user_id and group_id', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const out = await makeHandler(
    root,
    TENANT,
    { name: 'renamed', user_id: 'u-2', group_id: 7 },
    { apiKeyStore: store },
  ).call('PATCH', `/api/panel/api-keys/${key.id}`)
  assert.equal(out.status, 200, JSON.stringify(out.body))
  const saved = store.getById(key.id)
  assert.equal(saved.name, 'renamed')
  assert.equal(saved.user_id, 'u-1')
  assert.equal(saved.group_id, 1)

  const cleared = await makeHandler(root, TENANT, { user_id: null }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(cleared.status, 200)
  assert.equal(store.getById(key.id).user_id, 'u-1')
})

test('only admins set device_id_trust (relay key), on PATCH and create', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const tenantPatch = await makeHandler(root, TENANT, { device_id_trust: 'untrusted' }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(tenantPatch.status, 200, JSON.stringify(tenantPatch.body))
  assert.equal(store.getById(key.id).device_id_trust, 'trusted')
  assert.equal(tenantPatch.body.item.device_id_trust, 'trusted')
  const tenantCreate = await makeHandler(
    root,
    TENANT,
    { name: 'tenant-relay', device_id_trust: 'untrusted' },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(tenantCreate.status, 201, JSON.stringify(tenantCreate.body))
  assert.equal(store.getById(tenantCreate.body.item.id).device_id_trust, 'trusted')

  const adminPatch = await makeHandler(root, ADMIN, { device_id_trust: 'untrusted' }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(adminPatch.status, 200, JSON.stringify(adminPatch.body))
  assert.equal(adminPatch.body.item.device_id_trust, 'untrusted')
  assert.equal(store.getById(key.id).device_id_trust, 'untrusted')
  const adminBad = await makeHandler(root, ADMIN, { device_id_trust: 'relay' }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(adminBad.status, 400)
  assert.equal(adminBad.body.error.code, 'invalid_device_id_trust')
  const adminCreate = await makeHandler(
    root,
    ADMIN,
    { name: 'admin-relay', device_id_trust: 'untrusted' },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(adminCreate.status, 201, JSON.stringify(adminCreate.body))
  assert.equal(adminCreate.body.item.device_id_trust, 'untrusted')
})

test('tenant key scope only accepts its own slots, on PATCH and create', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const foreign = { group_type: 'anthropic', allowed_vms: ['vm-other'] }
  const missing = { group_type: 'anthropic', allowed_vms: ['vm-nope'] }

  const patchForeign = await makeHandler(root, TENANT, foreign, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(patchForeign.status, 400)
  assert.equal(patchForeign.body.error.code, 'key_vm_unknown')
  const patchMissing = await makeHandler(root, TENANT, missing, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.deepEqual(patchForeign.body, patchMissing.body)
  assert.equal(store.getById(key.id).group_type, 'all')

  const patchOwn = await makeHandler(
    root,
    TENANT,
    { group_type: 'anthropic', allowed_vms: ['vm-mine'] },
    { apiKeyStore: store },
  ).call('PATCH', `/api/panel/api-keys/${key.id}`)
  assert.equal(patchOwn.status, 200, JSON.stringify(patchOwn.body))
  assert.deepEqual(parseAllowedVms(store.getById(key.id).allowed_vms), ['vm-mine'])

  const before = store.list().length
  const createForeign = await makeHandler(root, TENANT, { name: 'x', ...foreign }, { apiKeyStore: store }).call(
    'POST',
    '/api/panel/api-keys',
  )
  assert.equal(createForeign.status, 400)
  assert.equal(createForeign.body.error.code, 'key_vm_unknown')
  assert.equal(store.list().length, before)

  const created = await makeHandler(
    root,
    TENANT,
    { name: 'new', user_id: 'u-2', group_id: 7, group_type: 'anthropic', allowed_vms: ['vm-mine'] },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(created.status, 201, JSON.stringify(created.body))
  const rec = store.getById(created.body.item.id)
  assert.equal(rec.user_id, 'u-1')
  assert.equal(rec.group_id, 1)
})

test('tenant cannot delete a self-created slot; admin still can', async (t) => {
  const root = makeProject(t)
  writeVm(root, {
    id: 'vm-mine',
    platform: 'anthropic',
    family: 'claude',
    owner_user_id: 'u-1',
    origin: 'user_created',
  })
  const tenantDel = await makeHandler(root, TENANT, {}, {}).call('DELETE', '/api/panel/vms/vm-mine')
  assert.equal(tenantDel.status, 403)
  assert.equal(tenantDel.body?.error?.code, 'forbidden')
  assert.ok(fs.existsSync(path.join(root, 'vms', 'vm-mine.json')))

  const adminDel = await makeHandler(root, ADMIN, {}, {}).call('DELETE', '/api/panel/vms/vm-mine')
  assert.equal(adminDel.status, 200, JSON.stringify(adminDel.body))
  assert.equal(adminDel.body?.data?.deleted, 'vm-mine')
})

test('only admins can create or switch keys to the API category', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const before = store.list().length
  const create = await makeHandler(root, TENANT, { name: 'direct', category: 'api' }, { apiKeyStore: store }).call(
    'POST',
    '/api/panel/api-keys',
  )
  assert.equal(create.status, 403)
  assert.equal(create.body.error.code, 'key_category_forbidden')
  assert.equal(store.list().length, before)

  const patch = await makeHandler(root, TENANT, { category: ' API ' }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(patch.status, 403)
  assert.equal(store.getById(key.id).category, 'oauth')

  const admin = await makeHandler(root, ADMIN, { category: 'api' }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(admin.status, 200, JSON.stringify(admin.body))
  assert.equal(store.getById(key.id).category, 'api')
})

test('admin key edits keep their own user_id while retaining group and slot controls', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const out = await makeHandler(
    root,
    ADMIN,
    { user_id: 'u-2', group_id: 7, group_type: 'anthropic', allowed_vms: ['vm-other'] },
    { apiKeyStore: store },
  ).call('PATCH', `/api/panel/api-keys/${key.id}`)
  assert.equal(out.status, 200, JSON.stringify(out.body))
  const saved = store.getById(key.id)
  assert.equal(saved.user_id, 'u-1')
  assert.equal(saved.group_id, 7)
  assert.deepEqual(parseAllowedVms(saved.allowed_vms), ['vm-other'])

  const created = await makeHandler(
    root,
    ADMIN,
    { name: 'for-u2', user_id: 'u-2', group_id: 7, group_type: 'anthropic', allowed_vms: ['vm-other'] },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(created.status, 201, JSON.stringify(created.body))
  const rec = store.getById(created.body.item.id)
  assert.equal(rec.user_id, 'u-1')
  assert.equal(rec.group_id, 7)
})

for (const who of [TENANT, ADMIN]) {
  test(`${who.panelRole} can limit their own key to listed models`, async (t) => {
    const { root, store, key } = await keyFixture(t)
    const call = (body, method, url) => makeHandler(root, who, body, { apiKeyStore: store }).call(method, url)
    const created = await call(
      { name: 'limited', allowed_models: [' claude-haiku-4-5 ', 'CLAUDE-HAIKU-4-5', ''] },
      'POST',
      '/api/panel/api-keys',
    )
    assert.equal(created.status, 201, JSON.stringify(created.body))
    assert.deepEqual(created.body.item.allowed_models, ['claude-haiku-4-5'])

    const patched = await call({ allowed_models: ['gpt-6-sol'] }, 'PATCH', `/api/panel/api-keys/${key.id}`)
    assert.equal(patched.status, 200, JSON.stringify(patched.body))
    assert.deepEqual(patched.body.item.allowed_models, ['gpt-6-sol'])
    const listed = await call(null, 'GET', '/api/panel/api-keys')
    assert.deepEqual(listed.body.keys.find((item) => item.id === key.id).allowed_models, ['gpt-6-sol'])
    const renamed = await call({ name: 'renamed' }, 'PATCH', `/api/panel/api-keys/${key.id}`)
    assert.deepEqual(renamed.body.item.allowed_models, ['gpt-6-sol'], 'omitted field keeps the list')

    const count = store.list().length
    const tooMany = Array.from({ length: 201 }, (_, i) => `model-${i}`)
    for (const bad of ['gpt-6-sol', [1], tooMany]) {
      const rejected = await call({ name: 'bad', allowed_models: bad }, 'POST', '/api/panel/api-keys')
      assert.equal(rejected.status, 400, JSON.stringify(rejected.body))
      assert.equal(rejected.body.error.code, 'invalid_allowed_models')
      const badPatch = await call({ allowed_models: bad }, 'PATCH', `/api/panel/api-keys/${key.id}`)
      assert.equal(badPatch.status, 400)
      assert.equal(badPatch.body.error.code, 'invalid_allowed_models')
    }
    assert.equal(store.list().length, count)
    assert.deepEqual(parseKeyAllowedModels(store.getById(key.id).allowed_models), ['gpt-6-sol'])

    const cleared = await call({ allowed_models: [] }, 'PATCH', `/api/panel/api-keys/${key.id}`)
    assert.equal(cleared.status, 200)
    assert.deepEqual(cleared.body.item.allowed_models, [])
  })
}

test('tenant key create/patch vm_pool_id guard; admin can set pool', async (t) => {
  const { root, store, key } = await keyFixture(t)
  const poolRepo = new VmPoolsRepo(store.db)
  const pool = createVmPool(poolRepo, { name: 'Shared Pool', vm_ids: [] })

  // 1. Tenant POST /api/panel/api-keys with non-empty vm_pool_id -> 403 key_pool_forbidden
  const countBefore = store.list().length
  const tenantCreateWithPool = await makeHandler(
    root,
    TENANT,
    { name: 'tenant-pool-key', vm_pool_id: pool.id },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(tenantCreateWithPool.status, 403, JSON.stringify(tenantCreateWithPool.body))
  assert.deepEqual(tenantCreateWithPool.body, {
    ok: false,
    error: { code: 'key_pool_forbidden', message: '只有管理员可以设置账号池' },
  })
  assert.equal(store.list().length, countBefore, 'did not write key to db on 403')

  // 2. Tenant POST /api/panel/api-keys without vm_pool_id or with null/empty string -> 201 success
  const tenantCreateEmpty = await makeHandler(
    root,
    TENANT,
    { name: 'tenant-empty-pool', vm_pool_id: '' },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(tenantCreateEmpty.status, 201, JSON.stringify(tenantCreateEmpty.body))
  const emptyKey = store.getById(tenantCreateEmpty.body.item.id)
  assert.equal(emptyKey.vm_pool_id, null)

  const tenantCreateNull = await makeHandler(
    root,
    TENANT,
    { name: 'tenant-null-pool', vm_pool_id: null },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(tenantCreateNull.status, 201, JSON.stringify(tenantCreateNull.body))
  const nullKey = store.getById(tenantCreateNull.body.item.id)
  assert.equal(nullKey.vm_pool_id, null)

  // 3. Admin POST with vm_pool_id -> 201 success
  const adminCreate = await makeHandler(
    root,
    ADMIN,
    { name: 'admin-pool-key', vm_pool_id: pool.id },
    { apiKeyStore: store },
  ).call('POST', '/api/panel/api-keys')
  assert.equal(adminCreate.status, 201, JSON.stringify(adminCreate.body))
  const adminKey = store.getById(adminCreate.body.item.id)
  assert.equal(adminKey.vm_pool_id, pool.id)

  // 4. Admin assigns pool to tenant key
  const adminPatchPool = await makeHandler(root, ADMIN, { vm_pool_id: pool.id }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(adminPatchPool.status, 200, JSON.stringify(adminPatchPool.body))
  assert.equal(store.getById(key.id).vm_pool_id, pool.id)

  // 5. Tenant PATCH with non-empty vm_pool_id -> 403 key_pool_forbidden
  const tenantPatchWithPool = await makeHandler(
    root,
    TENANT,
    { vm_pool_id: 'pool_other01' },
    { apiKeyStore: store },
  ).call('PATCH', `/api/panel/api-keys/${key.id}`)
  assert.equal(tenantPatchWithPool.status, 403, JSON.stringify(tenantPatchWithPool.body))
  assert.deepEqual(tenantPatchWithPool.body, {
    ok: false,
    error: { code: 'key_pool_forbidden', message: '只有管理员可以设置账号池' },
  })
  assert.equal(store.getById(key.id).vm_pool_id, pool.id, 'retained existing pool')

  // 6. Tenant PATCH with null or empty string vm_pool_id -> retains existing pool without error
  const tenantPatchNull = await makeHandler(
    root,
    TENANT,
    { name: 'renamed-by-tenant', vm_pool_id: null },
    { apiKeyStore: store },
  ).call('PATCH', `/api/panel/api-keys/${key.id}`)
  assert.equal(tenantPatchNull.status, 200, JSON.stringify(tenantPatchNull.body))
  const keyAfterTenantNull = store.getById(key.id)
  assert.equal(keyAfterTenantNull.name, 'renamed-by-tenant')
  assert.equal(keyAfterTenantNull.vm_pool_id, pool.id, 'pool was not wiped by tenant')

  // 7. Tenant PATCH without vm_pool_id -> retains existing pool
  const tenantPatchOmit = await makeHandler(root, TENANT, { max_concurrency: 5 }, { apiKeyStore: store }).call(
    'PATCH',
    `/api/panel/api-keys/${key.id}`,
  )
  assert.equal(tenantPatchOmit.status, 200, JSON.stringify(tenantPatchOmit.body))
  assert.equal(store.getById(key.id).vm_pool_id, pool.id)
})

async function usersFixture(t) {
  // The user routes read the 2FA flag through a bare `SettingsRepo()`, which
  // resolves the process-wide handle (`global: true`). Close it afterwards so
  // the handle and test schema do not outlive the test.
  const pgHandle = await openTestDatabase({ prefix: 'vm2api_t_ufix', global: true })
  t.after(() => pgHandle.close())
  const panelUsers = new PanelUserStore({ db: pgHandle.db })
  panelUsers.create({ username: 'boss', password: 'boss-pass-1', role: 'admin' })
  return panelUsers
}

test('changing a user role or disabling it ends that user panel sessions', async (t) => {
  const panelUsers = await usersFixture(t)
  const root = makeProject(t)
  for (const [i, patch] of [{ role: 'super' }, { enabled: false }].entries()) {
    const user = panelUsers.create({ username: `tenant${i}`, password: 'tenant-pass', role: 'user' })
    const token = createPanelSession(user.username, { role: 'user' })
    const other = createPanelSession('boss', { role: 'admin' })
    const out = await makeHandler(root, ADMIN, patch, { panelUsers }).call('PATCH', `/api/panel/users/${user.id}`)
    assert.equal(out.status, 200, JSON.stringify(out.body))
    assert.equal(verifyPanelSession(token), null, JSON.stringify(patch))
    assert.equal(verifyPanelSession(other)?.user, 'boss')
  }
})

test('unrelated user edits keep sessions alive', async (t) => {
  const panelUsers = await usersFixture(t)
  const root = makeProject(t)
  const user = panelUsers.create({ username: 'quota', password: 'tenant-pass', role: 'user' })
  const token = createPanelSession(user.username, { role: 'user' })
  const out = await makeHandler(root, ADMIN, { vm_create_quota: 3, role: 'user', enabled: true }, { panelUsers }).call(
    'PATCH',
    `/api/panel/users/${user.id}`,
  )
  assert.equal(out.status, 200, JSON.stringify(out.body))
  assert.equal(verifyPanelSession(token)?.user, 'quota')
})

test('deleting a user via route clears its 2FA enrollment and sessions', async (t) => {
  const panelUsers = await usersFixture(t)
  const root = makeProject(t)
  const call = (who, body, method, url) => makeHandler(root, who, body, { panelUsers }).call(method, url)

  const tenant = panelUsers.create({ username: 'twofa-user', password: 'tenant-pass', role: 'user' })
  t.after(() => clearAttempts(tenant.username))
  const { secret } = beginTwoFactorSetup(tenant.username)
  confirmTwoFactorSetup(tenant.username, generateCode(secret, new Date()))
  const session = createPanelSession(tenant.username, { role: 'user' })

  const beforeList = await call(ADMIN, null, 'GET', '/api/panel/users')
  assert.equal(beforeList.status, 200)
  assert.equal(beforeList.body.data.items.find((u) => u.id === tenant.id)?.two_factor, true)
  assert.equal(isTwoFactorEnabled(tenant.username), true)

  const del = await call(ADMIN, null, 'DELETE', `/api/panel/users/${tenant.id}`)
  assert.equal(del.status, 200, JSON.stringify(del.body))
  assert.equal(verifyPanelSession(session), null)
  assert.equal(isTwoFactorEnabled(tenant.username), false)
  assert.deepEqual(twoFactorStatus(tenant.username), {
    enabled: false,
    pending: false,
    confirmed_at: null,
    recovery_total: 0,
    recovery_remaining: 0,
    digits: 6,
    period: 30,
  })

  // Recreating a user with the same username must not inherit the deleted user's 2FA.
  const recreated = await call(
    ADMIN,
    { username: tenant.username, password: 'new-tenant-pass', role: 'super' },
    'POST',
    '/api/panel/users',
  )
  assert.equal(recreated.status, 201, JSON.stringify(recreated.body))
  const afterList = await call(ADMIN, null, 'GET', '/api/panel/users')
  assert.equal(afterList.body.data.items.find((u) => u.id === recreated.body.data.item.id)?.two_factor, false)
})

test('admin user routes show, set and validate user concurrency', async (t) => {
  const panelUsers = await usersFixture(t)
  const root = makeProject(t)
  const call = (who, body, method, url) => makeHandler(root, who, body, { panelUsers }).call(method, url)

  const created = await call(
    ADMIN,
    { username: 'heavy', password: 'heavy-pass', concurrency: 20 },
    'POST',
    '/api/panel/users',
  )
  assert.equal(created.status, 201, JSON.stringify(created.body))
  assert.equal(created.body.data.item.concurrency, 20)
  const id = created.body.data.item.id

  const listed = await call(ADMIN, {}, 'GET', '/api/panel/users')
  assert.equal(listed.body.data.items.find((u) => u.id === id).concurrency, 20)
  assert.equal(listed.body.data.items.find((u) => u.username === 'boss').concurrency, 5)

  const patched = await call(ADMIN, { concurrency: 3 }, 'PATCH', `/api/panel/users/${id}`)
  assert.equal(patched.status, 200, JSON.stringify(patched.body))
  assert.equal(patched.body.data.item.concurrency, 3)

  const unlimited = await call(ADMIN, { concurrency: 0 }, 'PATCH', `/api/panel/users/${id}`)
  assert.equal(unlimited.status, 200, JSON.stringify(unlimited.body))
  assert.equal(unlimited.body.data.item.concurrency, 0)
  const restored = await call(ADMIN, { concurrency: 3 }, 'PATCH', `/api/panel/users/${id}`)
  assert.equal(restored.status, 200, JSON.stringify(restored.body))

  for (const concurrency of [-1, 1001, 1.5, '4']) {
    const bad = await call(ADMIN, { concurrency }, 'PATCH', `/api/panel/users/${id}`)
    assert.equal(bad.status, 400, JSON.stringify(concurrency))
    assert.equal(bad.body.error.code, 'invalid_concurrency')
  }
  const badCreate = await call(
    ADMIN,
    { username: 'nope', password: 'nope-pass1', concurrency: -2 },
    'POST',
    '/api/panel/users',
  )
  assert.equal(badCreate.status, 400)
  assert.equal(badCreate.body.error.code, 'invalid_concurrency')
  assert.equal(panelUsers.getByUsername('nope'), null)
  assert.equal(panelUsers.getById(id).concurrency, 3)

  for (const who of [TENANT, { panelUser: 'ops', panelRole: 'super', panelUserId: 'u-ops' }]) {
    const denied = await call(who, { concurrency: 999 }, 'PATCH', `/api/panel/users/${id}`)
    assert.equal(denied.status, 403, who.panelRole)
  }
  assert.equal(panelUsers.getById(id).concurrency, 3)
})

test('test-models is readable by user and super; other routes stay closed', () => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(authorizePanelRoute('GET', '/api/panel/test-models', role).ok, true, role)
  }
  for (const role of ['user', 'super']) {
    for (const method of ['POST', 'PUT', 'DELETE']) {
      assert.equal(authorizePanelRoute(method, '/api/panel/test-models', role).ok, false, `${role} ${method}`)
    }
  }
  assert.equal(authorizePanelRoute('GET', '/api/panel/test-models/x', 'user').ok, false)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/test-schedule/default', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/test-chat', 'super').ok, false)
})

test('tenant test-models: own slot lists models, foreign slot 404s, refresh never goes live', async (t) => {
  const root = makeProject(t)
  // A listener standing in for the slot SOCKS5: any connection means a live catalog refresh ran.
  let dials = 0
  const socks = net.createServer((socket) => {
    dials += 1
    socket.destroy()
  })
  await new Promise((resolve) => socks.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise((resolve) => socks.close(resolve)))
  const proxy = { host: '127.0.0.1', port: socks.address().port }
  for (const [id, owner] of [
    ['vm-mine', 'u-1'],
    ['vm-other', 'u-2'],
  ]) {
    codexVm(root, id, owner)
    const file = path.join(root, 'vms', `${id}.json`)
    fs.writeFileSync(file, JSON.stringify({ ...JSON.parse(fs.readFileSync(file, 'utf8')), proxy }))
  }
  // Fresh catalog-version cache so a refresh never reaches the public registry.
  fs.writeFileSync(
    path.join(dataDir, 'codex-catalog-client.json'),
    JSON.stringify({ version: '0.160.0', fetched_at: new Date().toISOString() }),
  )

  const own = await makeHandler(root, TENANT, null).call('GET', '/api/panel/test-models?vm_id=vm-mine&refresh=1')
  assert.equal(own.status, 200, JSON.stringify(own.body))
  assert.equal(own.body.data.source, 'policy')
  assert.ok(Array.isArray(own.body.data.items) && own.body.data.items.length > 0, JSON.stringify(own.body.data))
  assert.equal(dials, 0)

  const foreign = await makeHandler(root, TENANT, null).call('GET', '/api/panel/test-models?vm_id=vm-other')
  assert.equal(foreign.status, 404)
  const missing = await makeHandler(root, TENANT, null).call('GET', '/api/panel/test-models?vm_id=vm-nope')
  assert.deepEqual(foreign.body, missing.body)

  const superUser = { panelUser: 'ops', panelRole: 'super', panelUserId: 'u-9' }
  const sup = await makeHandler(root, superUser, null).call('GET', '/api/panel/test-models?vm_id=vm-other&refresh=1')
  assert.equal(sup.status, 200)
  assert.equal(dials, 0)

  const admin = await makeHandler(root, ADMIN, null).call('GET', '/api/panel/test-models?vm_id=vm-other&refresh=1')
  assert.equal(admin.status, 200)
  assert.ok(dials > 0, 'admin refresh still goes live')
})

test('active usage query enforces slot ownership before reading credentials', async (t) => {
  const root = makeProject(t)
  claudeVm(root, 'vm-mine', 'u-1')
  claudeVm(root, 'vm-other', 'u-2')
  const url = (id) => `/api/panel/vms/${id}/usage/query`
  const foreign = await makeHandler(root, TENANT, {}).call('POST', url('vm-other'))
  assert.equal(foreign.status, 404)
  const own = await makeHandler(root, TENANT, {}).call('POST', url('vm-mine'))
  assert.equal(own.status, 400)
  assert.equal(own.body.error.code, 'no_oauth_token')
  const missing = await makeHandler(root, ADMIN, {}).call('POST', url('vm-missing'))
  assert.equal(missing.status, 404)
  const denied = await makeHandler(root, { ...TENANT, panelRole: 'super' }, {}).call('POST', url('vm-mine'))
  assert.equal(denied.status, 403)
})

function createFailClosedStubDb() {
  return {
    prepare: () => ({
      all: () => [],
      get: () => undefined,
      run: () => ({ changes: 1 }),
    }),
    exec: () => {},
  }
}

function makeFailClosedPanelReq(
  method,
  url,
  { role = 'user', panelUser = 'alice', panelUserId = null, body = null } = {},
) {
  const payload = body == null ? [] : [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))]
  const req = Readable.from(payload)
  req.method = method
  req.url = url
  req.headers = { host: '127.0.0.1:8787', origin: 'http://127.0.0.1:8787' }
  req.socket = { remoteAddress: '127.0.0.1' }
  req.panelUser = panelUser
  req.panelRole = role
  req.panelUserId = panelUserId
  req.panelVmCreateQuota = 2
  return req
}

function makeFailClosedRes() {
  return {
    status: 200,
    headers: {},
    body: null,
    setHeader(k, v) {
      this.headers[String(k).toLowerCase()] = v
    },
    getHeader(k) {
      return this.headers[String(k).toLowerCase()]
    },
    writeHead(status, headers = {}) {
      this.status = status
      for (const [k, v] of Object.entries(headers)) {
        this.headers[String(k).toLowerCase()] = v
      }
    },
    end(raw) {
      if (raw != null && this.body == null) {
        try {
          this.body = JSON.parse(String(raw))
        } catch {
          this.body = String(raw)
        }
      }
    },
  }
}

test('ProxyPool.panelSnapshot fails closed for role=user when ownerUserId is null or empty instead of leaking global proxies', (t) => {
  const dir = makeProject(t)
  const pool = new ProxyPool({ dataDir: dir, db: createFailClosedStubDb() })
  pool.importLines('socks5://10.0.0.1:1080\nsocks5://10.0.0.2:1080', { ownerUserId: null })
  pool.importLines('socks5://10.0.0.3:1080', { ownerUserId: 'usr_bob' })

  const adminSnap = pool.panelSnapshot({ role: 'admin', vms: [], nodes: [] })
  assert.equal(adminSnap.proxies.length, 3)

  for (const missing of [null, undefined, '', '   ']) {
    const tenantSnap = pool.panelSnapshot({ role: 'user', ownerUserId: missing, vms: [], nodes: [] })
    assert.deepEqual(tenantSnap.proxies, [], `role=user with ownerUserId=${JSON.stringify(missing)} must see 0 proxies`)
    assert.equal(tenantSnap.totals.total, 0)
  }

  const bobSnap = pool.panelSnapshot({ role: 'user', ownerUserId: 'usr_bob', vms: [], nodes: [] })
  assert.equal(bobSnap.proxies.length, 1)
  assert.equal(bobSnap.proxies[0].host, '10.0.0.3')
})

test('panel routes fail closed to __missing_tenant_id__ / 403 / 404 when role=user has missing panelUserId', async (t) => {
  const projectDir = makeProject(t)
  const vmsDir = path.join(projectDir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  fs.writeFileSync(
    path.join(vmsDir, 'vm-platform-1.json'),
    JSON.stringify({ id: 'vm-platform-1', status: 'running', owner_user_id: null }),
  )

  const proxyPool = new ProxyPool({ dataDir: projectDir, db: createFailClosedStubDb() })
  proxyPool.importLines('socks5://10.10.0.1:1080', { ownerUserId: null })

  const seenOwners = []
  const syncedTestSchedules = []

  const requestLog = {
    mutedErrorClasses: [],
    repo: {
      db: {},
      belongsToOwner(requestId, ownerId) {
        seenOwners.push(['belongsToOwner', requestId, ownerId])
        return false
      },
    },
    snapshot: () => ({ mode: 'normal', muted_error_classes: [] }),
    hasSuccessfulRequest({ owner_user_id }) {
      seenOwners.push(['hasSuccessfulRequest', owner_user_id])
      return owner_user_id == null
    },
    listDebug({ owner_user_id }) {
      seenOwners.push(['listDebug', owner_user_id])
      return owner_user_id == null ? [{ id: 'admin-debug-1' }] : []
    },
    queryNormal({ owner_user_id }) {
      seenOwners.push(['queryNormal', owner_user_id])
      return owner_user_id == null ? { items: [{ id: 'admin-row-1' }], total: 1 } : { items: [], total: 0 }
    },
    async aggregateAsync({ owner_user_id }) {
      seenOwners.push(['aggregateAsync', owner_user_id])
      return owner_user_id == null ? [{ requests: 99 }] : []
    },
    async windowStatsAsync({ owner_user_id }) {
      seenOwners.push(['windowStatsAsync', owner_user_id])
      return { total_requests: owner_user_id == null ? 99 : 0 }
    },
    getDebug(id, { owner_user_id } = {}) {
      seenOwners.push(['getDebug', id, owner_user_id])
      if (owner_user_id && owner_user_id !== 'admin') return null
      return { request_id: id, secret: 'admin-payload' }
    },
    async ownerBillingAsync({ ownerUserId }) {
      seenOwners.push(['ownerBillingAsync', ownerUserId])
      return { items: ownerUserId == null ? [{ id: 'vm-platform-1', total_cost: 42 }] : [], totals: {} }
    },
  }

  const handler = createPanelHandler({
    cfg: { paths: { project: projectDir, data: projectDir }, base_url: 'http://127.0.0.1:8787' },
    routingConfig: {},
    requestLog,
    attemptsRepo: {
      async listAsync() {
        return [{ attempt_no: 1, vm_id: 'vm-platform-1' }]
      },
    },
    proxyPool,
    apiKeyStore: {
      snapshot: () => ({
        keys: [{ id: 'key_admin', status: 'active', user_id: null }],
      }),
    },
    panelUsers: {
      getByUsername: () => ({ username: 'alice', role: 'user', vm_create_quota: 2 }),
      getById: () => null,
    },
    vmTestSchedule: {
      syncSchedules(input) {
        syncedTestSchedules.push(input)
        return { synced: input.vmIds?.length || 0 }
      },
    },
    readBody: async (req) => {
      const chunks = []
      for await (const c of req) chunks.push(c)
      const raw = Buffer.concat(chunks).toString('utf8')
      return raw ? JSON.parse(raw) : {}
    },
    json(res, status, body) {
      res.status = status
      res.body = body
    },
    requireAuth: () => true,
    requireAuthAsync: async () => true,
  })

  const call = async (method, url, opts = {}) => {
    const req = makeFailClosedPanelReq(method, url, opts)
    const res = makeFailClosedRes()
    await handler(req, res, new URL(url, 'http://127.0.0.1:8787'))
    return res
  }

  const normalRes = await call('GET', '/api/panel/request-logs')
  assert.equal(normalRes.status, 200)
  assert.deepEqual(normalRes.body?.items, [])

  const debugListRes = await call('GET', '/api/panel/request-logs?mode=debug')
  assert.equal(debugListRes.status, 200)
  assert.deepEqual(debugListRes.body?.items, [])

  const statsRes = await call('GET', '/api/panel/request-logs/stats')
  assert.equal(statsRes.status, 200)
  assert.equal(statsRes.body?.window?.total_requests, 0)

  const detailRes = await call('GET', '/api/panel/request-logs/req_secret_1')
  assert.equal(detailRes.status, 404)

  const attemptsRes = await call('GET', '/api/panel/request-logs/req_secret_1/attempts')
  assert.equal(attemptsRes.status, 404)

  const billingRes = await call('GET', '/api/panel/billing')
  assert.equal(billingRes.status, 200)
  assert.deepEqual(billingRes.body?.data?.items, [])

  const proxiesRes = await call('GET', '/api/panel/proxies')
  assert.equal(proxiesRes.status, 403)

  const importProxyRes = await call('POST', '/api/panel/proxies/import', {
    body: { text: 'socks5://10.20.0.1:1080' },
  })
  assert.equal(importProxyRes.status, 403)
  assert.equal(proxyPool.snapshot().proxies.length, 1, 'platform proxy pool must stay untouched')

  const schedAllRes = await call('POST', '/api/panel/test-schedule/sync', {
    body: { scope: 'all', schedule: { enabled: false } },
  })
  assert.equal(schedAllRes.status, 200)
  assert.deepEqual(syncedTestSchedules[0]?.vmIds, [])

  const schedIdsRes = await call('POST', '/api/panel/test-schedule/sync', {
    body: { scope: 'ids', vm_ids: ['vm-platform-1'], schedule: { enabled: false } },
  })
  assert.equal(schedIdsRes.status, 200)
  assert.deepEqual(syncedTestSchedules[1]?.vmIds, [])

  for (const entry of seenOwners) {
    const ownerArg = entry[entry.length - 1]
    assert.equal(ownerArg, '__missing_tenant_id__', `expected fail-closed sentinel for ${entry[0]}, got ${ownerArg}`)
  }
})
