import assert from 'node:assert/strict'
import { EventEmitter, once } from 'node:events'
import http from 'node:http'
import net from 'node:net'
import test from 'node:test'
import {
  createPanelSessionAsync,
  extractPanelToken,
  verifyPanelSession,
  verifyPanelSessionAsync,
} from '../../src/lib/core/security.mjs'
import { createHandleAgentSessions } from '../../src/lib/protocol/handle-agent-sessions.mjs'
import { createKeySelfHandler } from '../../src/lib/protocol/key-self.mjs'
import { createResponsesWsHandler } from '../../src/lib/protocol/responses-ws.mjs'
import { handleUserCountTokens, handleUserUsage } from '../../src/lib/protocol/user-count-tokens.mjs'

function createFakePgSessionPool() {
  const rows = new Map()
  return {
    rows,
    async query(sql, params = []) {
      const text = String(sql)
      if (/INSERT INTO panel_sessions/i.test(text)) {
        const [tokenHash, username, role, userId, buyerJson, expMs] = params
        rows.set(tokenHash, {
          token_hash: tokenHash,
          username,
          role,
          user_id: userId,
          buyer_json: buyerJson,
          exp_ms: Number(expMs),
        })
        return { rowCount: 1, rows: [] }
      }
      if (/SELECT username, role, user_id, buyer_json/i.test(text)) {
        const hit = rows.get(params[0])
        return { rows: hit ? [hit] : [] }
      }
      if (/DELETE FROM panel_sessions/i.test(text)) {
        rows.delete(params[0])
        return { rowCount: 0, rows: [] }
      }
      return { rowCount: 0, rows: [] }
    },
  }
}

function makeAsyncRequireAuth(pgPool, { managedKeys = new Map(), gateOk = true } = {}) {
  return async (req, res, { keyGate = true } = {}) => {
    await new Promise((resolve) => setTimeout(resolve, 5))
    const auth = String(req.headers?.authorization || '')
    const bearer = auth.toLowerCase().startsWith('bearer ') ? auth.slice(7).trim() : ''
    const token = extractPanelToken(req) || bearer || String(req.headers?.['x-api-key'] || '')
    if (!token) {
      res.writeHead?.(401, { 'content-type': 'application/json' })
      res.end?.(JSON.stringify({ error: { code: 'missing_api_key' } }))
      res.status = 401
      res.body = { error: { code: 'missing_api_key' } }
      return false
    }
    const session = await verifyPanelSessionAsync(token, { pgPool, stateClient: null, mode: 'redis' })
    if (session) {
      req.panelUser = session.user
      req.panelRole = session.role || 'admin'
      return true
    }
    const rec = managedKeys.get(token)
    if (!rec) {
      res.writeHead?.(401, { 'content-type': 'application/json' })
      res.end?.(JSON.stringify({ error: { code: 'invalid_api_key' } }))
      res.status = 401
      res.body = { error: { code: 'invalid_api_key' } }
      return false
    }
    if (keyGate && !gateOk) {
      res.writeHead?.(429, { 'content-type': 'application/json' })
      res.end?.(JSON.stringify({ error: { code: 'key_concurrency_exceeded' } }))
      res.status = 429
      res.body = { error: { code: 'key_concurrency_exceeded' } }
      return false
    }
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = rec
    return true
  }
}

