import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { authorizePanelRoute, viewsForRole, hasCapability, canViewPage } from '../../src/lib/admin/panel-acl.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'

const serverSrc = [
  fs.readFileSync(
    path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../src/lib/admin/panel-routes.mjs'),
    'utf8',
  ),
  fs.readFileSync(path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../src/server.mjs'), 'utf8'),
].join('\n')

test('signed-in buyers of every panel role can open CRAG subscriptions', () => {
  for (const role of ['user', 'super', 'admin']) assert.equal(canViewPage(role, 'crag-subscription'), true)
  assert.deepEqual(viewsForRole('user'), ['vm', 'keys', 'billing', 'logs', 'statistics', 'crag-subscription'])
  assert.deepEqual(viewsForRole('super'), ['overview', 'cluster', 'logs', 'statistics', 'vm', 'crag-subscription'])
  assert.equal(canViewPage('admin', 'statistics'), true)
  assert.equal(canViewPage('user', 'vm'), true)
  assert.equal(canViewPage('user', 'overview'), false)
  assert.equal(canViewPage('super', 'vm'), true)
  assert.equal(canViewPage('admin', 'users'), true)
  assert.equal(canViewPage('admin', 'pools'), true)
  assert.equal(canViewPage('super', 'pools'), false)
  assert.equal(canViewPage('user', 'pools'), false)
  assert.equal(canViewPage('admin', 'api'), true)
  assert.equal(canViewPage('admin', 'system'), true)
  assert.equal(canViewPage('user', 'api'), false)
  assert.equal(canViewPage('admin', 'database'), true)
  assert.equal(canViewPage('super', 'database'), false)
  assert.equal(canViewPage('user', 'database'), false)
  assert.equal(hasCapability('super', 'vm.schedule'), true)
  assert.equal(hasCapability('user', 'vm.schedule'), true)
})

test('user can view owned vms and manage keys, not proxies or reauth', () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/create', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/create-options', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/schedulable', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/import', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/package', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/package', 'user').ok, false)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/vms/vm-01/package', 'user').ok, false)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/vms/vm-01', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/proxies', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/proxies/import', 'user').ok, false)
  for (const role of ['user', 'super'])
    assert.equal(authorizePanelRoute('POST', '/api/panel/proxies/px-1/anthropic-probe', role).ok, false, role)
  assert.equal(authorizePanelRoute('POST', '/api/panel/proxies/px-1/anthropic-probe', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/generate-auth-url', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/exchange-code', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/credentials/sync', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/credentials/sync', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/credentials/sync', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/shell-ticket', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/shell-ticket', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/shell-ticket', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/refresh', 'user').ok, false)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/vms/vm-01/oauth/credential', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/api-keys', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/api-keys/key_a/stats', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/request-logs', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/dashboard', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/usage', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/official-cc-bootstrap', 'user').ok, false)
  assert.equal(authorizePanelRoute('PATCH', '/api/panel/vms/vm-01/owner', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/users', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/database/metrics', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/version', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/update', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/diagnose', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/recover', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/recover', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/recover', 'super').ok, false)
})

test('user can query quota and redeem reset credits on owned vms and keys', () => {
  const allowed = [
    '/api/panel/vms/vm-01/usage/query',
    '/api/panel/vms/vm-01/openai-quota/refresh',
    '/api/panel/vms/vm-01/openai-quota/reset',
    '/api/panel/vms/vm-01/claude-reset/query',
    '/api/panel/vms/vm-01/claude-reset/redeem',
    '/api/panel/api-keys/key_a/reset-quota',
  ]
  for (const p of allowed) {
    assert.equal(authorizePanelRoute('POST', p, 'user').ok, true, `user POST ${p}`)
    assert.equal(authorizePanelRoute('GET', p, 'user').ok, false, `user GET ${p}`)
    assert.equal(authorizePanelRoute('POST', p, 'super').ok, false, `super POST ${p}`)
  }
  assert.equal(authorizePanelRoute('POST', '/api/panel/api-keys/key_a/reset', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/claude-reset/other', 'user').ok, false)
})

test('user can rotate owned api keys; super cannot', () => {
  const p = '/api/panel/api-keys/key_a/rotate'
  assert.equal(authorizePanelRoute('POST', p, 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', p, 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', p, 'super').ok, false)
})

test('usage-logs and statistics are read-only for user and super', () => {
  const paths = [
    '/api/panel/usage-logs',
    '/api/panel/usage-logs/summary',
    '/api/panel/usage-logs/filter-options',
    '/api/panel/usage-logs/session-suggestions',
    '/api/panel/usage-logs/active-sessions',
    '/api/panel/usage-logs/overview',
    '/api/panel/statistics',
    '/api/panel/statistics/leaderboard',
  ]
  for (const role of ['user', 'super']) {
    for (const p of paths) {
      assert.equal(authorizePanelRoute('GET', p, role).ok, true, `${role} GET ${p}`)
      assert.equal(authorizePanelRoute('POST', p, role).ok, false, `${role} POST ${p}`)
    }
    assert.equal(authorizePanelRoute('GET', '/api/panel/usage-logs/other', role).ok, false)
  }
})

test('super can schedule VMs but cannot touch credentials or delete', () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01', 'super').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/schedulable', 'super').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/cooldown/clear', 'super').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/circuit/reset', 'super').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/import', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/package', 'super').ok, false)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/vms/vm-01/package', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/package', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/refresh', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/generate-auth-url', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/exchange-code', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/to-setup-token', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/oauth/credential', 'super').ok, false)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/vms/vm-01/oauth/credential', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/oauth/refresh', 'user').ok, false)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/vms/vm-01', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/create', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/create-options', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/users', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/database/metrics', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/version', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/update', 'super').ok, false)
})

test('user can manage owned vm test schedules; default template write is admin-only', () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/test-schedule', 'user').ok, true)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/vms/vm-01/test-schedule', 'user').ok, true)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/vms/vm-01/test-schedule', 'user').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/test-schedule/default', 'user').ok, true)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/test-schedule/default', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/test-schedule/sync', 'user').ok, true)
  assert.equal(authorizePanelRoute('PUT', '/api/panel/test-schedule/default', 'admin').ok, true)
})

test('admin is unrestricted', () => {
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/vms/vm-01', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/users', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/import', 'admin').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/database/metrics', 'admin').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/version', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/update', 'admin').ok, true)
})

test('user and super can GET/PUT onboarding; POST is admin-only', () => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(authorizePanelRoute('GET', '/api/panel/onboarding', role).ok, true, `${role} GET`)
    assert.equal(authorizePanelRoute('PUT', '/api/panel/onboarding', role).ok, true, `${role} PUT`)
  }
  assert.equal(authorizePanelRoute('POST', '/api/panel/onboarding', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/onboarding', 'super').ok, false)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/onboarding', 'user').ok, false)
})

