import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { fileURLToPath } from 'node:url'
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
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

// Shared with the Rust integration guards (integration_v1.rs / vm2-panel integration.rs tests).
const GOLDEN = JSON.parse(
  fs.readFileSync(
    fileURLToPath(new URL('../../../../test/fixtures/integration-guard-golden.json', import.meta.url)),
    'utf8',
  ),
)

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

test('remote IP normalization folds every IPv4-mapped IPv6 spelling and RFC 5952 forms (shared golden)', () => {
  for (const c of GOLDEN.ip_cases) {
    assert.equal(normalizeRemoteIp(c.input), c.normalized, `normalize ${c.input}`)
    assert.equal(isLoopbackAddress(c.input), c.loopback, `loopback ${c.input}`)
  }

  // allowed_ips entries and the socket address meet in the same canonical form
  for (const c of GOLDEN.allowed_ip_cases) {
    const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
    const { token } = store.createToken({ name: 'remote' })
    store.updateConfig({ allow_remote: true, allowed_ips: [c.allowed] })
    const ok = store.authenticate(makeReq({ headers: { authorization: `Bearer ${token}` }, remoteAddress: c.remote }))
    assert.equal(ok.ok, true, `${c.remote} must match allowed ${c.allowed}`)
    const denied = store.authenticate(
      makeReq({ headers: { authorization: `Bearer ${token}` }, remoteAddress: '2001:db8::99' }),
    )
    assert.equal(denied.code, 'ip_not_allowed')
  }

  // An allowlist stored before normalization (raw settings value) still matches the canonical caller
  const settings = memorySettings()
  settings.set('integration_api_config', { allow_remote: true, allowed_ips: ['2001:0DB8:0:0:0:0:0:1'] })
  const legacy = new IntegrationTokenStore({ settings, hashSecret: 'unit-secret', env: {} })
  const { token: legacyToken } = legacy.createToken({ name: 'legacy' })
  assert.equal(
    legacy.authenticate(makeReq({ headers: { authorization: `Bearer ${legacyToken}` }, remoteAddress: '2001:db8::1' }))
      .ok,
    true,
  )
})

test('integration token expires_at / expires_in_days reject non-string, non-numeric and out-of-range values (shared golden)', () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  for (const c of GOLDEN.expiry_cases) {
    const label = `${c.field}=${JSON.stringify(c.value)}`
    const create = () => store.createToken({ name: 'exp', [c.field]: c.value })
    if (c.valid) {
      const created = create()
      if (c.value != null) assert.ok(created.item.expires_at, `${label} sets an expiry`)
    } else {
      assert.throws(create, (err) => err.code === 'invalid_expires_at', `createToken ${label}`)
    }
  }
  const { item } = store.createToken({ name: 'patch-me' })
  for (const c of GOLDEN.expiry_cases.filter((x) => x.field === 'expires_at')) {
    const label = `updateToken expires_at=${JSON.stringify(c.value)}`
    if (c.valid) {
      assert.ok(store.updateToken(item.id, { expires_at: c.value }), label)
    } else {
      assert.throws(
        () => store.updateToken(item.id, { expires_at: c.value }),
        (e) => e.code === 'invalid_expires_at',
        label,
      )
    }
  }
})