test('createKeySelfHandler prefers requireAuthAsync for remote PG panel sessions and keyGate:false managed keys', async () => {
  const pgPool = createFakePgSessionPool()
  const panelToken = await createPanelSessionAsync(
    'admin',
    60_000,
    { role: 'admin' },
    { pgPool, stateClient: null, mode: 'redis' },
  )
  assert.equal(verifyPanelSession(panelToken), null, 'remote PG session must not exist in sync local map')

  const exhaustedKey = 'sk-vm-async-exhausted-key-0001'
  const managedKeys = new Map([
    [
      exhaustedKey,
      {
        id: 'key_async01',
        status: 'quota_exhausted',
      },
    ],
  ])

  const handle = createKeySelfHandler({
    json(res, status, body) {
      res.status = status
      res.body = body
    },
    requireAuth: () => assert.fail('sync requireAuth must not be called when requireAuthAsync is wired'),
    requireAuthAsync: makeAsyncRequireAuth(pgPool, { managedKeys, gateOk: false }),
    apiKeyStore: {
      selfQuota: (rec) => ({ id: rec.id, status: rec.status }),
    },
    getUsageLogs: () => assert.fail('quota endpoint does not read usage logs'),
  })

  // 1) Remote PG panel session authenticates and receives 400 managed_key_required (not 401 invalid_api_key).
  const panelRes = {}
  await handle({ headers: { authorization: `Bearer ${panelToken}` } }, panelRes, new URL('http://local/v1/me/quota'))
  assert.equal(panelRes.status, 400)
  assert.equal(panelRes.body?.error?.code, 'managed_key_required')

  // 2) Managed key passes via requireAuthAsync with keyGate:false even when gateOk is false.
  const keyRes = {}
  await handle({ headers: { authorization: `Bearer ${exhaustedKey}` } }, keyRes, new URL('http://local/v1/me/quota'))
  assert.equal(keyRes.status, 200)
  assert.equal(keyRes.body?.id, 'key_async01')
  assert.equal(keyRes.body?.status, 'quota_exhausted')
})

test('handleUserUsage and handleUserCountTokens await requireAuthAsync for remote panel sessions and async key gates', async () => {
  const pgPool = createFakePgSessionPool()
  const panelToken = await createPanelSessionAsync(
    'admin',
    60_000,
    { role: 'admin' },
    { pgPool, stateClient: null, mode: 'redis' },
  )
  const requireAuthAsync = makeAsyncRequireAuth(pgPool, { gateOk: false })

  // 1) /v1/usage with remote panel session passes auth and proceeds to platform validation (400 invalid_platform).
  const usageCalls = []
  await handleUserUsage(
    { url: '/v1/usage?platform=bad', headers: { authorization: `Bearer ${panelToken}` } },
    {},
    {
      json: (_res, status, body) => usageCalls.push({ status, body }),
      requireAuth: () => assert.fail('sync requireAuth must not be called on /v1/usage'),
      requireAuthAsync,
    },
  )
  assert.equal(usageCalls[0]?.status, 400)
  assert.equal(usageCalls[0]?.body?.error?.code, 'invalid_platform')

  // 2) /v1/messages/count_tokens with remote panel session passes auth and estimates local tokens.
  const countCalls = []
  await handleUserCountTokens(
    { url: '/v1/messages/count_tokens', headers: { authorization: `Bearer ${panelToken}` } },
    {},
    {
      json: (_res, status, body) => countCalls.push({ status, body }),
      readBody: async () => ({
        model: 'gemini-2.5-pro',
        messages: [{ role: 'user', content: 'hello world' }],
      }),
      requireAuth: () => assert.fail('sync requireAuth must not be called on count_tokens'),
      requireAuthAsync,
      cfg: { paths: { project: '/tmp/nonexistent' }, limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true } }),
    },
  )
  assert.equal(countCalls[0]?.status, 200)
  assert.equal(typeof countCalls[0]?.body?.input_tokens, 'number')

  // 3) Unauthenticated request is rejected before readBody runs.
  let bodyRead = false
  const deniedCalls = []
  await handleUserCountTokens(
    { url: '/v1/messages/count_tokens', headers: {} },
    {},
    {
      json: (_res, status, body) => deniedCalls.push({ status, body }),
      readBody: async () => {
        bodyRead = true
        return {}
      },
      requireAuth: () => assert.fail('sync requireAuth must not be called'),
      requireAuthAsync,
      cfg: { paths: { project: '/tmp/nonexistent' }, limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true } }),
    },
  )
  assert.equal(bodyRead, false)
  assert.equal(deniedCalls.length, 0)
})

