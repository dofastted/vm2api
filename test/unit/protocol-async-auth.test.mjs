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
import { collectAuthorizedClaudeVmIds } from '../../src/lib/admin/key-scope.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { isDbOpen } from '../../src/lib/db/database.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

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

// ---- #3504 coverage: production shape (no injected poolsRepo, real database), legacy fallback, chain limits ----

function makeAgentHandler({ vms, acquireCalls, deps = {} }) {
  return createHandleAgentSessions({
    json: (res, status, payload) => {
      res.statusCode = status
      res.payload = payload
      res.writableEnded = true
    },
    readBody: async () => ({ prompt: 'ping', model: 'claude-sonnet-4-6', stream: false }),
    requireAuthAsync: async () => true,
    cfg: { paths: { project: '' }, limits: { max_body_bytes: 1024 * 1024 } },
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
    ...deps,
  })
}

async function callAgentSessions(handleAgentSessions, { keyRecord, headers = {} }) {
  const req = new EventEmitter()
  req.method = 'POST'
  req.url = '/v1/agent/sessions'
  req.headers = headers
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = keyRecord
  const res = makeAgentRes()
  await handleAgentSessions(req, res)
  return res
}

test('handleAgentSessions with the production wiring (no poolsRepo injected, real database) honors the pool header and strict fallback limits', async (t) => {
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const tdb = await openTestDatabase({ prefix: 'agent_pool_scope', global: true })
  t.after(() => tdb.close())
  const repo = new SchedulerPoolsRepo(tdb.db)
  const mk = (id, patch = {}, members = []) => {
    repo.insert({ id, name: id, enabled: true, ...patch })
    repo.setMembers(
      id,
      members.map((node_id) => ({ node_type: 'claude_vm', node_id })),
    )
  }
  mk('pool_aaaaaaaa', { fallback_pool_id: 'pool_bbbbbbbb' }, ['vm-a'])
  mk('pool_bbbbbbbb', { fallback_pool_id: 'pool_cccccccc' }, ['vm-b'])
  mk('pool_cccccccc', { fallback_pool_id: 'pool_dddddddd' }, ['vm-c'])
  mk('pool_dddddddd', { fallback_pool_id: 'pool_eeeeeeee' }, ['vm-d'])
  mk('pool_eeeeeeee', {}, ['vm-e'])
  mk('pool_ffffffff', { fallback_pool_id: 'pool_aaaaaaaa' }, ['vm-f'])
  repo.setKeyBindings('key-multi', ['pool_ffffffff', 'pool_aaaaaaaa'], { defaultPoolId: 'pool_ffffffff' })
  const vms = ['a', 'b', 'c', 'd', 'e', 'f', 'x'].map((n) => makeCragSlot(`vm-${n}`))
  const acquireCalls = []
  const { handleAgentSessions } = makeAgentHandler({ vms, acquireCalls })

  // Multi-pool strict key, header picks the second pool: the key's own vm_pool_id must not veto it, and the
  // fallback chain is followed only through pools the key was granted (pool_bbbbbbbb is not in allowed_pool_ids).
  const strict = {
    id: 'key-multi',
    group_type: 'all',
    vm_pool_id: 'pool_ffffffff',
    default_pool_id: 'pool_ffffffff',
    allowed_pool_ids: ['pool_ffffffff', 'pool_aaaaaaaa'],
    pool_binding_mode: 'strict_pool',
  }
  const strictRes = await callAgentSessions(handleAgentSessions, {
    keyRecord: strict,
    headers: { 'x-vm2api-pool': 'pool_aaaaaaaa' },
  })
  assert.equal(strictRes.statusCode, 200, JSON.stringify(strictRes.payload))
  assert.deepEqual(acquireCalls[0].allowedNodeKeys, ['claude_vm:vm-a'])
  // Dev's behaviour for this exact key: the key's own `vm_pool_id` (pool_ffffffff, members vm-f) kept deciding which
  // slots were allowed, so the header pool's slot vm-a was filtered out and the request was a 403.
  assert.equal(acquireCalls.length, 1)

  // Same chain for a legacy_scope key follows fallback links up to depth 4 and stops there (vm-e is the 5th pool).
  const legacy = {
    id: 'key-legacy',
    group_type: 'all',
    vm_pool_id: 'pool_aaaaaaaa',
    default_pool_id: 'pool_aaaaaaaa',
    allowed_pool_ids: ['pool_aaaaaaaa'],
    pool_binding_mode: 'legacy_scope',
  }
  const legacyRes = await callAgentSessions(handleAgentSessions, { keyRecord: legacy })
  assert.equal(legacyRes.statusCode, 200, JSON.stringify(legacyRes.payload))
  assert.deepEqual(acquireCalls[1].allowedNodeKeys, [
    'claude_vm:vm-a',
    'claude_vm:vm-b',
    'claude_vm:vm-c',
    'claude_vm:vm-d',
  ])
  const chain = collectAuthorizedClaudeVmIds(
    {
      mode: 'legacy_scope',
      effectivePool: repo.get('pool_aaaaaaaa'),
      allowedMembers: repo.get('pool_aaaaaaaa').members,
    },
    {},
  )
  assert.deepEqual([...chain].sort(), ['vm-a', 'vm-b', 'vm-c', 'vm-d'])
})

