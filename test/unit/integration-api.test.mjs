import test from 'node:test'
import assert from 'node:assert/strict'
import { Readable } from 'node:stream'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import {
  DEFAULT_INTEGRATION_SCOPES,
  INTEGRATION_SCOPES,
  IntegrationTokenStore,
  isLoopbackAddress,
  normalizeRemoteIp,
} from '../../src/lib/admin/integration-tokens.mjs'
import {
  createIntegrationHandler,
  handleIntegrationAdminRoute,
  INTEGRATION_DELEGATED,
  INTEGRATION_TOKEN_ID,
  matchIntegrationRoute,
} from '../../src/lib/admin/integration-routes.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { AccountsRepo } from '../../src/lib/db/repos/accounts-repo.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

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

function makeReq({
  method = 'GET',
  path = '/api/integration/v1/ping',
  headers = {},
  remoteAddress = '127.0.0.1',
  body,
} = {}) {
  const chunks = body !== undefined ? [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))] : []
  const req = Readable.from(chunks)
  req.method = method
  req.url = path
  req.headers = Object.fromEntries(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]))
  req.socket = { remoteAddress }
  return req
}

function makeRes() {
  return {
    headers: {},
    headersSent: false,
    setHeader(k, v) {
      this.headers[k.toLowerCase()] = v
    },
  }
}

test('loopback address detection handles IPv4, IPv6, and IPv4-mapped IPv6 strictly', () => {
  assert.equal(isLoopbackAddress('127.0.0.1'), true)
  assert.equal(isLoopbackAddress('127.0.1.5'), true)
  assert.equal(isLoopbackAddress('::1'), true)
  assert.equal(isLoopbackAddress('::ffff:127.0.0.1'), true)
  assert.equal(isLoopbackAddress('10.0.0.5'), false)
  assert.equal(isLoopbackAddress('192.168.1.10'), false)
  assert.equal(isLoopbackAddress('::ffff:10.0.0.5'), false)
  assert.equal(isLoopbackAddress(''), false)
})

test('network boundary blocks non-loopback callers by default and ignores X-Forwarded-For', () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const { token } = store.createToken({ name: 'panel-sync' })

  const denied = store.authenticate(
    makeReq({
      headers: { authorization: `Bearer ${token}`, 'x-forwarded-for': '127.0.0.1' },
      remoteAddress: '10.10.0.5',
    }),
  )
  assert.equal(denied.ok, false)
  assert.equal(denied.status, 403)
  assert.equal(denied.code, 'loopback_only')

  // Loopback succeeds
  const local = store.authenticate(
    makeReq({
      headers: { authorization: `Bearer ${token}` },
      remoteAddress: '::ffff:127.0.0.1',
    }),
  )
  assert.equal(local.ok, true)
  assert.equal(local.token.name, 'panel-sync')

  // Remote enabled with allowlist enforces allowed_ips
  store.updateConfig({ allow_remote: true, allowed_ips: ['10.10.0.5'] })
  const allowedRemote = store.authenticate(
    makeReq({
      headers: { 'x-integration-token': token },
      remoteAddress: '::ffff:10.10.0.5',
    }),
  )
  assert.equal(allowedRemote.ok, true)

  const blockedRemote = store.authenticate(
    makeReq({
      headers: { 'x-api-key': token },
      remoteAddress: '10.10.0.99',
    }),
  )
  assert.equal(blockedRemote.ok, false)
  assert.equal(blockedRemote.code, 'ip_not_allowed')
})