test('createResponsesWsHandler awaits requireAuthAsync during WebSocket upgrade and tolerates mid-auth client reset', async (t) => {
  const pgPool = createFakePgSessionPool()
  const panelToken = await createPanelSessionAsync(
    'admin',
    60_000,
    { role: 'admin' },
    { pgPool, stateClient: null, mode: 'redis' },
  )
  let holdAuthResolve = null
  const baseAsyncAuth = makeAsyncRequireAuth(pgPool)

  const wsHandler = createResponsesWsHandler({
    handleProtocol: async (_req, res) => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ id: 'resp_ok', object: 'response', status: 'completed', output: [] }))
    },
    requireAuth: () => assert.fail('sync requireAuth must not run when requireAuthAsync is provided'),
    requireAuthAsync: async (req, res) => {
      if (req.headers['x-hold-auth'] === '1') {
        await new Promise((resolve) => {
          holdAuthResolve = resolve
        })
      }
      return baseAsyncAuth(req, res)
    },
    json: (res, status, body) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(body))
    },
    getRouting: () => ({}),
  })

  const server = http.createServer((_req, res) => {
    res.writeHead(404)
    res.end()
  })
  server.on('upgrade', (req, socket, head) => {
    if (!wsHandler.handleUpgrade(req, socket, head)) socket.destroy()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => server.close())
  const { port } = server.address()

  const probeWsUpgrade = (headers) =>
    new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1',
        port,
        path: '/v1/responses',
        headers: {
          Connection: 'Upgrade',
          Upgrade: 'websocket',
          'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
          'Sec-WebSocket-Version': '13',
          ...headers,
        },
      })
      req.once('upgrade', (res, socket) => {
        socket.destroy()
        resolve({ upgraded: true, status: res.statusCode })
      })
      req.once('response', (res) => {
        res.resume()
        resolve({ upgraded: false, status: res.statusCode })
      })
      req.once('error', reject)
      req.end()
    })

  // 1) Valid remote PG panel session upgrades cleanly (101 Switching Protocols) via requireAuthAsync.
  const okUpgrade = await probeWsUpgrade({ Authorization: `Bearer ${panelToken}` })
  assert.equal(okUpgrade.upgraded, true)
  assert.equal(okUpgrade.status, 101)

  // 2) Invalid credentials get HTTP 401 response over the upgrade socket.
  const badUpgrade = await probeWsUpgrade({ Authorization: 'Bearer kin-panel-forged-token' })
  assert.equal(badUpgrade.upgraded, false)
  assert.equal(badUpgrade.status, 401)

  // 3) Mid-auth client TCP reset does not leak an unhandled socket error or upgrade a dead socket.
  const rawSock = net.connect(port, '127.0.0.1')
  await once(rawSock, 'connect')
  rawSock.write(
    [
      'GET /v1/responses HTTP/1.1',
      `Host: 127.0.0.1:${port}`,
      'Upgrade: websocket',
      'Connection: Upgrade',
      'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==',
      'Sec-WebSocket-Version: 13',
      `Authorization: Bearer ${panelToken}`,
      'X-Hold-Auth: 1',
      '',
      '',
    ].join('\r\n'),
  )
  while (!holdAuthResolve) {
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
  rawSock.destroy()
  await new Promise((resolve) => setTimeout(resolve, 10))
  holdAuthResolve()
  await new Promise((resolve) => setTimeout(resolve, 15))
})

function makePoolRepo(pools, bindingsByKey = {}) {
  const byId = new Map(pools.map((p) => [p.id, p]))
  return {
    get(id) {
      return byId.get(id) || null
    },
    listBindingsByKey(keyId) {
      return (bindingsByKey[keyId] || []).map((pid, idx) => ({
        api_key_id: keyId,
        pool_id: pid,
        is_default: idx === 0,
      }))
    },
  }
}