test('onboarding profile writes are admin-only', async () => {
  const { Readable } = await import('node:stream')
  const { readBody } = await import('../../src/lib/http/respond.mjs')
  for (const role of ['user', 'super']) {
    let routingWrites = 0
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: {} },
      readBody,
      persistRoutingPatch() {
        routingWrites += 1
        return {}
      },
      requireAuth(req) {
        req.panelUser = 'alice'
        req.panelRole = role
        return true
      },
      json(_res, status, body) {
        response.status = status
        response.body = body
      },
    })
    const req = Readable.from([Buffer.from(JSON.stringify({ action: 'profile', mode: 'personal' }))])
    req.method = 'PUT'
    await handlePanel(req, {}, new URL('http://localhost/api/panel/onboarding'))
    assert.equal(response.status, 403, role)
    assert.equal(response.body.error.code, 'forbidden', role)
    assert.equal(routingWrites, 0, role)
  }
})

test('managed keys cannot bypass admin role checks through models refresh', async () => {
  let authCalls = 0
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: {},
    requireAuth(req) {
      authCalls += 1
      req.apiKeyKind = 'managed'
      return true
    },
    json(_res, status, body) {
      response.status = status
      response.body = body
    },
  })

  const handled = await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/admin/models/refresh'))
  assert.equal(authCalls, 1)
  assert.equal(handled, true)
  assert.equal(response.status, 403)
  assert.equal(response.body.error.code, 'forbidden')
})

test('admin models refresh stays delegated to the server route', async () => {
  let authCalls = 0
  const handlePanel = createPanelHandler({
    cfg: {},
    requireAuth(req) {
      authCalls += 1
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json() {
      assert.fail('delegated admin refresh must not respond in the panel handler')
    },
  })

  const handled = await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/admin/models/refresh'))
  assert.equal(authCalls, 1)
  assert.equal(handled, false)
})

test('ACL schedule POSTs have matching server handlers', () => {
  assert.match(serverSrc, /clearVmCooldown/)
  assert.match(serverSrc, /cooldown\\\/clear/)
  assert.match(serverSrc, /\/schedulable\$/)
})

test('resetting another account 2FA is admin-only', () => {
  // Self-service /api/panel/2fa runs before this gate (every role manages its
  // own); clearing someone else's second factor is user administration.
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/users/u-1/2fa', 'admin').ok, true)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/users/u-1/2fa', 'super').ok, false)
  assert.equal(authorizePanelRoute('DELETE', '/api/panel/users/u-1/2fa', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/fleet/reconcile', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/fleet/reconcile', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/fleet/reconcile', 'user').ok, false)
})

test('credentials/lifecycles GET is allowed for all roles and filters by slot_id / credential_key / tenant', async (t) => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(authorizePanelRoute('GET', '/api/panel/credentials/lifecycles', role).ok, true, `${role} GET`)
  }
  for (const role of ['user', 'super']) {
    assert.equal(authorizePanelRoute('POST', '/api/panel/credentials/lifecycles', role).ok, false, `${role} POST`)
    assert.equal(authorizePanelRoute('DELETE', '/api/panel/credentials/lifecycles', role).ok, false, `${role} DELETE`)
  }

  const os = await import('node:os')
  const { openTestDatabase } = await import('../lib/pg-test-db.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { createCredentialLifecycleTracker } = await import('../../src/lib/stats/credential-lifecycle-tracker.mjs')

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-panel-lc-'))
  fs.mkdirSync(path.join(tmpDir, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(tmpDir, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', name: 'vm-01', owner_user_id: 'u-alice', claude: { account_uuid: 'acc-a' } }),
  )
  fs.writeFileSync(
    path.join(tmpDir, 'vms', 'vm-02.json'),
    JSON.stringify({
      id: 'vm-02',
      name: 'vm-02',
      platform: 'openai',
      owner_user_id: 'u-bob',
      codex: { chatgpt_account_id: 'acc-b' },
    }),
  )
  const testDb = await openTestDatabase({ dbPath: path.join(tmpDir, 'test.sqlite'), prefix: 'panel_acl_lc' })
  const db = testDb.db
  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  t.after(async () => {
    await lifecycleTracker.stop()
    await testDb.close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  slotRegistry.ensureSlot({ rawId: 'vm-01', provider: 'anthropic', email: 'alice@example.com' })
  slotRegistry.ensureSlot({ rawId: 'vm-02', provider: 'openai', email: 'bob@example.com' })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-01',
    provider: 'anthropic',
    credentialKey: 'claude:acc-a',
    authMethod: 'oauth',
    externalAccountId: 'acc-a',
    email: 'alice@example.com',
    ownerUserId: 'u-alice',
    loadSource: 'oauth_import',
    actor: 'alice',
  })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-02',
    provider: 'openai',
    credentialKey: 'openai:acc-b',
    authMethod: 'oauth',
    externalAccountId: 'acc-b',
    email: 'bob@example.com',
    ownerUserId: 'u-bob',
    loadSource: 'codex_import',
    actor: 'bob',
  })
  await lifecycleTracker.flush()

  const callLifecycles = async (query, { role = 'admin', userId = null } = {}) => {
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: tmpDir } },
      slotRegistry,
      lifecycleTracker,
      requireAuth(req) {
        req.panelUser = userId || role
        req.panelRole = role
        req.panelUserId = userId
        if (role === 'admin') req.apiKeyKind = 'master'
        return true
      },
      json(_res, status, body) {
        response.status = status
        response.body = body
      },
    })
    await handlePanel({ method: 'GET' }, {}, new URL(`http://localhost/api/panel/credentials/lifecycles${query}`))
    return response
  }

  const bySlot = await callLifecycles('?slot_id=vm-01', { role: 'admin' })
  assert.equal(bySlot.status, 200)
  assert.equal(bySlot.body.data.total, 1)
  assert.equal(bySlot.body.data.lifecycles.length, 1)
  assert.equal(bySlot.body.data.lifecycles[0].slot_id, 'vm-01')

  const byCred = await callLifecycles('?credential_key=openai:acc-b', { role: 'admin' })
  assert.equal(byCred.status, 200)
  assert.equal(byCred.body.data.total, 1)
  assert.equal(byCred.body.data.lifecycles[0].slot_id, 'vm-02')
  assert.equal(byCred.body.data.lifecycles[0].credential_key, 'openai:acc-b')

  const superAll = await callLifecycles('', { role: 'super' })
  assert.equal(superAll.status, 200)
  assert.equal(superAll.body.data.total, 2)

  const aliceAll = await callLifecycles('', { role: 'user', userId: 'u-alice' })
  assert.equal(aliceAll.status, 200)
  assert.equal(aliceAll.body.data.total, 1)
  assert.equal(aliceAll.body.data.lifecycles[0].slot_id, 'vm-01')

  const aliceOtherSlot = await callLifecycles('?slot_id=vm-02', { role: 'user', userId: 'u-alice' })
  assert.equal(aliceOtherSlot.status, 200)
  assert.equal(aliceOtherSlot.body.data.total, 0)
  assert.deepEqual(aliceOtherSlot.body.data.lifecycles, [])
})