test('integration and admin routes reject non-object JSON bodies with 400 invalid_json (shared golden)', async () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const writer = store.createToken({ name: 'writer', scopes: INTEGRATION_SCOPES })
  let delegated = 0
  const handlePanel = async (_req, res) => {
    delegated++
    res._integrationJson(res, 201, { ok: true, item: { id: 'key_x' } })
    return true
  }
  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }
  const handler = createIntegrationHandler({ tokenStore: store, handlePanel, json, readBody })
  for (const raw of GOLDEN.non_object_bodies) {
    for (const [method, p] of [
      ['POST', '/api/integration/v1/api-keys'],
      ['POST', '/api/integration/v1/vms'],
      ['POST', '/api/integration/v1/vms/package'],
    ]) {
      last = null
      await handler(
        makeReq({ method, path: p, headers: { authorization: `Bearer ${writer.token}` }, body: raw }),
        makeRes(),
        new URL(`http://127.0.0.1${p}`),
      )
      assert.equal(last?.status, 400, `${method} ${p} body ${raw}`)
      assert.equal(last.body.error.code, 'invalid_json')
    }
  }
  assert.equal(delegated, 0)

  // Empty body is still `{}` and reaches the panel
  await handler(
    makeReq({ method: 'POST', path: '/api/integration/v1/vms', headers: { authorization: `Bearer ${writer.token}` } }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/vms'),
  )
  assert.equal(delegated, 1)

  const { item } = store.createToken({ name: 'target' })
  for (const raw of GOLDEN.non_object_bodies) {
    for (const [method, p] of [
      ['PUT', '/api/panel/integration/config'],
      ['POST', '/api/panel/integration/tokens'],
      ['PATCH', `/api/panel/integration/tokens/${item.id}`],
    ]) {
      last = null
      await handleIntegrationAdminRoute(makeReq({ method, path: p, body: raw }), makeRes(), p, {
        tokenStore: store,
        json,
        readBody,
      })
      assert.equal(last?.status, 400, `${method} ${p} body ${raw}`)
      assert.equal(last.body.error.code, 'invalid_json')
    }
  }
})