const CRAG_V2_ROUTING = {
  inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' },
}

function makeCragSlot(id, overrides = {}) {
  return {
    id,
    platform: 'anthropic',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    claude: { mode: 'oauth' },
    ...overrides,
  }
}

function makeAgentRes() {
  const res = new EventEmitter()
  res.statusCode = 200
  res.headers = {}
  res.writableEnded = false
  res.destroyed = false
  res.closed = false
  res.setHeader = (k, v) => {
    res.headers[String(k).toLowerCase()] = v
  }
  res.writeHead = (code, hdrs = {}) => {
    res.statusCode = code
    for (const [k, v] of Object.entries(hdrs)) res.setHeader(k, v)
  }
  res.end = () => {
    res.writableEnded = true
  }
  return res
}

test('handleAgentSessions honors X-VM2API-Pool on multi-pool keys even when default legacy vm_pool_id differs or is disabled', async () => {
  const vms = [makeCragSlot('vm-pool-1'), makeCragSlot('vm-pool-2'), makeCragSlot('vm-unrelated')]
  const poolsRepo = makePoolRepo(
    [
      {
        id: 'pool_11111111',
        name: 'Primary Disabled',
        enabled: false,
        members: [{ node_type: 'claude_vm', node_id: 'vm-pool-1', enabled: true }],
      },
      {
        id: 'pool_22222222',
        name: 'Secondary Healthy',
        enabled: true,
        members: [{ node_type: 'claude_vm', node_id: 'vm-pool-2', enabled: true }],
      },
    ],
    {
      'key-multi': ['pool_11111111', 'pool_22222222'],
    },
  )

  const acquireCalls = []
  const dispatchedVms = []
  const { handleAgentSessions } = createHandleAgentSessions({
    json: (res, status, payload) => {
      res.statusCode = status
      res.payload = payload
      res.writableEnded = true
    },
    readBody: async () => ({ prompt: 'hello', model: 'claude-sonnet-4-6', stream: false }),
    requireAuthAsync: async () => true,
    getRoutingConfig: () => CRAG_V2_ROUTING,
    cfg: { paths: { project: '' }, limits: { max_body_bytes: 1024 * 1024 } },
    poolsRepo,
    listVms: () => vms,
    slotExec: (_root, vm) => ({ vmId: vm.id }),
    schedulerRuntime: {
      async acquireNode(params) {
        acquireCalls.push(params)
        return {
          lease_id: 'lease-1',
          selected_node: { node_key: 'claude_vm:vm-pool-2', node_type: 'claude_vm', node_id: 'vm-pool-2' },
        }
      },
      async commitLease() {},
      async releaseLease() {},
    },
    dispatchAgentSession: async ({ exec, onHeaders }) => {
      dispatchedVms.push(exec.vmId)
      onHeaders(200, { 'content-type': 'application/json' })
      return {
        ok: true,
        status: 200,
        terminalUsage: { model: 'claude-sonnet-4-6', usage: { input_tokens: 10, output_tokens: 4 } },
      }
    },
    env: {},
  })

  const req = new EventEmitter()
  req.method = 'POST'
  req.url = '/v1/agent/sessions'
  req.headers = { 'x-vm2api-pool': 'pool_22222222' }
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = {
    id: 'key-multi',
    group_type: 'all',
    vm_pool_id: 'pool_11111111',
    default_pool_id: 'pool_11111111',
    allowed_pool_ids: ['pool_11111111', 'pool_22222222'],
    pool_binding_mode: 'strict_pool',
  }
  const res = makeAgentRes()

  await handleAgentSessions(req, res)
  assert.equal(res.statusCode, 200, JSON.stringify(res.payload))
  assert.deepEqual(dispatchedVms, ['vm-pool-2'])
  assert.equal(acquireCalls.length, 1)
  assert.deepEqual(acquireCalls[0].allowedNodeKeys, ['claude_vm:vm-pool-2'])
})