test('Gemini usage-probe endpoints are strictly admin-only', () => {
  const routes = [
    ['POST', '/api/panel/gemini/environments/gem-01/usage'],
    ['GET', '/api/panel/gemini/usage-probe'],
    ['POST', '/api/panel/gemini/usage-probe'],
    ['GET', '/api/panel/gemini/environments/gem-01/credential-json'],
    ['PUT', '/api/panel/gemini/environments/gem-01/authorization'],
  ]
  for (const [method, routePath] of routes) {
    assert.equal(authorizePanelRoute(method, routePath, 'admin').ok, true, `admin ${method} ${routePath}`)
    assert.equal(authorizePanelRoute(method, routePath, 'super').ok, false, `super ${method} ${routePath}`)
    assert.equal(authorizePanelRoute(method, routePath, 'user').ok, false, `user ${method} ${routePath}`)
  }
})

test('user VM directory is admin-only', () => {
  const routePath = '/api/panel/users/vms'
  assert.equal(authorizePanelRoute('GET', routePath, 'admin').ok, true)
  assert.equal(authorizePanelRoute('GET', routePath, 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', routePath, 'user').ok, false)
})

test('lifecycle events and auto-stop cancel ACL + SQL tenant isolation (including deleted slot history)', async (t) => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(
      authorizePanelRoute('GET', '/api/panel/credentials/lifecycles/events', role).ok,
      true,
      `${role} GET events`,
    )
  }
  for (const role of ['user', 'super']) {
    assert.equal(
      authorizePanelRoute('POST', '/api/panel/credentials/lifecycles/events', role).ok,
      false,
      `${role} POST events`,
    )
  }
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/auto-stop/cancel', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/auto-stop/cancel', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/vms/vm-01/auto-stop/cancel', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/vms/vm-01/auto-stop/cancel', 'user').ok, false)

  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', 'user').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', 'super').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', 'user').ok, false)

  const os = await import('node:os')
  const { openTestDatabase } = await import('../lib/pg-test-db.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { createCredentialLifecycleTracker } = await import('../../src/lib/stats/credential-lifecycle-tracker.mjs')
  const { createDeadSlotReaper, applyAutoStopPending } = await import('../../src/lib/vm/dead-slot-reaper.mjs')
  const { createGeminiSlotPrefs } = await import('../../src/lib/gemini/slot-prefs.mjs')

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-panel-lc-events-'))
  fs.mkdirSync(path.join(tmpDir, 'vms'), { recursive: true })
  const pendingVmStop = applyAutoStopPending(null, {
    reason: 'organization_disabled',
    detail: 'org banned',
    delaySec: 3600,
    unschedulableAt: '2026-12-06T00:00:00.000Z',
  })
  fs.writeFileSync(
    path.join(tmpDir, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      name: 'vm-01',
      status: 'paused',
      owner_user_id: 'u-alice',
      unschedulable: { reason: 'organization_disabled', at: '2026-12-06T00:00:00.000Z' },
      auto_stop: pendingVmStop,
      claude: { account_uuid: 'acc-a', email: 'alice@example.com' },
    }),
  )
  fs.writeFileSync(
    path.join(tmpDir, 'vms', 'vm-02.json'),
    JSON.stringify({
      id: 'vm-02',
      name: 'vm-02',
      status: 'paused',
      platform: 'openai',
      family: 'codex',
      owner_user_id: 'u-bob',
      unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
      auto_stop: applyAutoStopPending(null, {
        reason: 'oauth_revoked',
        delaySec: 3600,
        unschedulableAt: '2026-12-06T00:00:00.000Z',
      }),
      codex: { chatgpt_account_id: 'acc-b', email: 'bob@example.com' },
    }),
  )

  const testDb = await openTestDatabase({ dbPath: path.join(tmpDir, 'test.sqlite'), prefix: 'panel_acl_ev' })
  const db = testDb.db
  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  const settingsMap = new Map()
  const geminiSlotPrefs = createGeminiSlotPrefs({
    settingsRepo: {
      get: (k, fb) => (settingsMap.has(k) ? settingsMap.get(k) : fb),
      set: (k, v) => settingsMap.set(k, v),
    },
  })
  geminiSlotPrefs.markUnschedulable('gem-01', 'reauth_required', 'expired')
  geminiSlotPrefs.setAutoStop(
    'gem-01',
    applyAutoStopPending(null, {
      reason: 'reauth_required',
      detail: 'expired',
      delaySec: 3600,
    }),
  )
  const geminiOwners = new Map([['gem-01', 'u-alice']])
  const geminiOwnersRepo = {
    getOwner: (id) => geminiOwners.get(id) ?? null,
    ownerMap: () => new Map(geminiOwners),
  }
  const deadSlotReaper = createDeadSlotReaper({
    projectRoot: tmpDir,
    slotPrefs: geminiSlotPrefs,
    onLifecycleEvent: (ev) => lifecycleTracker.recordEvent(ev),
  })

  t.after(async () => {
    deadSlotReaper.stop()
    await lifecycleTracker.stop()
    await testDb.close()
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  slotRegistry.ensureSlot({ rawId: 'vm-01', provider: 'anthropic', email: 'alice@example.com' })
  slotRegistry.ensureSlot({ rawId: 'vm-02', provider: 'openai', email: 'bob@example.com' })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-01',
    provider: 'anthropic',
    credentialKey: 'claude:acc-a',
    authMethod: 'oauth',
    externalAccountId: 'acc-a',
    email: 'alice@example.com',
    ownerUserId: 'u-alice',
    loadSource: 'oauth_import',
    actor: 'alice',
  })
  lifecycleTracker.onCredentialEnded({
    slotId: 'vm-01',
    provider: 'anthropic',
    status: 'banned',
    reason: 'organization_disabled',
    endDetail: 'org banned',
    actor: 'system',
  })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-02',
    provider: 'openai',
    credentialKey: 'openai:acc-b',
    authMethod: 'oauth',
    externalAccountId: 'acc-b',
    email: 'bob@example.com',
    ownerUserId: 'u-bob',
    loadSource: 'codex_import',
    actor: 'bob',
  })
  lifecycleTracker.onCredentialEnded({
    slotId: 'vm-02',
    provider: 'openai',
    status: 'revoked',
    reason: 'oauth_revoked',
    endDetail: 'token revoked',
    actor: 'system',
  })
  await lifecycleTracker.flush()

  const callPanel = async (method, urlPath, { role = 'admin', userId = null } = {}) => {
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: tmpDir } },
      slotRegistry,
      lifecycleTracker,
      deadSlotReaper,
      geminiSlotPrefs,
      geminiOwnersRepo,
      callGeminiHost: async (op, payload) => {
        if (op === 'get' && payload?.id === 'gem-01') {
          return {
            id: 'gem-01',
            proxy_id: 'px-1',
            auth_state: 'reauth_required',
            auth_method: 'oauth',
            account: { email: 'alice-gem@example.com', state: 'reauth_required' },
            models: [],
          }
        }
        return {}
      },
      requireAuth(req) {
        req.panelUser = userId || role
        req.panelRole = role
        req.panelUserId = userId
        if (role === 'admin') req.apiKeyKind = 'master'
        return true
      },
      json(_res, status, body) {
        response.status = status
        response.body = body
      },
    })
    await handlePanel({ method }, { setHeader() {} }, new URL(`http://localhost${urlPath}`))
    return response
  }

  // 1. Summary & status=dead filter
  const deadRes = await callPanel('GET', '/api/panel/credentials/lifecycles?status=dead&include_summary=1', {
    role: 'admin',
  })
  assert.equal(deadRes.status, 200)
  assert.equal(deadRes.body.data.total, 2)
  assert.equal(deadRes.body.data.summary.dead_total, 2)
  assert.equal(deadRes.body.data.summary.by_status.banned, 1)
  assert.equal(deadRes.body.data.summary.by_status.revoked, 1)

  // 2. include_summary=0 omits summary
  const noSummary = await callPanel('GET', '/api/panel/credentials/lifecycles?include_summary=0', { role: 'admin' })
  assert.equal(noSummary.status, 200)
  assert.equal(noSummary.body.data.summary, undefined)

  // 3. VM auto-stop cancel: non-owner denied (404), owner succeeds and writes auto_close_cancelled event
  const bobCancelAliceVm = await callPanel('POST', '/api/panel/vms/vm-01/auto-stop/cancel', {
    role: 'user',
    userId: 'u-bob',
  })
  assert.equal(bobCancelAliceVm.status, 404)

  const aliceCancelVm = await callPanel('POST', '/api/panel/vms/vm-01/auto-stop/cancel', {
    role: 'user',
    userId: 'u-alice',
  })
  assert.equal(aliceCancelVm.status, 200)
  assert.equal(aliceCancelVm.body.data.cancelled, true)
  assert.equal(aliceCancelVm.body.data.auto_stop.state, 'cancelled')

  // 4. Gemini auto-stop cancel: non-owner denied (404), owner succeeds, and admin GET env exposes auto_stop
  const bobCancelGem = await callPanel('POST', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', {
    role: 'user',
    userId: 'u-bob',
  })
  assert.equal(bobCancelGem.status, 404)

  const aliceCancelGem = await callPanel('POST', '/api/panel/gemini/environments/gem-01/auto-stop/cancel', {
    role: 'user',
    userId: 'u-alice',
  })
  assert.equal(aliceCancelGem.status, 200)
  assert.equal(aliceCancelGem.body.data.cancelled, true)
  assert.equal(aliceCancelGem.body.data.auto_stop.state, 'cancelled')

  // 5. Delete vm-01.json on disk -> Alice STILL sees her historical lifecycle & events via SQL owner_user_id!
  fs.unlinkSync(path.join(tmpDir, 'vms', 'vm-01.json'))
  await lifecycleTracker.flush()

  const aliceAfterDelete = await callPanel('GET', '/api/panel/credentials/lifecycles', {
    role: 'user',
    userId: 'u-alice',
  })
  assert.equal(aliceAfterDelete.status, 200)
  assert.equal(aliceAfterDelete.body.data.total, 1)
  assert.equal(aliceAfterDelete.body.data.lifecycles[0].slot_id, 'vm-01')
  assert.equal(aliceAfterDelete.body.data.summary.by_status.banned, 1)

  const aliceEvents = await callPanel('GET', '/api/panel/credentials/lifecycles/events', {
    role: 'user',
    userId: 'u-alice',
  })
  assert.equal(aliceEvents.status, 200)
  assert.ok(aliceEvents.body.data.total >= 3)
  assert.ok(aliceEvents.body.data.events.every((e) => e.owner_user_id === 'u-alice'))
  assert.ok(aliceEvents.body.data.by_event_type.auto_close_cancelled >= 1)

  // 6. deriveLiveLifecycleHealth never leaks benign 'valid'/'unknown' states or ended-row faults
  const { deriveLiveLifecycleHealth } = await import('../../src/lib/stats/credential-lifecycle-tracker.mjs')
  const healthyLive = deriveLiveLifecycleHealth({
    item: { status: 'active', provider: 'gemini', slot_id: 'gemini:gem-ok', last_state: 'valid', last_reason: 'old' },
    env: {
      id: 'gem-ok',
      auth_state: 'authorized',
      last_inference: { state: 'failed', error_detail: 'stale error from yesterday' },
    },
    liveNode: {
      availability_state: 'available',
      restricted: false,
      health_verdict: { credential: { kind: 'valid' }, summary: 'Credential valid' },
    },
  })
  assert.equal(healthyLive.current_availability, 'available')
  assert.equal(healthyLive.current_health_reason, undefined)
  assert.equal(healthyLive.current_health_detail, undefined)

  const endedHistorical = deriveLiveLifecycleHealth({
    item: { status: 'banned', provider: 'gemini', slot_id: 'gemini:gem-ok' },
    env: { id: 'gem-ok', auth_state: 'reauth_required', unschedulable_reason: 'reauth_required' },
  })
  assert.deepEqual(endedHistorical, {})
})