test('api-key create/patch without keys:global is judged on the stored key merged with the patch (shared golden)', async () => {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 'unit-secret', env: {} })
  const scoped = store.createToken({ name: 'scoped', scopes: DEFAULT_INTEGRATION_SCOPES })
  const global = store.createToken({ name: 'global', scopes: INTEGRATION_SCOPES })
  const lookups = []
  const apiKeyStore = {
    async getByIdAsync(id) {
      lookups.push(id)
      const rec = Object.values(GOLDEN.stored_keys).find((k) => k.id === id)
      return rec ? structuredClone(rec) : null
    },
  }
  const delegated = []
  const handlePanel = async (req, res, url) => {
    const body = await req._integrationReadBody(req)
    delegated.push({ method: req.method, path: url.pathname, body })
    res._integrationJson(res, req.method === 'POST' ? 201 : 200, { ok: true, item: { id: 'key_out', ...body } })
    return true
  }
  let last = null
  const json = (_res, status, body) => {
    last = { status, body }
  }
  const handler = createIntegrationHandler({ tokenStore: store, apiKeyStore, handlePanel, json, readBody })

  for (const c of GOLDEN.key_scope_cases) {
    const existing = c.op === 'patch' ? GOLDEN.stored_keys[c.existing] : null
    const p = c.op === 'patch' ? `/api/integration/v1/api-keys/${existing.id}` : '/api/integration/v1/api-keys'
    const tok = c.allow_global ? global.token : scoped.token
    const before = delegated.length
    last = null
    await handler(
      makeReq({
        method: c.op === 'patch' ? 'PATCH' : 'POST',
        path: p,
        headers: { authorization: `Bearer ${tok}` },
        body: c.body,
      }),
      makeRes(),
      new URL(`http://127.0.0.1${p}`),
    )
    assert.equal(last?.status, c.status, `${c.name}: ${JSON.stringify(last?.body)}`)
    if (c.code) {
      assert.equal(last.body.error.code, c.code, c.name)
      assert.equal(delegated.length, before, `${c.name} must not reach the panel`)
    } else {
      assert.equal(delegated.length, before + 1, `${c.name} reaches the panel`)
    }
  }

  // Unknown key: 404 before delegation, same message as the panel route
  last = null
  await handler(
    makeReq({
      method: 'PATCH',
      path: '/api/integration/v1/api-keys/key_missing',
      headers: { authorization: `Bearer ${scoped.token}` },
      body: { name: 'x' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys/key_missing'),
  )
  assert.equal(last.status, 404)
  assert.equal(last.body.error.message, 'api key not found')

  // keys:global PATCH does not need (or read) the stored key
  const lookupsBefore = lookups.length
  await handler(
    makeReq({
      method: 'PATCH',
      path: '/api/integration/v1/api-keys/key_missing',
      headers: { authorization: `Bearer ${global.token}` },
      body: { name: 'x' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys/key_missing'),
  )
  assert.equal(lookups.length, lookupsBefore)

  // Without an apiKeyStore a scoped PATCH fails closed instead of skipping the check
  const bare = createIntegrationHandler({ tokenStore: store, handlePanel, json, readBody })
  await bare(
    makeReq({
      method: 'PATCH',
      path: '/api/integration/v1/api-keys/key_pvm',
      headers: { authorization: `Bearer ${scoped.token}` },
      body: { name: 'x' },
    }),
    makeRes(),
    new URL('http://127.0.0.1/api/integration/v1/api-keys/key_pvm'),
  )
  assert.equal(last.status, 503)
})

test('scoped PATCH on a real ApiKeyStore + panel handler keeps the stored scope', {
  skip: !getTestPgUrl(),
}, async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-int-patch-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({ id: 'vm-01', name: 'vm-01', platform: 'anthropic', owner_user_id: null, status: 'stopped' }),
  )
  const { db, close } = await openTestDatabase()
  try {
    const apiKeyStore = new ApiKeyStore({ db })
    const tokenStore = new IntegrationTokenStore({ db, hashSecret: 'unit-secret', env: {} })
    const { token } = tokenStore.createToken({ name: 'scoped', scopes: DEFAULT_INTEGRATION_SCOPES })
    let last = null
    const json = (_res, status, body) => {
      last = { status, body }
    }
    const handlePanel = createPanelHandler({
      getDb: () => db,
      integrationTokenStore: tokenStore,
      json,
      readBody,
      requireAuth: () => true,
      cfg: { paths: { project: root, data: root, root } },
      routingConfig: { concurrency: { default_key_concurrency: 20 } },
      apiKeyStore,
    })
    // Production wiring (server.mjs): the same ApiKeyStore backs the panel and the integration guard.
    const handleIntegration = createIntegrationHandler({ tokenStore, apiKeyStore, handlePanel, json, readBody })
    const call = async (method, p, body) => {
      last = null
      await handleIntegration(
        makeReq({ method, path: p, headers: { 'x-integration-token': token }, body }),
        makeRes(),
        new URL(`http://127.0.0.1${p}`),
      )
      return last
    }

    const created = await call('POST', '/api/integration/v1/api-keys', {
      name: 'vm-scoped',
      group_type: 'anthropic',
      allowed_vms: ['vm-01'],
    })
    assert.equal(created.status, 201, JSON.stringify(created.body))
    const id = created.body.data.id
    const tenant = await call('POST', '/api/integration/v1/api-keys', {
      name: 'tenant',
      permission_tier: 'tenant',
      owner_id: 'supplier-a',
      category: 'all',
      group_type: 'all',
    })
    assert.equal(tenant.status, 201, JSON.stringify(tenant.body))

    for (const body of [{ allowed_vms: [] }, { group_type: 'all' }, { owner_id: 'supplier-a' }]) {
      const res = await call('PATCH', `/api/integration/v1/api-keys/${id}`, body)
      assert.ok(res.status === 400 || res.status === 403, `${JSON.stringify(body)} -> ${res.status}`)
    }
    const stored = await apiKeyStore.getByIdAsync(id)
    assert.equal(stored.group_type, 'anthropic')
    assert.deepEqual(JSON.parse(stored.allowed_vms), ['vm-01'])

    const renamed = await call('PATCH', `/api/integration/v1/api-keys/${id}`, {
      name: 'renamed',
      status: 'active',
      rpm: 30,
    })
    assert.equal(renamed.status, 200, JSON.stringify(renamed.body))
    assert.equal(renamed.body.data.name, 'renamed')
    assert.deepEqual(renamed.body.data.allowed_vms, ['vm-01'])

    const tenantMove = await call('PATCH', `/api/integration/v1/api-keys/${tenant.body.data.id}`, {
      owner_id: 'supplier-b',
    })
    assert.equal(tenantMove.status, 403)
    const tenantRename = await call('PATCH', `/api/integration/v1/api-keys/${tenant.body.data.id}`, {
      name: 't2',
      rpm: 5,
    })
    assert.equal(tenantRename.status, 200, JSON.stringify(tenantRename.body))
    assert.equal((await apiKeyStore.getByIdAsync(tenant.body.data.id)).owner_id, 'supplier-a')
  } finally {
    await close()
    fs.rmSync(root, { recursive: true, force: true })
  }
})
