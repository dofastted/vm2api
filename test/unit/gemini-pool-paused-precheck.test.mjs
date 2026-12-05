import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { handleUserCountTokens } from '../../src/lib/protocol/user-count-tokens.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

function makeRes() {
  const res = new EventEmitter()
  res.headers = {}
  res.statusCode = 200
  res.chunks = []
  res.writableEnded = false
  res.setHeader = (k, v) => {
    res.headers[k.toLowerCase()] = v
  }
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    for (const [k, v] of Object.entries(headers)) res.headers[k.toLowerCase()] = v
  }
  res.write = (chunk) => {
    res.chunks.push(typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8'))
    return true
  }
  res.end = (chunk) => {
    if (chunk) res.write(chunk)
    res.writableEnded = true
    res.emit('finish')
    res.emit('close')
  }
  res.jsonBody = () => JSON.parse(res.chunks.join(''))
  return res
}

function makeReq({ method = 'POST', url, body, headers = {}, apiKeyRecord, apiKeyKind = 'managed' }) {
  const raw = body == null ? '' : JSON.stringify(body)
  const req = Readable.from(raw ? [Buffer.from(raw, 'utf8')] : [])
  req.method = method
  req.url = url
  req.headers = { 'content-type': 'application/json', ...headers }
  req.apiKeyKind = apiKeyKind
  req.apiKeyRecord = apiKeyRecord
  return req
}

function jsonResponder(res, status, payload) {
  res.writeHead(status, { 'Content-Type': 'application/json' })
  res.end(JSON.stringify(payload))
}

async function readJsonBody(req) {
  if (req.body !== undefined) return req.body
  const chunks = []
  for await (const c of req) chunks.push(c)
  return chunks.length ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : {}
}