test('token lifecycle supports custom auth header, disable, expiration, deletion, and env bootstrap', () => {
  const settings = memorySettings()
  const store = new IntegrationTokenStore({
    settings,
    hashSecret: 'unit-secret',
    env: {
      VM2API_INTEGRATION_TOKEN: 'sk-int-env-bootstrap-token-1234567890abcdef',
      VM2API_INTEGRATION_SCOPES: 'overview:read,vms:read',
    },
  })

  const listed = store.listTokens()
  assert.equal(listed.length, 1)
  assert.equal(listed[0].source, 'env')
  assert.deepEqual(listed[0].scopes, ['overview:read', 'vms:read'])

  store.updateConfig({ custom_auth_header: 'X-Custom-Control-Auth' })
  const envAuth = store.authenticate(
    makeReq({ headers: { 'x-custom-control-auth': 'Bearer sk-int-env-bootstrap-token-1234567890abcdef' } }),
  )
  assert.equal(envAuth.ok, true)
  assert.equal(envAuth.token.id, 'itok_env_default')

  const created = store.createToken({ name: 'ops', scopes: ['vms:read', 'proxies:read'] })
  assert.ok(created.token.startsWith('sk-int-'))
  assert.equal(created.item.name, 'ops')

  // Plaintext is not stored in settings
  const storedRaw = JSON.stringify(settings.get('integration_api_tokens'))
  assert.equal(storedRaw.includes(created.token), false)

  // Disable rejects auth
  store.updateToken(created.item.id, { enabled: false })
  const disabledAuth = store.authenticate(makeReq({ headers: { authorization: `Bearer ${created.token}` } }))
  assert.equal(disabledAuth.ok, false)
  assert.equal(disabledAuth.code, 'integration_token_disabled')

  // Re-enable with past expiry rejects auth
  store.updateToken(created.item.id, { enabled: true, expires_at: new Date(Date.now() - 10_000).toISOString() })
  const expiredAuth = store.authenticate(makeReq({ headers: { authorization: `Bearer ${created.token}` } }))
  assert.equal(expiredAuth.ok, false)
  assert.equal(expiredAuth.code, 'integration_token_expired')

  // Delete removes token
  assert.equal(store.deleteToken(created.item.id), true)
  const deletedAuth = store.authenticate(makeReq({ headers: { authorization: `Bearer ${created.token}` } }))
  assert.equal(deletedAuth.ok, false)
  assert.equal(deletedAuth.code, 'invalid_integration_token')
})

test('allowlist exposes only the five scoped capability domains and blocks sensitive admin paths', () => {
  // Allowed routes
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/ping')?.kind, 'ping')
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/overview')?.scope, 'overview:read')
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/vms')?.scope, 'vms:read')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/vms')?.panelPath, '/api/panel/vms/create')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/vms/vm-01/start')?.scope, 'vms:write')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/vms/vm-01/stop')?.scope, 'vms:write')
  assert.equal(matchIntegrationRoute('DELETE', '/api/integration/v1/vms/vm-01')?.scope, 'vms:write')
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/vms/vm-01/oauth/auth-url')?.scope,
    'credentials:write',
  )
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/vms/vm-01/oauth/exchange')?.scope,
    'credentials:write',
  )
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/vms/import')?.scope, 'credentials:write')
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/vms/afo-1/credential/clear')?.scope,
    'credentials:write',
  )
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/vms/afo-1/credential/clear')?.panelPath,
    '/api/panel/vms/afo-1/credential/clear',
  )
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/vms/afo-1/credential/clear'), null)
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/gemini/environments')?.panelPath, '/api/panel/gemini')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/gemini/environments')?.scope, 'vms:write')
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/gemini/environments/g1/stats')?.scope, 'vms:read')
  assert.equal(
    matchIntegrationRoute('GET', '/api/integration/v1/gemini/environments/g1/stats')?.panelPath,
    '/api/panel/gemini/environments/g1/stats',
  )
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/gemini/environments/g1/stats'), null)
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/gemini/environments/g1/fingerprint/reset')?.scope,
    'vms:write',
  )
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/gemini/environments/g1/fingerprint/reset')?.panelPath,
    '/api/panel/gemini/environments/g1/fingerprint/reset',
  )
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/gemini/environments/g1/fingerprint/reset'), null)
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/api-endpoints')?.scope, 'endpoints:read')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/api-endpoints')?.scope, 'endpoints:write')
  assert.equal(matchIntegrationRoute('DELETE', '/api/integration/v1/api-endpoints/ep_1')?.scope, 'endpoints:write')
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/gemini/environments/g1/authorization')?.scope,
    'credentials:write',
  )
  assert.equal(
    matchIntegrationRoute('PUT', '/api/integration/v1/gemini/environments/g1/authorization')?.scope,
    'credentials:write',
  )
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/proxies')?.scope, 'proxies:read')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/proxies/import')?.scope, 'proxies:write')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/proxies/px-1/probe')?.scope, 'proxies:write')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/proxies/px-1/bind')?.scope, 'proxies:write')
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/api-keys')?.scope, 'keys:read')
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/api-keys')?.scope, 'keys:write')
  assert.equal(matchIntegrationRoute('DELETE', '/api/integration/v1/api-keys/key_1')?.scope, 'keys:write')

  // Sensitive internal routes MUST NOT match
  const forbidden = [
    ['GET', '/api/integration/v1/users'],
    ['POST', '/api/integration/v1/update'],
    ['GET', '/api/integration/v1/backups'],
    ['GET', '/api/integration/v1/database/metrics'],
    ['GET', '/api/integration/v1/kernels'],
    ['GET', '/api/integration/v1/cluster/nodes'],
    ['POST', '/api/integration/v1/proxies/px-1/reveal'],
    ['POST', '/api/integration/v1/api-keys/key_1/reveal'],
    ['POST', '/api/integration/v1/vms/vm-01/shell-ticket'],
    ['GET', '/api/integration/v1/routing'],
    ['GET', '/api/panel/users'],
  ]
  for (const [m, p] of forbidden) {
    assert.equal(matchIntegrationRoute(m, p), null, `${m} ${p} must not be exposed`)
  }
})