test('collectAuthorizedClaudeVmIds: strict_pool never widens, legacy follows the chain, cycles and disabled pools stop it', () => {
  const pools = new Map(
    [
      {
        id: 'p1',
        enabled: true,
        fallback_pool_id: 'p2',
        members: [{ node_type: 'claude_vm', node_id: 'vm-1', enabled: true }],
      },
      {
        id: 'p2',
        enabled: true,
        fallback_pool_id: 'p3',
        members: [{ node_type: 'claude_vm', node_id: 'vm-2', enabled: true }],
      },
      {
        id: 'p3',
        enabled: false,
        fallback_pool_id: 'p4',
        members: [{ node_type: 'claude_vm', node_id: 'vm-3', enabled: true }],
      },
      {
        id: 'p4',
        enabled: true,
        fallback_pool_id: 'p1',
        members: [{ node_type: 'claude_vm', node_id: 'vm-4', enabled: true }],
      },
      {
        id: 'p5',
        enabled: true,
        fallback_pool_id: 'p6',
        members: [{ node_type: 'claude_vm', node_id: 'vm-5', enabled: true }],
      },
      {
        id: 'p6',
        enabled: true,
        members: [
          { node_type: 'claude_vm', node_id: 'vm-6', enabled: true },
          { node_type: 'claude_vm', node_id: 'vm-6-off', enabled: false },
          { node_type: 'codex_vm', node_id: 'codex-6', enabled: true },
        ],
      },
    ].map((p) => [p.id, p]),
  )
  const poolsRepo = { get: (id) => pools.get(id) || null }
  const access = (id, mode, allowedPoolIds) => ({
    mode,
    effectivePool: pools.get(id),
    allowedPoolIds,
    allowedMembers: pools.get(id).members.filter((m) => m.enabled !== false),
  })

  // legacy: p1 -> p2 -> (p3 disabled: its members are skipped but the walk continues) -> p4 -> back to p1 (cycle stops).
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('p1', 'legacy_scope', []), { poolsRepo })].sort(), [
    'vm-1',
    'vm-2',
    'vm-4',
  ])
  // strict: only fallback pools present in allowedPoolIds contribute; p2 is not granted, so nothing past p1 is added.
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('p1', 'strict_pool', ['p1']), { poolsRepo })], ['vm-1'])
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('p1', 'strict_pool', ['p1', 'p2']), { poolsRepo })].sort(), [
    'vm-1',
    'vm-2',
  ])
  // Only enabled claude_vm members count.
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('p5', 'legacy_scope', []), { poolsRepo })].sort(), [
    'vm-5',
    'vm-6',
  ])
  // A 2-pool and a 3-pool cycle end by the cycle guard (the depth cap alone would spin: `seen` never grows).
  const cyc = (members) => ({ enabled: true, members: [{ node_type: 'claude_vm', node_id: members, enabled: true }] })
  pools.set('c1', { id: 'c1', fallback_pool_id: 'c2', ...cyc('vm-c1') })
  pools.set('c2', { id: 'c2', fallback_pool_id: 'c1', ...cyc('vm-c2') })
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('c1', 'legacy_scope', []), { poolsRepo })].sort(), [
    'vm-c1',
    'vm-c2',
  ])
  pools.set('d1', { id: 'd1', fallback_pool_id: 'd2', ...cyc('vm-d1') })
  pools.set('d2', { id: 'd2', fallback_pool_id: 'd3', ...cyc('vm-d2') })
  pools.set('d3', { id: 'd3', fallback_pool_id: 'd2', ...cyc('vm-d3') })
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('d1', 'legacy_scope', []), { poolsRepo })].sort(), [
    'vm-d1',
    'vm-d2',
    'vm-d3',
  ])
  // No fallback configured: just the admitted members.
  assert.deepEqual([...collectAuthorizedClaudeVmIds(access('p6', 'legacy_scope', []), { poolsRepo })], ['vm-6'])
})

