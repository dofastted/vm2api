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
  const { createDatabase } = await import('../../src/lib/db/database.mjs')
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
  const db = createDatabase({ dbPath: path.join(tmpDir, 'test.sqlite') })
  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  t.after(async () => {
    await lifecycleTracker.stop()
    db.close()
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
  })
  lifecycleTracker.onCredentialLoaded({
    slotId: 'vm-02',
    provider: 'openai',
    credentialKey: 'openai:acc-b',
    authMethod: 'oauth',
    externalAccountId: 'acc-b',
    email: 'bob@example.com',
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

test('K8S cluster read listing allows super; mutations and probes are strictly admin-only', () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/cluster/k8s', 'admin').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/cluster/k8s', 'super').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/cluster/k8s', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/cluster/k8s/control-plane', 'super').ok, true)
  assert.equal(authorizePanelRoute('GET', '/api/panel/cluster/k8s/control-plane', 'user').ok, false)

  const adminOnly = [
    ['POST', '/api/panel/cluster/k8s'],
    ['POST', '/api/panel/cluster/k8s/probe'],
    ['GET', '/api/panel/cluster/k8s/k8s-1'],
    ['PATCH', '/api/panel/cluster/k8s/k8s-1'],
    ['DELETE', '/api/panel/cluster/k8s/k8s-1'],
    ['POST', '/api/panel/cluster/k8s/k8s-1/drain'],
    ['POST', '/api/panel/cluster/k8s/k8s-1/revoke'],
    ['POST', '/api/panel/cluster/k8s/k8s-1/crag-slots/slot-01/reconcile'],
    ['POST', '/api/panel/cluster/k8s/k8s-1/gemini-shards/shard-01/reconcile'],
  ]
  for (const [method, routePath] of adminOnly) {
    assert.equal(authorizePanelRoute(method, routePath, 'admin').ok, true, `admin ${method} ${routePath}`)
    assert.equal(authorizePanelRoute(method, routePath, 'super').ok, false, `super ${method} ${routePath}`)
    assert.equal(authorizePanelRoute(method, routePath, 'user').ok, false, `user ${method} ${routePath}`)
  }
})