test('handleAgentSessions admits fallback_pool_id slots on legacy_scope pools while keeping strict_pool fail-closed', async () => {
  const vms = [
    makeCragSlot('vm-primary-down', { status: 'stopped' }),
    makeCragSlot('vm-fb-allowed'),
    makeCragSlot('vm-fb-unlisted'),
    makeCragSlot('vm-platform-other'),
  ]
  const poolsRepo = makePoolRepo([
    {
      id: 'pool_aaaaaaaa',
      name: 'Legacy Primary',
      enabled: true,
      fallback_pool_id: 'pool_bbbbbbbb',
      members: [{ node_type: 'claude_vm', node_id: 'vm-primary-down', enabled: true }],
    },
    {
      id: 'pool_bbbbbbbb',
      name: 'Legacy Fallback',
      enabled: true,
      members: [{ node_type: 'claude_vm', node_id: 'vm-fb-allowed', enabled: true }],
    },
    {
      id: 'pool-strict-custom',
      name: 'Strict Custom Slug',
      enabled: true,
      fallback_pool_id: 'pool-unlisted-fb',
      members: [{ node_type: 'claude_vm', node_id: 'vm-fb-allowed', enabled: true }],
    },
    {
      id: 'pool-unlisted-fb',
      name: 'Unauthorized Fallback',
      enabled: true,
      members: [{ node_type: 'claude_vm', node_id: 'vm-fb-unlisted', enabled: true }],
    },
  ])

  const acquireCalls = []
  const { handleAgentSessions } = createHandleAgentSessions({
    json: (res, status, payload) => {
      res.statusCode = status
      res.payload = payload
      res.writableEnded = true
    },
    readBody: async () => ({ prompt: 'ping', model: 'claude-sonnet-4-6', stream: false }),
    requireAuthAsync: async () => true,
    cfg: { paths: { project: '' }, limits: { max_body_bytes: 1024 * 1024 } },
    poolsRepo,
    getRoutingConfig: () => CRAG_V2_ROUTING,
    listVms: () => vms,
    slotExec: (_root, vm) => ({ vmId: vm.id }),
    schedulerRuntime: {
      async acquireNode(params) {
        acquireCalls.push(params)
        const firstKey = params.allowedNodeKeys[0]
        const vmId = firstKey.replace(/^claude_vm:/, '')
        return {
          lease_id: `lease-${vmId}`,
          selected_node: { node_key: firstKey, node_type: 'claude_vm', node_id: vmId },
        }
      },
      async commitLease() {},
      async releaseLease() {},
    },
    dispatchAgentSession: async ({ onHeaders }) => {
      onHeaders(200, { 'content-type': 'application/json' })
      return {
        ok: true,
        status: 200,
        terminalUsage: { model: 'claude-sonnet-4-6', usage: { input_tokens: 10, output_tokens: 4 } },
      }
    },
    env: {},
  })

  {
    const req = new EventEmitter()
    req.method = 'POST'
    req.url = '/v1/agent/sessions'
    req.headers = {}
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = {
      id: 'key-legacy-fb',
      group_type: 'all',
      vm_pool_id: 'pool_aaaaaaaa',
      default_pool_id: 'pool_aaaaaaaa',
      allowed_pool_ids: ['pool_aaaaaaaa'],
      pool_binding_mode: 'legacy_scope',
    }
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 200, JSON.stringify(res.payload))
    assert.deepEqual(acquireCalls[0].allowedNodeKeys, ['claude_vm:vm-fb-allowed'])
  }

  {
    const req = new EventEmitter()
    req.method = 'POST'
    req.url = '/v1/agent/sessions'
    req.headers = {}
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = {
      id: 'key-strict-custom',
      group_type: 'all',
      vm_pool_id: null,
      default_pool_id: 'pool-strict-custom',
      allowed_pool_ids: ['pool-strict-custom'],
      pool_binding_mode: 'strict_pool',
    }
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 200, JSON.stringify(res.payload))
    assert.deepEqual(acquireCalls[1].allowedNodeKeys, ['claude_vm:vm-fb-allowed'])
  }
})