test('legacy vm_pool_id keys: a missing scheduler pool falls back to the legacy pool, a dead legacy pool is still 403', async (t) => {
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const tdb = await openTestDatabase({ prefix: 'agent_legacy_pool', global: true })
  t.after(() => tdb.close())
  // Legacy `vm_pools` only (no scheduler_pools row): the scheduler lookup says `missing`.
  const legacy = new VmPoolsRepo(tdb.db)
  const live = legacy.insert({ name: 'legacy-live' })
  legacy.setMembers(live.id, ['vm-l'])
  const dead = legacy.insert({ name: 'legacy-disabled', enabled: false })
  legacy.setMembers(dead.id, ['vm-l2'])
  const vms = ['vm-l', 'vm-l2'].map((id) => makeCragSlot(id))
  const keyFor = (poolId, extra = {}) => ({
    id: `key-${poolId}`,
    group_type: 'all',
    vm_pool_id: poolId,
    pool_binding_mode: 'legacy_scope',
    ...extra,
  })

  const acquireCalls = []
  const { handleAgentSessions } = makeAgentHandler({ vms, acquireCalls })
  const ok = await callAgentSessions(handleAgentSessions, { keyRecord: keyFor(live.id) })
  assert.equal(ok.statusCode, 200, JSON.stringify(ok.payload))
  assert.deepEqual(acquireCalls[0].allowedNodeKeys, ['claude_vm:vm-l'])

  const denied = await callAgentSessions(handleAgentSessions, { keyRecord: keyFor(dead.id) })
  assert.equal(denied.statusCode, 403)
  assert.equal(denied.payload.error.code, 'vm_pool_unavailable')
  assert.equal(acquireCalls.length, 1, 'a disabled legacy pool must not reach the scheduler')

  // An explicit pool intent (the header) never takes the legacy shortcut: an unknown pool stays a scheduler 403.
  const explicit = await callAgentSessions(handleAgentSessions, {
    keyRecord: keyFor(live.id, { allowed_pool_ids: ['pool_99999999'] }),
    headers: { 'x-vm2api-pool': 'pool_99999999' },
  })
  assert.equal(explicit.statusCode, 403)
  assert.notEqual(explicit.payload.error.code, 'vm_pool_unavailable')
  assert.equal(acquireCalls.length, 1)

  // /v1/usage takes the same path.
  const usageOut = []
  const usagePeeks = []
  const poolScheduler = {
    async peekAccount(args) {
      usagePeeks.push(args)
      return { ok: false, code: 'no_eligible_accounts' }
    },
  }
  const usageDeps = {
    json: (_res, status, body) => usageOut.push({ status, body }),
    requireAuthAsync: async () => true,
    vms,
    getPoolScheduler: () => poolScheduler,
    stickyRouter: { extractPoolKey: () => null },
    accountQuota: { repo: { get: () => null } },
  }
  await handleUserUsage(
    { url: '/v1/usage?platform=claude', headers: {}, apiKeyKind: 'managed', apiKeyRecord: keyFor(dead.id) },
    { setHeader() {} },
    usageDeps,
  )
  assert.equal(usageOut[0].status, 403)
  assert.equal(usageOut[0].body.error.code, 'vm_pool_unavailable')
  assert.equal(usagePeeks.length, 0, 'a dead legacy pool must not reach the scheduler')

  // platform=openai skips peekCurrentAccount (which has its own legacy-pool check), so the handler must deny it.
  const codexRuntimeCalls = []
  await handleUserUsage(
    { url: '/v1/usage?platform=openai', headers: {}, apiKeyKind: 'managed', apiKeyRecord: keyFor(dead.id) },
    { setHeader() {} },
    {
      ...usageDeps,
      getSchedulerRuntime: () => ({
        async acquireNode(...a) {
          codexRuntimeCalls.push(a)
          return null
        },
      }),
    },
  )
  assert.equal(usageOut[1].status, 403)
  assert.equal(usageOut[1].body.error.code, 'vm_pool_unavailable')
  assert.equal(codexRuntimeCalls.length, 0, 'a dead legacy pool must not reach the codex peek either')

  // A live legacy pool with no scheduler-pool row is served through the legacy scope, not rejected as `missing`.
  await handleUserUsage(
    { url: '/v1/usage?platform=claude', headers: {}, apiKeyKind: 'managed', apiKeyRecord: keyFor(live.id) },
    { setHeader() {} },
    usageDeps,
  )
  assert.equal(usagePeeks.length, 1)
  assert.equal(usagePeeks[0].poolAccess?.legacy, true)
  // The stub scheduler reports no account (503 `pool_unavailable` from the scheduler), which is not the 403 pool
  // authorization denial.
  assert.equal(usageOut[2].status, 503)
})