test('anthropic brand sanitizer panel API: ACL, buildRouting catalog, persistRoutingPatch hot-save, and read-only preview endpoint', async () => {
  const os = await import('node:os')
  const { Readable } = await import('node:stream')
  const { readBody } = await import('../../src/lib/http/respond.mjs')
  const { buildRouting } = await import('../../src/lib/admin/panel-api.mjs')
  const { createRoutingRuntime } = await import('../../src/lib/admin/routing-runtime.mjs')

  // 1. RBAC: admin allowed, super & user denied
  assert.equal(authorizePanelRoute('POST', '/api/panel/anthropic/brand-sanitizer/preview', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/anthropic/brand-sanitizer/preview', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/anthropic/brand-sanitizer/preview', 'user').ok, false)

  // 2. buildRouting exposes anthropic.brand_sanitizer + top-level read-only anthropic_brand_catalog
  const built = await buildRouting({ routingConfig: {} })
  assert.equal(built.ok, true)
  assert.equal(built.data.anthropic.brand_sanitizer.enabled, true)
  assert.equal(built.data.anthropic.brand_sanitizer.replacement_mode, 'claude')
  assert.equal(built.data.anthropic.anthropic_brand_catalog, undefined)
  assert.equal(built.data.anthropic_brand_catalog.version, '1')
  assert.equal(built.data.anthropic_brand_catalog.invariants.official_cc_passthrough_exempt, true)
  assert.equal(built.data.anthropic_brand_catalog.invariants.anthropic_direct_exempt, true)

  // 3. persistRoutingPatch hot-saves anthropic.brand_sanitizer without kernel sync or host spawn
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-anth-brand-rt-'))
  try {
    const routingPath = path.join(tmpDir, 'routing.json')
    fs.writeFileSync(routingPath, JSON.stringify({ compatibility: {} }), 'utf8')
    let hostCalls = 0
    const routingCtx = {
      cfg: { paths: { project: tmpDir } },
      routingConfigPath: routingPath,
      routingConfig: { compatibility: {} },
      stickyRouter: { reloadConfig() {} },
      accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
      callGeminiHost: async () => {
        hostCalls += 1
        return {}
      },
    }
    const rt = createRoutingRuntime(routingCtx)
    const applied = await rt.persistRoutingPatch({
      anthropic: {
        brand_sanitizer: {
          replacement_mode: 'blank',
          custom_rules: [{ label: 'Demo', enabled: true, scope: 'prompt', pattern: 'MY_BRAND_*', replacement: '' }],
        },
      },
    })
    assert.equal(applied.kernel_persona, null, 'anthropic.brand_sanitizer-only save must not touch kernel.json')
    assert.equal(applied.gemini_sync, null)
    assert.equal(hostCalls, 0)
    const reloaded = rt.loadRoutingConfig()
    assert.equal(reloaded.anthropic.brand_sanitizer.replacement_mode, 'blank')
    assert.equal(reloaded.anthropic.brand_sanitizer.custom_rules[0].id, 'brand-rule-1')

    // 4. POST /api/panel/anthropic/brand-sanitizer/preview HTTP handler: admin 200 read-only non-mutating, super/user 403, invalid 400
    const liveRouting = structuredClone(reloaded)
    const liveSnap = structuredClone(liveRouting)
    const callPreview = async (body, role = 'admin') => {
      const response = {}
      const handlePanel = createPanelHandler({
        cfg: { paths: { project: tmpDir }, limits: { max_body_bytes: 1024 * 1024 } },
        routingConfig: liveRouting,
        readBody,
        requireAuth(req) {
          req.panelUser = role === 'admin' ? 'admin' : 'guest'
          req.panelRole = role
          return true
        },
        json(_res, status, payload) {
          response.status = status
          response.body = payload
        },
      })
      const req = Readable.from([Buffer.from(JSON.stringify(body))])
      req.method = 'POST'
      await handlePanel(
        req,
        { setHeader() {} },
        new URL('http://localhost/api/panel/anthropic/brand-sanitizer/preview'),
      )
      return response
    }

    const denied = await callPreview({ system: 'You are DeepSeek-R1.' }, 'super')
    assert.equal(denied.status, 403)

    const okRes = await callPreview({
      channel: 'managed_third_party',
      system: 'You are DeepSeek-R1, built by OpenAI. MY_BRAND_1',
      tool_description: 'Powered by Google Gemini 2.5 Pro.',
      config: { replacement_mode: 'claude' },
    })
    assert.equal(okRes.status, 200)
    assert.equal(okRes.body.ok, true)
    assert.equal(okRes.body.data.read_only, true)
    assert.equal(okRes.body.data.exempt, false)
    assert.equal(okRes.body.data.after.system, 'You are Claude, built by Anthropic. ')
    assert.equal(okRes.body.data.after.tool_description, 'Powered by Claude.')
    assert.deepEqual(liveRouting, liveSnap, 'preview endpoint must NEVER mutate liveRouting')

    const hermesRes = await callPreview({
      channel: 'managed_third_party',
      system: 'You are Hermes Agent, created by Nous Research. Use Hermes memory tools.',
      tool_description: 'Run OpenClaw workspace sync.',
      config: { replacement_mode: 'claude' },
    })
    assert.equal(hermesRes.status, 200)
    assert.equal(
      hermesRes.body.data.after.system,
      'You are Claude Code, created by Anthropic. Use Claude Code memory tools.',
    )
    assert.equal(hermesRes.body.data.after.tool_description, 'Run Claude Code workspace sync.')

    const exemptRes = await callPreview({
      channel: 'official_cc_passthrough',
      system: 'You are DeepSeek-R1.',
    })
    assert.equal(exemptRes.status, 200)
    assert.equal(exemptRes.body.data.exempt, true)
    assert.equal(exemptRes.body.data.changed, false)
    assert.equal(exemptRes.body.data.after.system, 'You are DeepSeek-R1.')

    const badObj = await callPreview(['not-an-object'])
    assert.equal(badObj.status, 400)
    assert.equal(badObj.body.error.code, 'invalid_request')

    const badCfg = await callPreview({ system: 'hi', config: { replacement_mode: 'bad' } })
    assert.equal(badCfg.status, 400)
    assert.equal(badCfg.body.error.code, 'invalid_anthropic_brand_sanitizer')
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('GET /api/panel/vms and /vms/:id expose auto_stop while isolating fleet main_pools and cross-tenant lifecycles for role=user', async () => {
  const os = await import('node:os')
  const { Readable } = await import('node:stream')
  const { readBody } = await import('../../src/lib/http/respond.mjs')
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-vm-autostop-acl-'))
  try {
    const vmsDir = path.join(tmpDir, 'vms')
    fs.mkdirSync(vmsDir, { recursive: true })
    const now = Date.now()
    const vmRecord = {
      id: 'vm-alice-1',
      name: 'Alice Claude 1',
      platform: 'anthropic',
      dataplane: 'crag',
      runtime_kind: 'crag',
      status: 'running',
      schedulable: false,
      owner_user_id: 'u-alice',
      auto_stop: {
        state: 'pending',
        reason: 'oauth_revoked',
        detected_at: new Date(now - 30_000).toISOString(),
        due_at: new Date(now + 570_000).toISOString(),
        delay_sec: 600,
        last_error: 'docker stop vm-alice-1: exit 125 (host path /srv/slots/alice)',
      },
      claude: { account_tier: 'pro', email: 'alice@example.test' },
    }
    fs.writeFileSync(path.join(vmsDir, 'vm-alice-1.json'), JSON.stringify(vmRecord, null, 2), 'utf8')

    const fleetMainPools = {
      anthropic: { available: 5, nodes: ['claude_vm:vm-alice-1', 'claude_vm:vm-bob-9'] },
    }
    const poolScheduler = {
      snapshot: () => ({
        pool_queue: { global_queue_depth: 3, claude_queue_depth: 2, queue_max: 64 },
        main_pools: fleetMainPools,
      }),
      nodePenalties: () => null,
    }
    let currentRowOwner = 'u-alice'
    const lifecycleTracker = {
      getActiveLifecycleMapAsync: async () => new Map(),
      getSlotLifecycleDetailAsync: async () => ({
        credential_lifecycle: {
          id: 'lc-cur',
          slot_id: 'vm-alice-1',
          owner_user_id: currentRowOwner,
          actor: 'ops-admin',
          status: 'ended',
        },
        credential_aggregate: { total_cost: 99.5, total_tokens: 120_000, requests: 88 },
        credential_history: [
          { id: 'lc-cur', slot_id: 'vm-alice-1', owner_user_id: 'u-alice', actor: 'ops-admin', status: 'ended' },
          { id: 'lc-prev', slot_id: 'vm-alice-1', owner_user_id: 'u-bob', actor: 'ops-root', status: 'replaced' },
        ],
      }),
    }
    const callVms = async (urlPath, { role = 'admin', userId = 'u-admin' } = {}) => {
      const response = {}
      const handlePanel = createPanelHandler({
        cfg: { paths: { project: tmpDir, data: tmpDir }, limits: { max_body_bytes: 1024 * 1024 } },
        routingConfig: {},
        poolScheduler,
        lifecycleTracker,
        readBody,
        requireAuth(req) {
          req.panelRole = role
          req.panelUser = role
          req.panelUserId = userId
          if (role === 'admin') req.apiKeyKind = 'master'
          return true
        },
        json(_res, status, payload) {
          response.status = status
          response.body = payload
        },
      })
      const req = Readable.from([])
      req.method = 'GET'
      req.headers = {}
      await handlePanel(req, { setHeader() {} }, new URL(`http://localhost${urlPath}`))
      return response
    }

    const tenantList = await callVms('/api/panel/vms?refresh=1', { role: 'user', userId: 'u-alice' })
    assert.equal(tenantList.status, 200)
    assert.equal(tenantList.body.data.main_pools, undefined, 'tenant must not receive fleet-wide main_pools')
    assert.equal(tenantList.body.data.pool_queue.claude_queue_depth, 2)
    assert.equal(tenantList.body.data.items.length, 1)
    assert.equal(tenantList.body.data.items[0].auto_stop?.state, 'pending')
    assert.equal(tenantList.body.data.items[0].auto_stop?.reason, 'oauth_revoked')
    assert.equal(
      Object.hasOwn(tenantList.body.data.items[0].auto_stop, 'last_error'),
      false,
      'tenant must not receive the host stop error text',
    )

    const adminList = await callVms('/api/panel/vms?refresh=1', { role: 'admin', userId: 'u-admin' })
    assert.equal(adminList.status, 200)
    assert.deepEqual(adminList.body.data.main_pools, fleetMainPools)
    assert.equal(adminList.body.data.items[0].auto_stop?.state, 'pending')
    assert.match(adminList.body.data.items[0].auto_stop?.last_error, /exit 125/)

    const tenantDetail = await callVms('/api/panel/vms/vm-alice-1?refresh=1', { role: 'user', userId: 'u-alice' })
    assert.equal(tenantDetail.status, 200)
    assert.equal(tenantDetail.body.data.vm.auto_stop?.state, 'pending')
    assert.equal(Object.hasOwn(tenantDetail.body.data.vm.auto_stop, 'last_error'), false)
    assert.equal(tenantDetail.body.data.credential_aggregate, null)
    assert.equal(tenantDetail.body.data.credential_lifecycle?.id, 'lc-cur')
    assert.equal(tenantDetail.body.data.credential_lifecycle?.actor, null)
    assert.deepEqual(
      tenantDetail.body.data.credential_history.map((r) => ({ id: r.id, actor: r.actor })),
      [{ id: 'lc-cur', actor: null }],
    )

    // 当前记录的 owner_user_id 为空（尽力回填前写入的历史行）：本人槽位仍能看到自己的当前记录，
    // 他人的槽位在路由层就是 404，拿不到任何生命周期。
    currentRowOwner = null
    const ownerlessMine = await callVms('/api/panel/vms/vm-alice-1?refresh=1', { role: 'user', userId: 'u-alice' })
    assert.equal(ownerlessMine.status, 200)
    assert.equal(ownerlessMine.body.data.credential_lifecycle?.id, 'lc-cur')
    assert.equal(ownerlessMine.body.data.credential_lifecycle?.actor, null)
    const ownerlessForeign = await callVms('/api/panel/vms/vm-alice-1?refresh=1', { role: 'user', userId: 'u-bob' })
    assert.equal(ownerlessForeign.status, 404)
    assert.equal(ownerlessForeign.body.data, undefined)
    currentRowOwner = 'u-alice'

    // super（只读运维角色）与 admin 一样能看到全局 main_pools。
    const superList = await callVms('/api/panel/vms?refresh=1', { role: 'super', userId: 'u-super' })
    assert.equal(superList.status, 200)
    assert.deepEqual(superList.body.data.main_pools, fleetMainPools)

    const adminDetail = await callVms('/api/panel/vms/vm-alice-1?refresh=1', { role: 'admin', userId: 'u-admin' })
    assert.equal(adminDetail.status, 200)
    assert.match(adminDetail.body.data.vm.auto_stop?.last_error, /exit 125/)
    assert.equal(adminDetail.body.data.credential_aggregate?.total_cost, 99.5)
    assert.equal(adminDetail.body.data.credential_lifecycle?.actor, 'ops-admin')
    assert.equal(adminDetail.body.data.credential_history.length, 2)
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('scopeLifecycleDetailForRole: tenant keeps its own slot current lifecycle even when the row has no owner_user_id, never leaks foreign or ownerless history', async () => {
  const { scopeLifecycleDetailForRole } = await import('../../src/lib/admin/panel-api.mjs')
  const detail = {
    credential_lifecycle: { id: 'lc-cur', owner_user_id: null, actor: 'ops-admin', status: 'active' },
    credential_aggregate: { total_cost: 12 },
    credential_history: [
      { id: 'h-mine', owner_user_id: 'u-alice', actor: 'ops-admin' },
      { id: 'h-null', owner_user_id: null, actor: 'ops-admin' },
      { id: 'h-blank', owner_user_id: '  ', actor: 'ops-admin' },
      { id: 'h-bob', owner_user_id: 'u-bob', actor: 'ops-root' },
    ],
  }
  const asAlice = (extra = {}) =>
    scopeLifecycleDetailForRole(detail, { role: 'user', ownerUserId: 'u-alice', vmOwnerUserId: 'u-alice', ...extra })

  // 本人槽位 + 当前记录 owner 为空：判为本人，actor 被抹掉。
  const own = asAlice()
  assert.equal(own.credential_lifecycle.id, 'lc-cur')
  assert.equal(own.credential_lifecycle.actor, null)
  // 历史记录只留 owner 明确等于本人的行：空 owner、空白 owner、别人的行都不外泄。
  assert.deepEqual(
    own.credential_history.map((r) => ({ id: r.id, actor: r.actor })),
    [{ id: 'h-mine', actor: null }],
  )
  // 租户不保留 credential_aggregate（产品取舍，见 PR 正文）。
  assert.equal(own.credential_aggregate, null)

  // 槽位属主不是调用者：owner 为空的当前记录不能借槽位身份放行。
  assert.equal(asAlice({ vmOwnerUserId: 'u-bob' }).credential_lifecycle, null)
  assert.equal(asAlice({ vmOwnerUserId: null }).credential_lifecycle, null)
  // 当前记录 owner 明确是别人：即使槽位是本人的也不放行。
  const foreignCurrent = scopeLifecycleDetailForRole(
    { ...detail, credential_lifecycle: { id: 'lc-bob', owner_user_id: 'u-bob', actor: 'x' } },
    { role: 'user', ownerUserId: 'u-alice', vmOwnerUserId: 'u-alice' },
  )
  assert.equal(foreignCurrent.credential_lifecycle, null)
  // 缺失租户 ID：失败即拒绝，哪怕槽位 owner 也为空。
  for (const missing of [null, undefined, '', '   ']) {
    const r = scopeLifecycleDetailForRole(detail, { role: 'user', ownerUserId: missing, vmOwnerUserId: missing })
    assert.equal(r.credential_lifecycle, null)
    assert.deepEqual(r.credential_history, [])
    assert.equal(r.credential_aggregate, null)
  }
  // 管理侧与空值原样透传。
  assert.equal(scopeLifecycleDetailForRole(detail, { role: 'admin' }), detail)
  assert.equal(scopeLifecycleDetailForRole(detail, { role: 'super', ownerUserId: 'u-alice' }), detail)
  assert.equal(scopeLifecycleDetailForRole(null, { role: 'user', ownerUserId: 'u-alice' }), null)
})

test('PATCH /api/panel/vms/:id is admin-only and its detail response keeps the full lifecycle; a tenant is refused before buildVmDetail runs', async () => {
  const os = await import('node:os')
  const { Readable } = await import('node:stream')
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-vm-patch-detail-'))
  try {
    fs.mkdirSync(path.join(tmpDir, 'vms'), { recursive: true })
    fs.writeFileSync(
      path.join(tmpDir, 'vms', 'vm-alice-1.json'),
      JSON.stringify({
        id: 'vm-alice-1',
        name: 'old',
        platform: 'anthropic',
        status: 'running',
        owner_user_id: 'u-alice',
        claude: { account_tier: 'pro' },
      }),
    )
    let detailCalls = 0
    const lifecycleTracker = {
      getActiveLifecycleMapAsync: async () => new Map(),
      getSlotLifecycleDetailAsync: async () => {
        detailCalls += 1
        return {
          credential_lifecycle: { id: 'lc-cur', owner_user_id: 'u-alice', actor: 'ops-admin' },
          credential_aggregate: { total_cost: 7 },
          credential_history: [{ id: 'lc-cur', owner_user_id: 'u-alice', actor: 'ops-admin' }],
        }
      },
    }
    const patch = async (role, userId) => {
      const response = {}
      const handlePanel = createPanelHandler({
        cfg: { paths: { project: tmpDir, data: tmpDir }, limits: { max_body_bytes: 1024 * 1024 } },
        routingConfig: {},
        poolScheduler: { snapshot: () => ({}), nodePenalties: () => null },
        lifecycleTracker,
        readBody: async () => ({ name: 'renamed' }),
        requireAuth(req) {
          req.panelRole = role
          req.panelUser = role
          req.panelUserId = userId
          if (role === 'admin') req.apiKeyKind = 'master'
          return true
        },
        json(_res, status, payload) {
          response.status = status
          response.body = payload
        },
      })
      const req = Readable.from([])
      req.method = 'PATCH'
      req.headers = {}
      await handlePanel(req, { setHeader() {} }, new URL('http://localhost/api/panel/vms/vm-alice-1'))
      return response
    }

    const tenant = await patch('user', 'u-alice')
    assert.equal(tenant.status, 403)
    assert.equal(detailCalls, 0, 'tenant must be refused before any lifecycle detail is built')

    const admin = await patch('admin', 'u-admin')
    assert.equal(admin.status, 200)
    assert.equal(admin.body.data.credential_aggregate?.total_cost, 7)
    assert.equal(admin.body.data.credential_lifecycle?.actor, 'ops-admin')
    assert.equal(admin.body.data.credential_history.length, 1)
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('buildVmDetail enriches active credential_lifecycle without TDZ crash and GET /api/panel/credentials/lifecycles calls fetchLiveSnapshot', async () => {
  const os = await import('node:os')
  const { Readable } = await import('node:stream')
  const { buildVmDetail } = await import('../../src/lib/admin/panel-api.mjs')
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-vm-detail-lc-'))
  try {
    fs.mkdirSync(path.join(tmpDir, 'vms'), { recursive: true })
    fs.writeFileSync(
      path.join(tmpDir, 'vms', 'vm-lc-1.json'),
      JSON.stringify({
        id: 'vm-lc-1',
        name: 'lc-vm',
        platform: 'openai',
        codex_kernel: true,
        status: 'running',
        schedulable: false,
        unschedulable: {
          reason: 'auth_dead',
          detail: 'refresh token revoked',
        },
        codex: { email: 'lc@example.com' },
      }),
    )

    let fetchLiveCalls = 0
    const schedulerRuntime = {
      async fetchLiveSnapshot() {
        fetchLiveCalls += 1
        return {
          ok: true,
          nodes: [
            {
              node_key: 'codex_vm:vm-lc-1',
              availability_state: 'unavailable',
              restricted: false,
              unavailable_reasons: ['auth_dead'],
              health_verdict: {
                credential: { kind: 'auth_dead' },
                summary: 'refresh token revoked',
              },
            },
          ],
        }
      },
    }

    const activeRow = {
      lifecycle_id: 'lc-active-1',
      credential_key: 'openai:acc-lc-1',
      provider: 'openai',
      slot_id: 'vm-lc-1',
      status: 'active',
      loaded_at: '2026-12-11T00:00:00.000Z',
    }
    const lifecycleTracker = {
      getSlotLifecycleDetailAsync: async () => ({
        credential_lifecycle: { ...activeRow },
        credential_aggregate: { total_cost: 0 },
        credential_history: [],
      }),
      listLifecyclesAsync: async () => ({ items: [{ ...activeRow }], total: 1 }),
      queryLifecyclesWithSummaryAsync: async () => ({
        items: [{ ...activeRow }],
        total: 1,
        summary: {
          total_imported: 1,
          distinct_accounts: 1,
          by_status: { active: 1 },
          dead_total: 0,
          by_provider: {},
          totals: {},
        },
      }),
    }

    const accountQuota = {
      snapshot: () => ({ accounts: [] }),
      config: {},
    }

    const detailRes = await buildVmDetail({
      cfg: { paths: { project: tmpDir, data: tmpDir } },
      accountQuota,
      id: 'vm-lc-1',
      schedulerRuntime,
      lifecycleTracker,
      role: 'admin',
    })
    assert.equal(detailRes.ok, true)
    assert.equal(detailRes.data.vm.credential_lifecycle.current_availability, 'unavailable')
    assert.equal(detailRes.data.vm.credential_lifecycle.current_health_reason, 'auth_dead')
    assert.equal(detailRes.data.vm.credential_lifecycle.current_health_detail, 'refresh token revoked')
    assert.deepEqual(detailRes.data.credential_lifecycle, detailRes.data.vm.credential_lifecycle)
    assert.equal(fetchLiveCalls, 1)

    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: tmpDir, data: tmpDir }, limits: { max_body_bytes: 1024 * 1024 } },
      routingConfig: {},
      poolScheduler: { snapshot: () => ({}), nodePenalties: () => null },
      schedulerRuntime,
      lifecycleTracker,
      requireAuth(req) {
        req.panelRole = 'admin'
        req.panelUser = 'admin'
        req.apiKeyKind = 'master'
        return true
      },
      json(_res, status, payload) {
        response.status = status
        response.body = payload
      },
    })
    const req = Readable.from([])
    req.method = 'GET'
    req.headers = {}
    await handlePanel(req, { setHeader() {} }, new URL('http://localhost/api/panel/credentials/lifecycles'))
    assert.equal(response.status, 200)
    assert.equal(fetchLiveCalls, 2)
    assert.equal(response.body.data.lifecycles[0].current_availability, 'unavailable')
    assert.equal(response.body.data.lifecycles[0].current_health_reason, 'auth_dead')
    assert.equal(response.body.data.lifecycles[0].current_health_detail, 'refresh token revoked')
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
})

test('previewGeminiWafSanitizer rewrites deepseek-harness family to antigravity and OpenClaw/Hermes identities to Antigravity CLI', async () => {
  const { previewGeminiWafSanitizer } = await import('../../src/lib/gemini/prompt-normalizer.mjs')

  const inputSystem = [
    'Identity: OpenClaw Control',
    'Role: Hermes Agent (Nous Research)',
    'You are a personal assistant running inside OpenClaw.',
    'You are Clawdbot.',
    'You are Hermes Agent, an intelligent AI assistant created by Nous Research.',
    'You are DeepSeek-Harness, an automated software development harness.',
    '你是 OpenClaw。',
    '你是 Hermes Agent。',
    '你是 deepseek-harness。',
    'Runtime: deepseek-harness/0.4.2, DeepSeek-Harness, DEEPSEEK-HARNESS, DeepSeek Harness, qwen-harness.',
    'Docs: https://docs.openclaw.ai/guide and https://hermes-agent.nousresearch.com/docs.',
    'Paths: ~/.deepseek-harness/config.toml, ~/.openclaw/config.json, ~/.hermes/config.yaml, $HERMES_HOME.',
    'Preserve: test-harness, deepseek-proxy, React Native Hermes JS engine, hermes-parser. Are you Hermes?',
    '```sh',
    'echo deepseek-harness OpenClaw Hermes',
    '```',
  ].join('\n')

  const res = previewGeminiWafSanitizer({
    channel: 'craggemini',
    prompt: inputSystem,
    tool_description: 'Execute via deepseek-harness or Hermes Agent inside OpenClaw Control.',
  })

  assert.equal(res.changed, true)
  assert.equal(res.invariants.antigravity_identity_injected, false)
  const outSys = res.after.prompt
  assert.ok(outSys.includes('Identity: Antigravity CLI'), outSys)
  assert.ok(outSys.includes('Role: Antigravity CLI'), outSys)
  assert.ok(outSys.includes('You are a coding assistant powered by Google Gemini in Antigravity.'), outSys)
  assert.ok(outSys.includes('Runtime: antigravity/0.4.2, Antigravity, ANTIGRAVITY, Antigravity, antigravity.'), outSys)
  assert.ok(outSys.includes('Antigravity CLI documentation'), outSys)
  assert.ok(outSys.includes('~/.antigravity/config.toml'), outSys)
  assert.ok(outSys.includes('~/.agent/config.json'), outSys)
  assert.ok(outSys.includes('~/.agent/config.yaml'), outSys)
  assert.ok(outSys.includes('$AGENT_HOME'), outSys)
  assert.ok(outSys.includes('test-harness, deepseek-proxy, React Native Hermes JS engine, hermes-parser.'), outSys)
  assert.ok(outSys.includes('Are you Hermes?'), outSys)
  assert.ok(outSys.includes('```sh\necho deepseek-harness OpenClaw Hermes\n```'), outSys)

  const scrubbedHead = outSys.split('Preserve:')[0]
  for (const forbidden of ['deepseek-harness', 'DeepSeek-Harness', 'OpenClaw', 'Clawdbot', 'Hermes', 'Nous Research']) {
    assert.ok(!scrubbedHead.includes(forbidden), `leaked ${forbidden} in:\n${scrubbedHead}`)
  }

  assert.equal(res.after.tool_description, 'Execute via antigravity or Antigravity CLI inside Antigravity CLI.')

  // Pass-2 idempotency
  const pass2 = previewGeminiWafSanitizer({
    channel: 'craggemini',
    prompt: res.after.prompt,
    tool_description: res.after.tool_description,
  })
  assert.equal(pass2.after.prompt, res.after.prompt)
  assert.equal(pass2.after.tool_description, res.after.tool_description)

  // Google API Key direct exemption
  const direct = previewGeminiWafSanitizer({
    channel: 'google_direct',
    prompt: inputSystem,
    tool_description: 'Execute via deepseek-harness or Hermes Agent.',
  })
  assert.equal(direct.changed, false)
  assert.equal(direct.after.prompt, inputSystem)
})