test('integration handler enforces scopes, projects overview, and restricts global API keys', async () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const readOnly = store.createToken({ name: 'reader', scopes: ['overview:read', 'proxies:read'] })
  const scopedWriter = store.createToken({ name: 'scoped', scopes: DEFAULT_INTEGRATION_SCOPES })
  const globalWriter = store.createToken({ name: 'global', scopes: INTEGRATION_SCOPES })

  const delegatedCalls = []
  const handlePanel = async (req, res, url) => {
    assert.equal(req[INTEGRATION_DELEGATED], true)
    const parsedBody = req.method !== 'GET' ? await (req._integrationReadBody || readBody)(req) : null
    delegatedCalls.push({ method: req.method, path: url.pathname, body: parsedBody })
    if (url.pathname === '/api/panel/dashboard') {
      res._integrationJson(res, 200, {
        ok: true,
        data: {
          health: { status: 'ok', service: 'vm2api', base_url: 'http://secret-internal' },
          host: { hostname: 'internal-box', pid: 999 },
          routing: { internal: true },
          summary: { vm_count: 2, account_count: 2, today_cost: 12.5 },
          vms: [{ id: 'vm-01', name: 's1', status: 'running', inflight: 3, queue_depth: 1, private_secret: 'nope' }],
          billing: { today: { requests: 40, total_cost: 12.5 }, total: { requests: 100, total_cost: 50 } },
          ops: { tps: 42.3, requests: 40 },
        },
      })
      return true
    }
    if (url.pathname === '/api/panel/api-keys' && req.method === 'POST') {
      res._integrationJson(res, 201, {
        ok: true,
        item: {
          id: 'key_abc',
          name: parsedBody.name,
          key: 'sk-vm-plain-once',
          group_type: parsedBody.group_type,
          allowed_vms: parsedBody.allowed_vms || [],
        },
        note: 'plaintext stays recoverable via POST /api/panel/api-keys/:id/reveal',
      })
      return true
    }
    if (url.pathname === '/api/panel/vms/create') {
      res._integrationJson(res, 201, { ok: true, data: { vm: { id: 'vm-09', name: parsedBody.name } } })
      return true
    }
    return false
  }

  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }
  const handler = createIntegrationHandler({ tokenStore: store, handlePanel, json, readBody })

  // 1. Ping works for any valid token
  await handler(
    makeReq({ path: '/api/integration/v1/ping', headers: { authorization: `Bearer ${readOnly.token}` } }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/ping'),
  )
  assert.equal(last.status, 200)
  assert.equal(last.body.ok, true)
  assert.equal(last.body.data.service, 'vm2api')
  assert.deepEqual(last.body.data.token.scopes, ['overview:read', 'proxies:read'])

  // 2. Overview strips internal host/routing/vm private fields
  await handler(
    makeReq({ path: '/api/integration/v1/overview', headers: { authorization: `Bearer ${readOnly.token}` } }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/overview'),
  )
  assert.equal(last.status, 200)
  assert.equal(last.body.data.host, undefined)
  assert.equal(last.body.data.routing, undefined)
  assert.equal(last.body.data.vms[0].private_secret, undefined)
  assert.equal(last.body.data.vms[0].inflight, 3)

  // 3. Scope check blocks vms:write for readOnly token
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms',
      headers: { authorization: `Bearer ${readOnly.token}` },
      body: { name: 'test', platform: 'anthropic' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.code, 'scope_denied')

  // 4. Default token cannot mint unscoped global `all` key
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/api-keys',
      headers: { authorization: `Bearer ${scopedWriter.token}` },
      body: { name: 'bad-global', group_type: 'all' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.code, 'scope_denied')

  // 5. Default token CAN mint VM-scoped key; response envelope unwraps item and hides panel reveal note
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/api-keys',
      headers: { authorization: `Bearer ${scopedWriter.token}` },
      body: { name: 'scoped-k', group_type: 'anthropic', allowed_vms: ['vm-01'], injected_admin_field: 'drop-me' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys'),
  )
  assert.equal(last.status, 201)
  assert.equal(last.body.ok, true)
  assert.equal(last.body.note, undefined)
  assert.equal(last.body.data.key, 'sk-vm-plain-once')
  assert.deepEqual(last.body.data.allowed_vms, ['vm-01'])
  assert.equal(delegatedCalls.at(-1).body.injected_admin_field, undefined)

  // 6. Token with keys:global CAN mint global key
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/api-keys',
      headers: { authorization: `Bearer ${globalWriter.token}` },
      body: { name: 'global-k', group_type: 'all' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys'),
  )
  assert.equal(last.status, 201)
  assert.equal(last.body.data.group_type, 'all')

  // 7. VM create strips non-whitelisted internal fields
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms',
      headers: { authorization: `Bearer ${scopedWriter.token}` },
      body: { name: 'slot-a', platform: 'anthropic', node_id: 'node-secret', reserved_inventory: true },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms'),
  )
  assert.equal(last.status, 201)
  assert.equal(delegatedCalls.at(-1).body.node_id, undefined)
  assert.equal(delegatedCalls.at(-1).body.reserved_inventory, undefined)
})