test('handleUserUsage and handleUserCountTokens honor X-VM2API-Pool and forward poolAccess + schedulerRuntime', async () => {
  const vms = [makeCragSlot('vm-1'), makeCragSlot('vm-2')]
  const poolsRepo = makePoolRepo(
    [
      {
        id: 'pool_11111111',
        name: 'Default Disabled',
        enabled: false,
        members: [{ node_type: 'claude_vm', node_id: 'vm-1', enabled: true }],
      },
      {
        id: 'pool_22222222',
        name: 'Requested Active',
        enabled: true,
        members: [{ node_type: 'claude_vm', node_id: 'vm-2', enabled: true }],
      },
    ],
    {
      'key-usage-multi': ['pool_11111111', 'pool_22222222'],
    },
  )

  const fakeRuntime = { name: 'mock-rt' }
  const peekCalls = []
  const fakePoolScheduler = {
    schedulerRuntime: fakeRuntime,
    async peekAccount(args) {
      peekCalls.push(args)
      return {
        ok: true,
        accountId: 'acc-2',
        vmId: 'vm-2',
        vm: { id: 'vm-2', credential_mode: 'oauth' },
        exec: {},
      }
    },
  }

  const keyRec = {
    id: 'key-usage-multi',
    group_type: 'all',
    vm_pool_id: 'pool_11111111',
    default_pool_id: 'pool_11111111',
    allowed_pool_ids: ['pool_11111111', 'pool_22222222'],
    pool_binding_mode: 'strict_pool',
  }

  const usageOut = []
  await handleUserUsage(
    {
      url: '/v1/usage?platform=claude',
      headers: { 'x-vm2api-pool': 'pool_22222222' },
      apiKeyKind: 'managed',
      apiKeyRecord: keyRec,
    },
    { setHeader() {} },
    {
      json: (_res, status, body) => usageOut.push({ status, body }),
      requireAuthAsync: async () => true,
      poolsRepo,
      vms,
      getPoolScheduler: () => fakePoolScheduler,
      stickyRouter: { extractPoolKey: () => null },
      accountQuota: {
        repo: {
          get: () => ({
            unified: {
              headers: {
                '5h': { utilization: 0.25, status: 'active', reset: 'r5' },
                '7d': { utilization: 0.5, status: 'ok', reset: 'r7' },
              },
            },
          }),
        },
      },
    },
  )
  assert.equal(usageOut[0].status, 200, JSON.stringify(usageOut[0].body))
  assert.equal(peekCalls[0].poolAccess?.effectivePool?.id, 'pool_22222222')
  assert.equal(peekCalls[0].schedulerRuntime, fakeRuntime)

  const rawBody = {
    model: 'claude-sonnet-4-6',
    messages: [{ role: 'user', content: 'count tokens please' }],
  }
  const ctOut = []
  await handleUserCountTokens(
    {
      url: '/v1/messages/count_tokens',
      headers: { 'x-vm2api-pool': 'pool_22222222' },
      apiKeyKind: 'managed',
      apiKeyRecord: keyRec,
    },
    { setHeader() {} },
    {
      json: (_res, status, body) => ctOut.push({ status, body }),
      readBody: async () => rawBody,
      requireAuthAsync: async () => true,
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({}),
      poolsRepo,
      vms,
      getPoolScheduler: () => fakePoolScheduler,
      stickyRouter: { extractPoolKey: () => null },
      countTokensUpstream: async () => ({ status: 200, body: { input_tokens: 17 } }),
    },
  )
  assert.equal(peekCalls.length, 2)
  assert.equal(peekCalls[1].poolAccess?.effectivePool?.id, 'pool_22222222')
  assert.equal(peekCalls[1].schedulerRuntime, fakeRuntime)
})