test('without a database or an injected repo, a legacy key whose pool cannot be resolved is rejected before any peek', async () => {
  assert.equal(isDbOpen(), false, 'earlier tests must have closed their global database')
  // `platform=claude` goes through peekCurrentAccount (its own check); `platform=openai` skips it, so only the
  // handler's own trailing denial stops the request: without it the answer would be a 503 from the scheduler.
  for (const platform of ['claude', 'openai']) {
    const usageOut = []
    let peeked = 0
    await handleUserUsage(
      {
        url: `/v1/usage?platform=${platform}`,
        headers: {},
        apiKeyKind: 'managed',
        apiKeyRecord: {
          id: 'key-nodb',
          group_type: 'all',
          vm_pool_id: 'pool_12345678',
          pool_binding_mode: 'legacy_scope',
        },
      },
      { setHeader() {} },
      {
        json: (_res, status, body) => usageOut.push({ status, body }),
        requireAuthAsync: async () => true,
        getPoolScheduler: () => ({
          async peekAccount() {
            peeked += 1
            return { ok: false, code: 'no_eligible_accounts' }
          },
        }),
        getSchedulerRuntime: () => ({
          async acquireNode() {
            peeked += 1
            return null
          },
        }),
        stickyRouter: { extractPoolKey: () => null },
        accountQuota: { repo: { get: () => null } },
      },
    )
    assert.equal(usageOut[0].status, 403, platform)
    assert.equal(usageOut[0].body.error.code, 'vm_pool_unavailable', platform)
    assert.equal(peeked, 0, platform)
  }
})