test('panel ACL restricts /api/panel/integration/* strictly to admin role and admin route manages tokens', async () => {
  for (const [m, p] of [
    ['GET', '/api/panel/integration/config'],
    ['PUT', '/api/panel/integration/config'],
    ['GET', '/api/panel/integration/tokens'],
    ['POST', '/api/panel/integration/tokens'],
    ['DELETE', '/api/panel/integration/tokens/itok_123'],
  ]) {
    assert.equal(authorizePanelRoute(m, p, 'user').ok, false, `user must be denied ${m} ${p}`)
    assert.equal(authorizePanelRoute(m, p, 'super').ok, false, `super must be denied ${m} ${p}`)
    assert.equal(authorizePanelRoute(m, p, 'admin').ok, true, `admin must be allowed ${m} ${p}`)
  }

  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }

  await handleIntegrationAdminRoute(
    makeReq({
      method: 'POST',
      path: '/api/panel/integration/tokens',
      body: { name: 'ext-console', scopes: ['overview:read'] },
    }),
    makeRes(),
    '/api/panel/integration/tokens',
    { tokenStore: store, json, readBody },
  )
  assert.equal(last.status, 201)
  assert.ok(last.body.data.token.startsWith('sk-int-'))
  const id = last.body.data.item.id

  await handleIntegrationAdminRoute(
    makeReq({
      method: 'PUT',
      path: '/api/panel/integration/config',
      body: { allow_remote: true, allowed_ips: ['10.0.0.2'] },
    }),
    makeRes(),
    '/api/panel/integration/config',
    { tokenStore: store, json, readBody },
  )
  assert.equal(last.status, 200)
  assert.equal(last.body.data.allow_remote, true)
  assert.deepEqual(last.body.data.allowed_ips, ['10.0.0.2'])

  await handleIntegrationAdminRoute(
    makeReq({ method: 'DELETE', path: `/api/panel/integration/tokens/${id}` }),
    makeRes(),
    `/api/panel/integration/tokens/${id}`,
    { tokenStore: store, json, readBody },
  )
  assert.equal(last.status, 200)
  assert.equal(last.body.data.deleted, id)
})