test('Gemini pool access prechecks use static catalog when all pool slots are quota_exhausted_paused without leaking paused slots into scheduling (#2918)', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-paused-pool-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))

  const apiKeyStore = new ApiKeyStore({ dataDir: tmpDir })
  t.after(() => {
    try {
      apiKeyStore.db.close()
    } catch {}
  })
  const poolsRepo = new SchedulerPoolsRepo(apiKeyStore.db)

  const gemPool = poolsRepo.insert({
    id: 'pool_gem_paused',
    name: 'Gemini Paused Pool',
    provider_scope: 'google',
  })
  poolsRepo.setMembers(gemPool.id, [{ node_type: 'gemini_env', node_id: 'gem-paused-1', enabled: true }])

  const gemKeyCreated = apiKeyStore.create({ name: 'gem-pool-key', group_type: 'gemini' })
  poolsRepo.setKeyBindings(gemKeyCreated.id, [gemPool.id], {
    defaultPoolId: gemPool.id,
    bindingMode: 'strict_pool',
  })
  const allKeyCreated = apiKeyStore.create({ name: 'all-pool-key', group_type: 'all' })
  poolsRepo.setKeyBindings(allKeyCreated.id, [gemPool.id], {
    defaultPoolId: gemPool.id,
    bindingMode: 'strict_pool',
  })
  apiKeyStore.reload()
  const gemKeyRec = apiKeyStore.getById(gemKeyCreated.id)
  const allKeyRec = apiKeyStore.getById(allKeyCreated.id)

  const slotPrefs = createGeminiSlotPrefs(path.join(tmpDir, 'gemini-slot-prefs.json'))
  slotPrefs.markUnschedulable('gem-paused-1', 'quota_exhausted_paused', 'Resource has been exhausted', {
    until: new Date(Date.now() + 3_600_000).toISOString(),
  })

  let hostInferCalls = 0
  const envs = [
    {
      id: 'gem-paused-1',
      name: 'Paused Gemini Env',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-carbon', 'gemini-4-carbon-high'],
      crag_license: { valid: true },
    },
  ]

  const geminiScheduler = createGeminiScheduler({
    slotPrefs,
    schedulerRuntime: {
      async acquireNode(params) {
        const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
        if (!allowed.length) {
          throw new SchedulerApiError({
            status: 429,
            code: 'pool_exhausted',
            message: 'No gemini environment available',
            retryAfterSec: 5,
          })
        }
        const key = allowed[0]
        const id = key.split(':').slice(1).join(':')
        return {
          lease_id: 'lease-unexpected',
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId || '__default_gemini__',
          selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
          explain: { affinity: { why: 'balanced' } },
        }
      },
      async switchNode(body) {
        return this.acquireNode(body.next_attempt || {})
      },
      async commitLease() {},
      async releaseLease() {},
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return { id: payload.id, proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected host op: ${op}`)
    },
    callHostStream: async () => {
      hostInferCalls++
      throw new Error('must never dispatch an unschedulable quota_exhausted_paused environment')
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
  })

  // Sanity check: runtime catalog excludes the paused slot, static catalog includes it.
  const runtimeCat = await geminiScheduler.catalog()
  assert.deepEqual(runtimeCat.accounts, [])
  const staticCat = await geminiScheduler.catalog({ includeUnschedulable: true })
  assert.equal(staticCat.accounts.length, 1)
  assert.equal(staticCat.accounts[0].id, 'gem-paused-1')

  const handleGeminiPublic = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: readJsonBody,
    scheduler: geminiScheduler,
    poolsRepo,
    apiKeyStore,
    getRoutingConfig: () => ({}),
  })

  let reqSeq = 0
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const { handleProtocol } = createHandleProtocol({
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024 },
      paths: { project: tmpDir },
    },
    stats,
    json: jsonResponder,
    writeSSEHeaders() {},
    requestLog: { start: () => ({ request_id: `paused-req-${++reqSeq}`, t0: Date.now() }), finish() {} },
    stickyRouter: {},
    accountQuota: {},
    routingConfig: { failover: {} },
    readBody: readJsonBody,
    requireAuth: async () => true,
    getRouting: () => ({}),
    apiKeyStore,
    poolsRepo,
    geminiScheduler,
    handleGeminiPublic,
    handleGeminiMessages: (req, res, opts) => handleGeminiPublic(req, res, opts),
  })

  // 1. Bypass #3: /v1/messages with group_type === 'gemini' strict_pool key -> must NOT 403 empty_intersection
  const resBypass3 = makeRes()
  await handleProtocol(
    makeReq({
      url: '/v1/messages',
      apiKeyRecord: gemKeyRec,
      body: { model: 'gemini-4-carbon', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] },
    }),
    resBypass3,
    'anthropic.messages',
    '/v1/messages',
  )
  assert.notEqual(resBypass3.statusCode, 403, `Bypass #3 must not return 403: ${resBypass3.chunks.join('')}`)
  assert.ok([429, 503].includes(resBypass3.statusCode), `expected runtime 429/503, got ${resBypass3.statusCode}`)
  assert.notEqual(resBypass3.jsonBody()?.error?.code, 'pool_unavailable')
  assert.equal(hostInferCalls, 0)

  // 2. Bypass #4: /v1/chat/completions & /v1/responses with group_type === 'all' strict_pool key -> must NOT 403
  for (const [proto, urlPath, body] of [
    ['openai.chat', '/v1/chat/completions', { model: 'gemini-4-carbon', messages: [{ role: 'user', content: 'hi' }] }],
    ['openai.responses', '/v1/responses', { model: 'gemini-4-carbon', input: 'hi' }],
  ]) {
    const resBypass4 = makeRes()
    await handleProtocol(makeReq({ url: urlPath, apiKeyRecord: allKeyRec, body }), resBypass4, proto, urlPath)
    assert.notEqual(resBypass4.statusCode, 403, `${urlPath} must not return 403: ${resBypass4.chunks.join('')}`)
    assert.ok([429, 503].includes(resBypass4.statusCode), `expected runtime 429/503, got ${resBypass4.statusCode}`)
    assert.notEqual(resBypass4.jsonBody()?.error?.code, 'pool_unavailable')
    assert.equal(hostInferCalls, 0)
  }

  // 3. /v1/messages/count_tokens with pool-bound Gemini key -> 200 { input_tokens }, NOT 403 empty_intersection
  const resCount = makeRes()
  await handleUserCountTokens(
    makeReq({
      url: '/v1/messages/count_tokens',
      apiKeyRecord: gemKeyRec,
      body: { model: 'gemini-4-carbon', messages: [{ role: 'user', content: 'count me' }] },
    }),
    resCount,
    {
      json: jsonResponder,
      requireAuth: () => true,
      readBody: readJsonBody,
      cfg: { limits: { max_body_bytes: 1024 * 1024 }, paths: { project: tmpDir } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true } }),
      apiKeyStore,
      poolsRepo,
      geminiScheduler,
    },
  )
  assert.equal(resCount.statusCode, 200, `count_tokens must succeed when slot is paused: ${resCount.chunks.join('')}`)
  assert.equal(typeof resCount.jsonBody().input_tokens, 'number')

  // 4. Native /v1beta/models/gemini-4-carbon:generateContent with server.mjs-style empty catalogSnapshot -> 503, NOT 403
  const resNative = makeRes()
  await handleGeminiPublic(
    makeReq({
      url: '/v1beta/models/gemini-4-carbon:generateContent',
      apiKeyRecord: allKeyRec,
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    }),
    resNative,
    { catalogSnapshot: runtimeCat },
  )
  assert.notEqual(resNative.statusCode, 403, `native Gemini route must not return 403: ${resNative.chunks.join('')}`)
  assert.ok([429, 503].includes(resNative.statusCode), `expected runtime 429/503, got ${resNative.statusCode}`)
  assert.notEqual(resNative.jsonBody()?.data?.error?.code || resNative.jsonBody()?.error?.code, 'pool_unavailable')
  assert.equal(hostInferCalls, 0)

  // 4b. Non-managed legacy key through Bypass #3 & #4 must NEVER receive an includeUnschedulable:true catalogSnapshot
  const legacyGemKey = apiKeyStore.getById(apiKeyStore.create({ name: 'legacy-gem-key', group_type: 'gemini' }).id)
  const resLegacy = makeRes()
  await handleProtocol(
    makeReq({
      url: '/v1/messages',
      apiKeyRecord: legacyGemKey,
      body: { model: 'gemini-4-carbon', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] },
    }),
    resLegacy,
    'anthropic.messages',
    '/v1/messages',
  )
  assert.ok(
    [429, 503].includes(resLegacy.statusCode),
    `legacy key must get 429/503 when paused, got ${resLegacy.statusCode}`,
  )
  assert.equal(hostInferCalls, 0, 'paused environment must never be dispatched via leaked catalogSnapshot')

  // 5. Fail-closed control: model NOT served by gem-paused-1 still returns 403 pool_unavailable (empty_intersection)
  const resDisallowedModel = makeRes()
  await handleProtocol(
    makeReq({
      url: '/v1/chat/completions',
      apiKeyRecord: allKeyRec,
      body: { model: 'gemini-4-neon', messages: [{ role: 'user', content: 'hi' }] },
    }),
    resDisallowedModel,
    'openai.chat',
    '/v1/chat/completions',
  )
  assert.equal(resDisallowedModel.statusCode, 403)
  assert.equal(resDisallowedModel.jsonBody()?.error?.code, 'pool_unavailable')
  assert.equal(hostInferCalls, 0)
})
