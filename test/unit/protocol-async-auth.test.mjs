import assert from 'node:assert/strict'
import { once } from 'node:events'
import http from 'node:http'
import net from 'node:net'
import test from 'node:test'
import {
  createPanelSessionAsync,
  extractPanelToken,
  verifyPanelSession,
  verifyPanelSessionAsync,
} from '../../src/lib/core/security.mjs'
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