test('integration package import enforces allowlist, multi-scope, proxies:write for inline proxy, and strips secrets', async () => {
  // Import routes matched; plaintext export routes strictly stay unexposed (null -> 404)
  assert.equal(matchIntegrationRoute('POST', '/api/integration/v1/vms/package')?.panelPath, '/api/panel/vms/package')
  assert.equal(
    matchIntegrationRoute('POST', '/api/integration/v1/gemini/package')?.panelPath,
    '/api/panel/gemini/package',
  )
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/vms/vm-01/package'), null)
  assert.equal(matchIntegrationRoute('PUT', '/api/integration/v1/vms/vm-01/package'), null)
  assert.equal(matchIntegrationRoute('GET', '/api/integration/v1/gemini/environments/g-1/package'), null)

  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'pkg-secret', env: {} })
  const onlyVms = store.createToken({ name: 'only-vms', scopes: ['vms:write'] })
  const onlyCreds = store.createToken({ name: 'only-creds', scopes: ['credentials:write'] })
  const noProxy = store.createToken({ name: 'no-proxy', scopes: ['vms:write', 'credentials:write'] })
  const full = store.createToken({ name: 'full', scopes: ['vms:write', 'credentials:write', 'proxies:write'] })

  const delegated = []
  const handlePanel = async (req, res, url) => {
    const body = await (req._integrationReadBody || readBody)(req)
    delegated.push({ path: url.pathname, body, tokenId: req[INTEGRATION_TOKEN_ID] })
    res._integrationJson(res, 201, {
      ok: true,
      data: {
        vm: { id: 'vm-01', password: 'should-be-stripped', access_token: 'secret-at' },
        fingerprint_preserved: true,
      },
    })
    return true
  }

  let last = null
  const handler = createIntegrationHandler({
    tokenStore: store,
    handlePanel,
    json: (_res, status, body) => {
      last = { status, body }
    },
    readBody,
  })

  const inlineProxyPkg = {
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: { platform: 'anthropic' },
    proxy: { kind: 'socks5', host: '198.51.100.55', port: 1080 },
    credential: null,
  }
  const localProxyPkg = { ...inlineProxyPkg, proxy: { kind: 'local' } }

  // Missing credentials:write -> 403
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms/package',
      headers: { authorization: `Bearer ${onlyVms.token}` },
      body: localProxyPkg,
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms/package'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.required_scope, 'credentials:write')

  // Missing vms:write -> 403
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/gemini/package',
      headers: { authorization: `Bearer ${onlyCreds.token}` },
      body: { ...inlineProxyPkg, proxy: null },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/gemini/package'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.required_scope, 'vms:write')

  // Inline proxy without proxies:write -> 403
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms/package',
      headers: { authorization: `Bearer ${noProxy.token}` },
      body: inlineProxyPkg,
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms/package'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.required_scope, 'proxies:write')

  // Local proxy without proxies:write -> 201 and secrets stripped
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms/package',
      headers: { authorization: `Bearer ${noProxy.token}` },
      body: localProxyPkg,
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms/package'),
  )
  assert.equal(last.status, 201)
  assert.equal(last.body.data.vm.password, undefined)
  assert.equal(last.body.data.vm.access_token, undefined)
  assert.equal(last.body.data.fingerprint_preserved, true)

  // Inline proxy WITH proxies:write -> 201
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/gemini/package',
      headers: { authorization: `Bearer ${full.token}` },
      body: { package: inlineProxyPkg },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/gemini/package'),
  )
  assert.equal(last.status, 201)
  assert.equal(delegated.at(-1).path, '/api/panel/gemini/package')
  assert.equal(delegated.at(-1).tokenId, full.item.id)

  // Envelope proxy_id override or auto_allocate_proxy bypasses inline proxy -> no proxies:write needed
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms/package',
      headers: { authorization: `Bearer ${noProxy.token}` },
      body: { package: inlineProxyPkg, proxy_id: 'px-existing' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms/package'),
  )
  assert.equal(last.status, 201)

  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/gemini/package',
      headers: { authorization: `Bearer ${noProxy.token}` },
      body: { package: inlineProxyPkg, auto_allocate_proxy: true },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/gemini/package'),
  )
  assert.equal(last.status, 201)

  // Bare package (non-envelope) with stray proxy_id still demands proxies:write
  await handler(
    makeReq({
      method: 'POST',
      path: '/api/integration/v1/vms/package',
      headers: { authorization: `Bearer ${noProxy.token}` },
      body: { ...inlineProxyPkg, proxy_id: 'px-existing' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms/package'),
  )
  assert.equal(last.status, 403)
  assert.equal(last.body.error.required_scope, 'proxies:write')
})

test('normalizeRemoteIp canonicalizes IPv4-mapped IPv6 and RFC 5952 IPv6 for loopback and allowlists', () => {
  assert.equal(normalizeRemoteIp('::FFFF:127.0.0.1'), '127.0.0.1')
  assert.equal(normalizeRemoteIp('0:0:0:0:0:ffff:127.0.0.1'), '127.0.0.1')
  assert.equal(normalizeRemoteIp('::ffff:7f00:1'), '127.0.0.1')
  assert.equal(normalizeRemoteIp('[::FFFF:10.0.0.5%eth0]'), '10.0.0.5')
  assert.equal(normalizeRemoteIp('2001:0DB8:0:0:0:0:0:1'), '2001:db8::1')
  assert.equal(isLoopbackAddress('::FFFF:127.0.0.1'), true)
  assert.equal(isLoopbackAddress('0:0:0:0:0:ffff:127.0.0.1'), true)
  assert.equal(isLoopbackAddress('::ffff:7f00:1'), true)

  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const tok = store.createToken({ name: 'ip-test', scopes: ['overview:read'] })
  store.updateConfig({ allow_remote: true, allowed_ips: ['10.0.0.5', '2001:0db8:0:0::1'] })

  const authV4Mapped = store.authenticate(
    makeReq({
      headers: { authorization: `Bearer ${tok.token}` },
      remoteAddress: '::FFFF:10.0.0.5',
    }),
  )
  assert.equal(authV4Mapped.ok, true)

  const authV6Expanded = store.authenticate(
    makeReq({
      headers: { authorization: `Bearer ${tok.token}` },
      remoteAddress: '2001:0DB8:0000:0000:0000:0000:0000:0001',
    }),
  )
  assert.equal(authV6Expanded.ok, true)
})

test('createToken rejects invalid or non-positive expires_in_days and admin routes reject array bodies', async () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  for (const badDays of [0, -5, '7d', false, true, {}, []]) {
    assert.throws(
      () => store.createToken({ name: 'bad-expiry', expires_in_days: badDays }),
      (err) => err?.code === 'invalid_expires_at',
      `expires_in_days=${JSON.stringify(badDays)} must not silently mint a non-expiring token`,
    )
  }
  const valid = store.createToken({ name: 'ok-expiry', expires_in_days: 7 })
  assert.ok(valid.item.expires_at)

  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }
  for (const [method, path] of [
    ['PUT', '/api/panel/integration/config'],
    ['POST', '/api/panel/integration/tokens'],
    ['PATCH', `/api/panel/integration/tokens/${valid.item.id}`],
  ]) {
    await handleIntegrationAdminRoute(makeReq({ method, path, body: ['not-an-object'] }), makeRes(), path, {
      tokenStore: store,
      json,
      readBody,
    })
    assert.equal(last.status, 400)
    assert.equal(last.body.error.code, 'invalid_json')
  }
})

test('integration handler blocks POST and PATCH API key scope widening without keys:global', async () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const scopedWriter = store.createToken({ name: 'scoped', scopes: DEFAULT_INTEGRATION_SCOPES })
  const globalWriter = store.createToken({ name: 'global', scopes: INTEGRATION_SCOPES })

  const handlePanel = async (req, res) => {
    const parsedBody = req.method !== 'GET' ? await (req._integrationReadBody || readBody)(req) : null
    res._integrationJson(res, req.method === 'POST' ? 201 : 200, {
      ok: true,
      item: { id: 'key_1', ...parsedBody },
    })
    return true
  }
  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }
  const handler = createIntegrationHandler({ tokenStore: store, handlePanel, json, readBody })
  const call = async (token, method, path, body) => {
    last = null
    await handler(
      makeReq({ method, path, headers: { authorization: `Bearer ${token}` }, body }),
      makeRes(),
      new URL(`http://127.0.0.1${path}`),
    )
    return last
  }

  // Array body rejected on sanitized integration route
  const arrRes = await call(scopedWriter.token, 'POST', '/api/integration/v1/api-keys', ['bad'])
  assert.equal(arrRes.status, 400)
  assert.equal(arrRes.body.error.code, 'invalid_json')

  // POST unscoped Gemini platform key or category:'all' without allowed_endpoints blocked without keys:global
  const gemUnscoped = await call(scopedWriter.token, 'POST', '/api/integration/v1/api-keys', {
    name: 'gem-all',
    group_type: 'gemini',
  })
  assert.equal(gemUnscoped.status, 400)
  assert.equal(gemUnscoped.body.error.code, 'key_resources_required')

  const catAllNoEp = await call(scopedWriter.token, 'POST', '/api/integration/v1/api-keys', {
    name: 'cat-all-no-ep',
    group_type: 'anthropic',
    category: 'all',
    allowed_vms: ['vm-01'],
  })
  assert.equal(catAllNoEp.status, 400)
  assert.equal(catAllNoEp.body.error.code, 'key_resources_required')

  // Scoped Gemini platform key succeeds
  const gemScoped = await call(scopedWriter.token, 'POST', '/api/integration/v1/api-keys', {
    name: 'gem-scoped',
    group_type: 'gemini',
    allowed_gemini_envs: ['gem-env-1'],
  })
  assert.equal(gemScoped.status, 201)

  // PATCH attempts to clear pins or switch category/group_type/owner_id into unscoped access are blocked
  for (const [patchBody, expectedCode, expectedStatus = 400] of [
    [{ allowed_vms: [] }, 'key_vms_required'],
    [{ allowed_endpoints: [], api_endpoint_id: null }, 'key_resources_required'],
    [{ allowed_gemini_envs: [] }, 'key_resources_required'],
    [{ permission_tier: 'resource', allowed_vms: [] }, 'key_resources_required'],
    [{ category: 'api' }, 'key_resources_required'],
    [{ category: 'all', allowed_vms: ['vm-01'] }, 'key_resources_required'],
    [{ group_type: 'gemini' }, 'key_resources_required'],
    [{ owner_id: null }, 'key_owner_required'],
    [{ permission_tier: 'platform' }, 'scope_denied', 403],
  ]) {
    const res = await call(scopedWriter.token, 'PATCH', '/api/integration/v1/api-keys/key_1', patchBody)
    assert.equal(res.status, expectedStatus, `PATCH ${JSON.stringify(patchBody)} status`)
    assert.equal(res.body.error.code, expectedCode, `PATCH ${JSON.stringify(patchBody)} code`)
  }

  // Benign status/quota PATCH without scope-widening fields continues to succeed without keys:global
  const benignPatch = await call(scopedWriter.token, 'PATCH', '/api/integration/v1/api-keys/key_1', {
    status: 'disabled',
    quota_usd: 25,
  })
  assert.equal(benignPatch.status, 200)
  assert.equal(benignPatch.body.data.status, 'disabled')

  // Token WITH keys:global is permitted to clear pins on PATCH
  const globalPatch = await call(globalWriter.token, 'PATCH', '/api/integration/v1/api-keys/key_1', {
    allowed_vms: [],
    group_type: 'all',
  })
  assert.equal(globalPatch.status, 200)
})

test('AccountsRepo persists platform, status, priority, rate_multiplier, schedulable and trims allocations on PG18', async (t) => {
  const testDb = await openTestDatabase({ prefix: 'accounts_repo_r12' })
  t.after(async () => {
    await testDb.close()
  })
  const repo = new AccountsRepo(testDb.db, { pgPool: testDb.pgPool })

  // 1. Sync insert + save preserves all scheduling/platform columns
  const insertedSync = repo.insert({
    account_id: 'acc-sync-1',
    vm_id: 'vm-1',
    email: 'sync@example.com',
    name: 'Sync Account',
    platform: 'openai',
    type: 'oauth',
    status: 'paused',
    priority: 15,
    rate_multiplier: 2.5,
    schedulable: false,
    max_concurrency: 4,
  })
  assert.equal(insertedSync.platform, 'openai')
  assert.equal(insertedSync.status, 'paused')
  assert.equal(insertedSync.priority, 15)
  assert.equal(insertedSync.rate_multiplier, 2.5)
  assert.equal(insertedSync.schedulable, false)

  const savedSync = repo.save({
    ...insertedSync,
    platform: 'gemini',
    status: 'cooling',
    priority: 80,
    rate_multiplier: 0.75,
    schedulable: true,
  })
  assert.equal(savedSync.platform, 'gemini')
  assert.equal(savedSync.status, 'cooling')
  assert.equal(savedSync.priority, 80)
  assert.equal(savedSync.rate_multiplier, 0.75)
  assert.equal(savedSync.schedulable, true)

  // 2. Async PG insertAsync + saveAsync + addAllocationAsync + removeAsync
  const insertedAsync = await repo.insertAsync({
    account_id: 'acc-async-1',
    vm_id: 'vm-2',
    email: 'async@example.com',
    platform: 'openai',
    status: 'disabled',
    priority: 90,
    rate_multiplier: 1.25,
    schedulable: false,
  })
  assert.equal(insertedAsync.platform, 'openai')
  assert.equal(insertedAsync.status, 'disabled')
  assert.equal(insertedAsync.priority, 90)
  assert.equal(insertedAsync.rate_multiplier, 1.25)
  assert.equal(insertedAsync.schedulable, false)

  const savedAsync = await repo.saveAsync({
    ...insertedAsync,
    platform: 'claude',
    status: 'active',
    priority: 35,
    rate_multiplier: 1.5,
    schedulable: true,
  })
  assert.equal(savedAsync.platform, 'claude')
  assert.equal(savedAsync.status, 'active')
  assert.equal(savedAsync.priority, 35)
  assert.equal(savedAsync.rate_multiplier, 1.5)
  assert.equal(savedAsync.schedulable, true)

  for (let i = 1; i <= 5; i += 1) {
    await repo.addAllocationAsync('acc-async-1', { source: `s-${i}`, tokens_in: i * 10 }, { max: 3 })
  }
  const recentAsync = await repo.recentAllocationsAsync('acc-async-1', 10)
  assert.deepEqual(
    recentAsync.map((r) => r.source),
    ['s-3', 's-4', 's-5'],
  )

  assert.equal(await repo.removeAsync('acc-async-1'), true)
  assert.equal(await repo.getAsync('acc-async-1'), null)
  assert.deepEqual(await repo.recentAllocationsAsync('acc-async-1', 10), [])

  repo.addAllocation('acc-sync-1', { source: 'sync-a', tokens_in: 5 }, { max: 2 })
  assert.equal(repo.remove('acc-sync-1'), true)
  assert.equal(repo.get('acc-sync-1'), null)
})
