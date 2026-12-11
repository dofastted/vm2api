import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import test from 'node:test'
import { calculateCost } from '../../src/lib/admin/pricing.mjs'
import { resolvePrice, setPriceCatalogTestHooks } from '../../src/lib/admin/price-catalog.mjs'
import {
  classifyAntigravityModel,
  isAntigravityRoutedModel,
  isBlockedUpstreamGeminiModel,
  resolveUpstreamModel,
} from '../../src/lib/gemini/model-catalog.mjs'
import {
  DEFAULT_GEMINI_EFFORT,
  getGeminiModelPolicy,
  saveGeminiModelPolicy,
  setGeminiModelPolicyTestHooks,
} from '../../src/lib/protocol/gemini-model-policy.mjs'
import {
  createGeminiPanelHandler,
  createGeminiPublicHandler,
  formatGoogleModelList,
  googleModelEntry,
} from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { resolvePoolAccessForKey, filterModelsForPoolAccess } from '../../src/lib/admin/key-scope.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { handleUserCountTokens } from '../../src/lib/protocol/user-count-tokens.mjs'
import { keyAllowsModel } from '../../src/lib/admin/key-models.mjs'
import { FULL_GEMINI_CAPABILITIES, NATIVE_TUI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'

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
  res.bodyText = () => res.chunks.join('')
  res.jsonBody = () => JSON.parse(res.bodyText())
  return res
}

function makeReq({ method = 'POST', url, body, headers = {}, groupType = 'gemini', apiKeyKind = 'managed' }) {
  const req = new EventEmitter()
  req.method = method
  req.url = url
  req.body = body
  req.headers = headers
  req.apiKeyKind = apiKeyKind
  req.apiKeyRecord = { id: 'key-1', user_id: 7, group_id: 2, group_type: groupType }
  return req
}

function jsonResponder(res, status, payload) {
  res.writeHead(status, { 'Content-Type': 'application/json' })
  res.end(JSON.stringify(payload))
}

function sseResponse(frames, { statusCode = 200, contentType = 'text/event-stream; charset=utf-8' } = {}) {
  const stream = new Readable({ read() {} })
  stream.statusCode = statusCode
  stream.headers = { 'content-type': contentType }
  queueMicrotask(() => {
    for (const frame of frames) {
      if (stream.destroyed) return
      stream.push(frame)
    }
    if (!stream.destroyed) stream.push(null)
  })
  return stream
}

function setup2453(t, models = ['gemini-4-hydrogen-low', 'gemini-4-hydrogen-high'], policyModels = null) {
  const store = policyModels
    ? { gemini_model_policy: { version: 1, seed_version: 2, source: 'panel', models: policyModels } }
    : {}
  setGeminiModelPolicyTestHooks({ settings: { get: (k, d) => store[k] ?? d, set: (k, v) => (store[k] = v) } })
  t.after(() => setGeminiModelPolicyTestHooks(null))
  const env = {
    id: 'env-2453',
    proxy_id: 'px',
    auth_state: 'authorized',
    auth_method: 'api_key',
    models_discovered: true,
    models,
    capabilities: [...FULL_GEMINI_CAPABILITIES],
  }
  const calls = []
  const acquires = []
  const runtime = createMockSchedulerRuntime()
  const acquireNode = runtime.acquireNode.bind(runtime)
  runtime.acquireNode = (params, options) => {
    acquires.push(params)
    return acquireNode(params, options)
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    callHost: async (op) => (op === 'list' ? { payload_state: 'installed', environments: [env] } : env),
    callHostStream: async (_op, payload) => {
      calls.push(payload)
      return sseResponse([
        'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n',
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })
  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    apiKeyStore: { users: { getById: () => ({ id: 7, role: 'admin' }) } },
  })
  return { env, calls, acquires, scheduler, handler }
}

test('R1 explicit Gemini effort rejects an account exposing only another tier', async (t) => {
  for (const [requested, available] of [
    ['low', 'high'],
    ['high', 'low'],
  ]) {
    const { scheduler } = setup2453(t, [`gemini-4-hydrogen-${available}`])
    for (const options of [{}, { thinkingDisabled: true }, { requestedEffort: available }, { allowUnprefixed: true }]) {
      await assert.rejects(
        scheduler.stream({ model: `gemini-4-hydrogen-${requested}`, prompt: 'hi', stream: false, ...options }),
        { code: 'gemini_model_unavailable' },
      )
    }
    await assert.rejects(
      scheduler.stream({ model: 'gemini-4-hydrogen', requestedEffort: requested, prompt: 'hi', stream: false }),
      { code: 'gemini_model_unavailable' },
    )
    assert.equal(
      (await scheduler.stream({ model: 'gemini-4-hydrogen', prompt: 'hi', stream: false })).account_id,
      'env-2453',
    )
  }
})

test('R3 disabled legacy tier is rejected by dispatch and absent from catalog efforts', async (t) => {
  const { scheduler } = setup2453(t, undefined, {
    'gemini-4-hydrogen': { enabled: true },
    'gemini-4-hydrogen-high': { enabled: false },
  })
  for (const params of [{ model: 'gemini-4-hydrogen-high' }, { model: 'gemini-4-hydrogen', requestedEffort: 'high' }]) {
    await assert.rejects(scheduler.stream({ ...params, prompt: 'hi', stream: false }), {
      code: 'gemini_model_unavailable',
    })
  }
  const cat = await scheduler.catalog()
  assert.deepEqual(cat.models.find((m) => m.id === 'gemini-4-hydrogen').capabilities.supported_efforts, ['low'])
  const ok = await scheduler.stream({ model: 'gemini-4-hydrogen-low', prompt: 'hi', stream: false })
  assert.equal(ok.account_id, 'env-2453')
  const { scheduler: bare } = setup2453(t, ['gemini-4-hydrogen'], {
    'gemini-4-hydrogen': { enabled: true, params: { default_effort: 'high' } },
    'gemini-4-hydrogen-high': { enabled: false },
  })
  await assert.rejects(bare.stream({ model: 'gemini-4-hydrogen', requestedEffort: 'high', prompt: 'hi' }), {
    code: 'gemini_model_unavailable',
  })
  const defaulted = await bare.stream({ model: 'gemini-4-hydrogen', prompt: 'hi' })
  assert.equal(defaulted.account_id, 'env-2453')
  assert.equal((await bare.catalog()).models[0].capabilities.supported_efforts.includes('high'), false)
  const { scheduler: disabledOnly } = setup2453(t, ['gemini-4-hydrogen-high'], {
    'gemini-4-hydrogen': { enabled: true },
    'gemini-4-hydrogen-high': { enabled: false },
  })
  assert.deepEqual((await disabledOnly.catalog()).models, [])
  const { scheduler: tierOnly } = setup2453(t, ['gemini-4-hydrogen-high'], {
    'gemini-4-hydrogen': { enabled: false },
    'gemini-4-hydrogen-high': { enabled: true },
  })
  assert.equal((await tierOnly.catalog()).models[0]?.id, 'gemini-4-hydrogen')
  assert.equal((await tierOnly.stream({ model: 'gemini-4-hydrogen-high', prompt: 'hi' })).account_id, 'env-2453')
})

test('R4 public all-key handler dispatches a saved panel alias', async (t) => {
  const { handler, calls, acquires } = setup2453(t, undefined, {
    'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast'] },
    'gemini-4-hydrogen-high': { enabled: true, aliases: ['premium'] },
  })
  for (const [model, upstream, dispatch] of [
    ['h-fast', 'gemini-4-hydrogen-low', 'gemini-4-hydrogen'],
    ['premium', 'gemini-4-hydrogen-high', 'gemini-4-hydrogen-high'],
  ]) {
    const res = makeRes()
    await handler(
      makeReq({
        url: '/v1/chat/completions',
        groupType: 'all',
        body: { model, messages: [{ role: 'user', content: 'hi' }] },
      }),
      res,
    )
    assert.equal(res.statusCode, 200, res.bodyText())
    assert.equal(calls.at(-1).model, upstream)
    assert.equal(acquires.at(-1).model, dispatch)
  }
})

test('R4 runtime explain uses alias eligibility and legacy effort quota on bare accounts', async (t) => {
  const { env } = setup2453(t, undefined, {
    'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast'], params: { default_effort: 'high' } },
  })
  const runtime = createSchedulerRuntime({
    client: { controllerEpoch: '1', explain: async (request) => request },
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => [env] },
  })
  t.after(() => runtime.shutdown({ drain: false }))
  runtime.buildConfigSnapshot()
  const params = { apiKeyKind: 'master', nodeTypes: ['gemini_env'], model: 'h-fast', protocol: 'google.gemini' }
  const explained = await runtime.explainDispatch(params)
  assert.notDeepEqual(explained.api_key_scope.allowed_node_keys, ['__no_eligible_node__'])
  assert.equal(explained.model, 'gemini-4-hydrogen')
  env.models = ['gemini-4-hydrogen']
  env.account = {
    quotas: [{ model: 'gemini-4-hydrogen-high', remaining_fraction: 0, reset_at: '2099-01-01T00:00:00Z' }],
  }
  runtime.buildConfigSnapshot()
  const high = await runtime.explainDispatch({ ...params, requestedEffort: 'high' })
  assert.equal(high.model_group, 'gemini-4-hydrogen-high')
  const defaultHigh = await runtime.explainDispatch(params)
  assert.equal(defaultHigh.model_group, 'gemini-4-hydrogen-high')
})

test('R4 runtime default effort follows the base policy behind an alias on tiered accounts', async (t) => {
  const { env } = setup2453(t, undefined, {
    'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast'], params: { default_effort: 'high' } },
  })
  env.account = {
    quotas: [{ model: 'gemini-4-hydrogen-high', remaining_fraction: 0, reset_at: '2099-01-01T00:00:00Z' }],
  }
  const runtime = createSchedulerRuntime({
    client: { controllerEpoch: '1', explain: async (request) => request },
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => [env] },
  })
  t.after(() => runtime.shutdown({ drain: false }))
  runtime.buildConfigSnapshot()
  const params = { apiKeyKind: 'master', nodeTypes: ['gemini_env'], model: 'h-fast', protocol: 'google.gemini' }
  const aliasDefault = await runtime.explainDispatch(params)
  assert.equal(aliasDefault.model_group, 'gemini-4-hydrogen-high')
  const low = await runtime.explainDispatch({ ...params, requestedEffort: 'low' })
  assert.notEqual(low.model_group, 'gemini-4-hydrogen-high')
})

test('R4 primary protocol and count_tokens recognize panel aliases on all keys', async (t) => {
  setup2453(t, undefined, { 'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast'] } })
  let routed = 0
  const { handleProtocol } = createHandleProtocol({
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1048576 },
      paths: {},
    },
    requireAuth: () => true,
    readBody: async (req) => req.body,
    json: jsonResponder,
    writeSSEHeaders() {},
    requestLog: { start: () => ({ request_id: 'alias-2453', t0: Date.now() }), finish() {} },
    stickyRouter: {},
    accountQuota: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfig: { failover: {} },
    handleGeminiPublic: async (_req, res) => {
      routed++
      jsonResponder(res, 200, { ok: true })
    },
  })
  const body = { model: 'h-fast', max_tokens: 32, messages: [{ role: 'user', content: 'hi' }] }
  const res = makeRes()
  await handleProtocol(
    makeReq({ url: '/v1/messages', groupType: 'all', body }),
    res,
    'anthropic.messages',
    '/v1/messages',
  )
  assert.equal(routed, 1, res.bodyText())
  const counted = makeRes()
  await handleUserCountTokens(makeReq({ url: '/v1/messages/count_tokens', groupType: 'all', body }), counted, {
    json: jsonResponder,
    requireAuth: () => true,
    readBody: async () => body,
    cfg: { limits: { max_body_bytes: 1048576 } },
    getPoolScheduler: () => {
      throw new Error('alias must use Gemini token counting')
    },
  })
  assert.equal(counted.statusCode, 200, counted.bodyText())
  assert.ok(counted.jsonBody().input_tokens > 0)
})

test('R4 real pool access accepts a saved panel alias', (t) => {
  const { env } = setup2453(t, undefined, { 'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast'] } })
  const pool = {
    id: 'pool-2453',
    enabled: true,
    members: [{ node_type: 'gemini_env', node_id: env.id, enabled: true }],
  }
  const access = (model) =>
    resolvePoolAccessForKey({
      apiKeyKind: 'managed',
      key: { id: 'key-2453', group_type: 'all', default_pool_id: pool.id },
      poolsRepo: { get: () => pool, listBindingsByKey: () => [] },
      geminiEnvs: [env],
      model,
    })
  assert.equal(access('gemini-4-hydrogen-high').ok, true)
  const alias = access('h-fast')
  assert.equal(alias.ok, true, JSON.stringify(alias))
  assert.deepEqual(alias.allowedGeminiEnvIds, [env.id])
})

test('R5 legacy tier allowlist keeps base catalog and legacy detail in public handlers and pools', async (t) => {
  const { handler, env } = setup2453(t)
  for (const url of ['/v1/models', '/v1beta/models', '/v1beta/models/gemini-4-hydrogen-high']) {
    const req = makeReq({ method: 'GET', url, groupType: 'all' })
    req.apiKeyRecord.allowed_models = ['gemini-4-hydrogen-high']
    const res = makeRes()
    await handler(req, res)
    assert.equal(res.statusCode, 200, `${url}: ${res.bodyText()}`)
    const body = res.jsonBody()
    assert.equal(
      url === '/v1/models'
        ? body.data?.[0]?.id
        : url === '/v1beta/models'
          ? body.models?.[0]?.baseModelId
          : body.baseModelId,
      'gemini-4-hydrogen',
      url,
    )
  }
  for (const legacy of [true, false]) {
    const filtered = filterModelsForPoolAccess(
      { data: [{ id: 'gemini-4-hydrogen' }, { id: 'gemini-4-neon' }] },
      {
        ok: true,
        legacy,
        allowedModels: ['gemini-4-hydrogen-high'],
        allowedMembers: [{ node_type: 'gemini_env', node_id: env.id }],
      },
      { geminiEnvs: [env] },
    )
    assert.deepEqual(
      filtered.data.map((m) => m.id),
      ['gemini-4-hydrogen'],
    )
  }
  assert.equal(keyAllowsModel(['gemini-4-hydrogen-high'], 'gemini-4-hydrogen'), false)
  assert.equal(keyAllowsModel(['gemini-4-hydrogen-high'], 'gemini-4-hydrogen-low'), false)
})

test('model-catalog SSOT splits Google/Anthropic/OpenAI families and enforces ag- prefix boundary', () => {
  const gem = classifyAntigravityModel('gemini-4-neon')
  assert.deepEqual(gem, {
    id: 'gemini-4-neon',
    public_id: 'gemini-4-neon',
    provider: 'google',
    owned_by: 'google',
    quota_group: 'gemini',
  })

  const argon = classifyAntigravityModel('gemini-4-argon')
  assert.equal(argon.quota_group, 'gemini-argon-wtu')

  const claude = classifyAntigravityModel('claude-sonnet-4-6-high')
  assert.deepEqual(claude, {
    id: 'claude-sonnet-4-6-high',
    public_id: 'anti-claude-sonnet-4-6',
    provider: 'anthropic',
    owned_by: 'anthropic',
    quota_group: '3p',
  })

  const opusThinking = classifyAntigravityModel('claude-opus-4-6-thinking')
  assert.deepEqual(opusThinking, {
    id: 'claude-opus-4-6-thinking',
    public_id: 'anti-claude-opus-4-6',
    provider: 'anthropic',
    owned_by: 'anthropic',
    quota_group: '3p',
  })

  const gpt = classifyAntigravityModel('gpt-oss-120b-medium')
  assert.deepEqual(gpt, {
    id: 'gpt-oss-120b-medium',
    public_id: 'ag-gpt-oss-120b-medium',
    provider: 'openai',
    owned_by: 'openai',
    quota_group: '3p',
  })

  // Routing boundary for `all` keys: ONLY gemini-*, anti-claude-*, ag-* (non-Claude), and known Gemini aliases (`nano-banana-2`) route to Antigravity.
  assert.equal(isAntigravityRoutedModel('gemini-4-neon'), true)
  assert.equal(isAntigravityRoutedModel('nano-banana-2'), true)
  assert.equal(isAntigravityRoutedModel('anti-claude-sonnet-4-6-high'), true)
  assert.equal(isAntigravityRoutedModel('ag-claude-sonnet-4-6-high'), false)
  assert.equal(isAntigravityRoutedModel('ag-gpt-oss-120b-medium'), true)
  assert.equal(isAntigravityRoutedModel('claude-sonnet-4-6'), false)
  assert.equal(isAntigravityRoutedModel('claude-opus-4-6'), false)
  assert.equal(isAntigravityRoutedModel('gpt-5.4'), false)

  assert.equal(isBlockedUpstreamGeminiModel('gemini-4-neon-disabled'), true)
  assert.equal(isBlockedUpstreamGeminiModel('tab_flash_lite_preview'), true)
  assert.equal(isBlockedUpstreamGeminiModel('gemini-3.1-flash-image'), false)

  const rawModels = [
    'gemini-4-neon',
    'gemini-3.1-flash-image',
    'gemini-4-neon-disabled',
    'tab_flash_lite_preview',
    'claude-sonnet-4-6-high',
    'gpt-oss-120b-medium',
  ]
  const nb2Hit = resolveUpstreamModel('nano-banana-2', rawModels, { allowUnprefixedNonGemini: false })
  assert.equal(nb2Hit?.publicId, 'gemini-3.1-flash-image')
  assert.equal(nb2Hit?.upstreamModel, 'gemini-3.1-flash-image')
  assert.equal(resolveUpstreamModel('gemini-4-neon-disabled', rawModels, { allowUnprefixedNonGemini: true }), null)
  assert.equal(resolveUpstreamModel('tab_flash_lite_preview', rawModels, { allowUnprefixedNonGemini: true }), null)
  const hitPrefixed = resolveUpstreamModel('anti-claude-sonnet-4-6-high', rawModels, {
    allowUnprefixedNonGemini: false,
  })
  assert.equal(hitPrefixed.publicId, 'anti-claude-sonnet-4-6')
  assert.equal(hitPrefixed.upstreamModel, 'claude-sonnet-4-6-high')
  assert.equal(hitPrefixed.quotaGroup, '3p')
  assert.equal(resolveUpstreamModel('ag-claude-sonnet-4-6-high', rawModels, { allowUnprefixedNonGemini: true }), null)

  // Bare `claude-*` must NEVER route to Antigravity even when allowUnprefixedNonGemini is true.
  assert.equal(resolveUpstreamModel('claude-sonnet-4-6-high', rawModels, { allowUnprefixedNonGemini: false }), null)
  assert.equal(resolveUpstreamModel('claude-sonnet-4-6-high', rawModels, { allowUnprefixedNonGemini: true }), null)
})

test('scheduler isolates 3p 429 cooldown from gemini quota group and automatically fails over across accounts', async () => {
  const store = {}
  setGeminiModelPolicyTestHooks({
    settings: { get: (k, d = null) => (k in store ? store[k] : d), set: (k, v) => (store[k] = v) },
  })
  try {
    saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })
    let clock = 1_700_000_000_000
    const calls = []
    const envs = [
      {
        id: 'env-a',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        account: {
          state: 'ok',
          model_catalog: [
            { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
            { id: 'claude-sonnet-4-6-high', provider: 'anthropic', quota_group: '3p' },
          ],
          quotas: [],
          quota_groups: [],
        },
      },
      {
        id: 'env-b',
        proxy_id: 'px-2',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        account: {
          state: 'ok',
          model_catalog: [
            { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
            { id: 'claude-sonnet-4-6-high', provider: 'anthropic', quota_group: '3p' },
          ],
          quotas: [],
          quota_groups: [],
        },
      },
    ]

    const scheduler = createGeminiScheduler({
      now: () => clock,
      quotaCooldownMs: 60_000,
      rateLimitRetryDelayMs: 0,
      schedulerRuntime: createMockSchedulerRuntime({ now: () => clock, quotaCooldownMs: 60_000 }),
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: envs }
        if (op === 'get') return envs.find((e) => e.id === payload.id)
        throw new Error(`unexpected op ${op}`)
      },
      callHostStream: async (_op, payload) => {
        calls.push({ id: payload.id, model: payload.model })
        // env-a returns 429 ONLY for claude-sonnet-4-6-high (3p bucket)
        if (payload.id === 'env-a' && payload.model === 'claude-sonnet-4-6-high') {
          return sseResponse(
            [JSON.stringify({ code: 'gemini_quota_exhausted', message: 'Individual quota reached for 3p model' })],
            {
              statusCode: 429,
              contentType: 'application/json',
            },
          )
        }
        return sseResponse([
          `data: ${JSON.stringify({
            candidates: [
              { content: { role: 'model', parts: [{ text: `reply-from-${payload.id}` }] }, finishReason: 'STOP' },
            ],
            usageMetadata: { promptTokenCount: 100, candidatesTokenCount: 50, totalTokenCount: 150 },
          })}\n\n`,
        ])
      },
      resolveProxy: () => 'socks5h://192.0.2.10:1080',
    })

    // Catalog splits models into Google vs anti- prefixed Anthropic with Anthropic-aligned capabilities and accurate owned_by.
    const catalog = await scheduler.catalog()
    assert.deepEqual(
      catalog.models.map((m) => ({ id: m.id, object: m.object, type: m.type, owned_by: m.owned_by })),
      [
        { id: 'gemini-4-neon', object: 'model', type: 'model', owned_by: 'google' },
        { id: 'anti-claude-sonnet-4-6', object: 'model', type: 'model', owned_by: 'anthropic' },
      ],
    )
    assert.equal(catalog.models[0].capabilities.thinking.supported, true)
    assert.equal(catalog.models[0].capabilities.effort.supported, true)
    assert.ok(catalog.models[0].max_input_tokens > 0)

    // 1. Call anti-claude-sonnet-4-6-high -> env-a hits 429 -> seamlessly fails over to env-b with folded publicId & stripped upstream slug!
    const turn1 = await scheduler.stream({
      model: 'anti-claude-sonnet-4-6-high',
      geminiBody: { model: 'anti-claude-sonnet-4-6-high', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      apiKeyRecord: { id: 'k-all', group_type: 'all' },
    })
    assert.equal(turn1.account_id, 'env-b')
    assert.equal(turn1.model, 'anti-claude-sonnet-4-6')
    assert.equal(turn1.upstream_model, 'claude-sonnet-4-6-high')
    assert.equal(turn1.text, 'reply-from-env-b')
    assert.deepEqual(calls, [
      { id: 'env-a', model: 'claude-sonnet-4-6-high' },
      { id: 'env-b', model: 'claude-sonnet-4-6-high' },
    ])

    // 2. Second call to anti-claude-sonnet-4-6-high within cooldown skips env-a completely (0 wasted 429 hits).
    clock += 5_000
    const turn2 = await scheduler.stream({
      model: 'anti-claude-sonnet-4-6-high',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi 2' }] }] },
      apiKeyRecord: { id: 'k-all', group_type: 'all' },
    })
    assert.equal(turn2.account_id, 'env-b')
    assert.equal(calls.length, 3)
    assert.equal(calls[2].id, 'env-b')

    // 3. Call to gemini-4-neon within the same 60s window STILL schedules env-a because `gemini` quota group is NOT cooled!
    const turn3 = await scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi gemini' }] }] },
      apiKeyRecord: { id: 'k-all', group_type: 'all' },
    })
    assert.equal(turn3.account_id, 'env-a')
    assert.equal(turn3.model, 'gemini-4-neon')
    assert.equal(turn3.upstream_model, 'gemini-4-neon')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('scheduler skips proactively exhausted accounts and fails over on verification_required', async () => {
  const store = {}
  setGeminiModelPolicyTestHooks({
    settings: { get: (k, d = null) => (k in store ? store[k] : d), set: (k, v) => (store[k] = v) },
  })
  try {
    saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })
    const futureReset = new Date(Date.now() + 3600_000).toISOString()
    const envs = [
      {
        id: 'env-exhausted',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        account: {
          state: 'ok',
          quotas: [{ model: 'claude-sonnet-4-6-high', remaining_fraction: 0, reset_at: futureReset }],
          quota_groups: [],
        },
      },
      {
        id: 'env-a-verify-fail',
        proxy_id: 'px-2',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        account: { state: 'ok', quotas: [], quota_groups: [] },
      },
      {
        id: 'env-b-healthy',
        proxy_id: 'px-3',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        account: { state: 'ok', quotas: [], quota_groups: [] },
      },
    ]

    const attempted = []
    const scheduler = createGeminiScheduler({
      schedulerRuntime: createMockSchedulerRuntime(),
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: envs }
        if (op === 'get') return envs.find((e) => e.id === payload.id)
        throw new Error(`unexpected op ${op}`)
      },
      callHostStream: async (_op, payload) => {
        attempted.push(payload.id)
        if (payload.id === 'env-a-verify-fail') {
          return sseResponse([JSON.stringify({ code: 'gemini_account_verification_required' })], {
            statusCode: 403,
            contentType: 'application/json',
          })
        }
        return sseResponse([
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'healthy-ok' }] }, finishReason: 'STOP' }],
          })}\n\n`,
        ])
      },
      resolveProxy: () => 'socks5h://192.0.2.10:1080',
    })

    const turn = await scheduler.stream({
      model: 'anti-claude-sonnet-4-6-high',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      apiKeyRecord: { id: 'k-all', group_type: 'all' },
    })
    assert.equal(turn.account_id, 'env-b-healthy')
    // env-exhausted was skipped proactively; env-a-verify-fail failed over cleanly to env-b-healthy!
    assert.deepEqual(attempted, ['env-a-verify-fail', 'env-b-healthy'])
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('Gemini builtin pricing & ag- prefix cost resolution cover Google, Anthropic, and OpenAI variants', () => {
  const store = {}
  setPriceCatalogTestHooks({
    settings: { get: (k, d = null) => (k in store ? store[k] : d), set: (k, v) => (store[k] = v) },
    backgroundRefresh: false,
  })
  try {
    // Google Gemini 4 base + effort suffix (flat across 1M context, no >200K tier)
    const neon = resolvePrice('gemini-4-neon-high')
    assert.equal(neon.platform, 'google')
    assert.equal(neon.id, 'gemini-4-neon')
    const neonCost = calculateCost(
      { input_tokens: 1_000_000, output_tokens: 1_000_000, cache_read_tokens: 1_000_000 },
      'gemini-4-neon-high',
    )
    assert.equal(neonCost.known, true)
    assert.equal(neonCost.long_context, false)
    assert.equal(neonCost.input_cost, 3)
    assert.equal(neonCost.output_cost, 15)
    assert.equal(neonCost.cache_read_cost, 0.15)

    // Tiered Gemini 3.1 Pro still triggers the >200K long-context band
    const gemini31Cost = calculateCost(
      { input_tokens: 1_000_000, output_tokens: 1_000_000, cache_read_tokens: 1_000_000 },
      'gemini-3.1-pro',
    )
    assert.equal(gemini31Cost.known, true)
    assert.equal(gemini31Cost.long_context, true)
    assert.equal(gemini31Cost.input_cost, 4)
    assert.equal(gemini31Cost.output_cost, 18)
    assert.equal(gemini31Cost.cache_read_cost, 0.4)

    // Antigravity-prefixed Anthropic Claude (anti-* and legacy ag-*) reuses exact Anthropic rate table
    const antiClaude = resolvePrice('anti-claude-sonnet-4-6-high')
    assert.equal(antiClaude.platform, 'anthropic')
    assert.equal(antiClaude.id, 'claude-sonnet-4-6')
    const agClaude = resolvePrice('ag-claude-sonnet-4-6-high')
    assert.equal(agClaude.platform, 'anthropic')
    assert.equal(agClaude.id, 'claude-sonnet-4-6')
    const agClaudeCost = calculateCost(
      { input_tokens: 1_000_000, output_tokens: 1_000_000 },
      'anti-claude-sonnet-4-6-high',
    )
    assert.equal(agClaudeCost.known, true)
    assert.equal(agClaudeCost.input_cost, 3)
    assert.equal(agClaudeCost.output_cost, 15)

    // Antigravity-prefixed OpenAI OSS reuses OpenAI rate table
    const agGpt = resolvePrice('ag-gpt-oss-120b-medium')
    assert.equal(agGpt.platform, 'openai')
    assert.equal(agGpt.id, 'gpt-oss-120b')
  } finally {
    setPriceCatalogTestHooks(null)
  }
})

test('Gemini public handler records requestLog once on direct calls and populates external logBag without double logging', async () => {
  const started = []
  const finished = []
  const mockRequestLog = {
    start(req, meta) {
      const ctx = { id: `ctx-${started.length + 1}`, req, meta }
      started.push(ctx)
      return ctx
    },
    finish(ctx, extra) {
      finished.push({ ctx, extra })
    },
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'api_key',
              models_discovered: true,
              models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-1', proxy_id: 'px-1', auth_method: 'api_key' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () =>
      sseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'logged-ok' }] }, finishReason: 'STOP' }],
          usageMetadata: {
            promptTokenCount: 100,
            cachedContentTokenCount: 20,
            candidatesTokenCount: 40,
            totalTokenCount: 140,
          },
        })}\n\n`,
      ]),
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: mockRequestLog,
    groupsRepo: { rateMultiplier: () => 1.5 },
    apiKeyStore: { users: { getById: () => ({ id: 7, role: 'admin' }) } },
  })

  // 1. Direct call (e.g. /v1beta/models/... with `all` key) writes one requestLog entry.
  const res1 = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon:generateContent',
      groupType: 'all',
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    }),
    res1,
  )
  assert.equal(res1.statusCode, 200)
  assert.equal(started.length, 1)
  assert.equal(finished.length, 1)
  assert.equal(finished[0].extra.model, 'gemini-4-neon')
  assert.equal(finished[0].extra.upstream_model, 'gemini-4-neon')
  assert.equal(finished[0].extra.account_id, 'env-1')
  assert.equal(finished[0].extra.vm_id, 'gemini:env-1')
  assert.equal(finished[0].extra.via, 'gemini_api_key')
  assert.equal(finished[0].extra.rate_multiplier, 1.5)
  assert.equal(finished[0].extra.usage.input_tokens, 80)
  assert.equal(finished[0].extra.usage.cache_read_tokens, 20)
  assert.equal(finished[0].extra.usage.output_tokens, 40)

  // 2. Delegated call (from handle-protocol.mjs with external logBag) populates logBag without calling requestLog.finish again.
  const store = {}
  setGeminiModelPolicyTestHooks({
    settings: { get: (k, d = null) => (k in store ? store[k] : d), set: (k, v) => (store[k] = v) },
  })
  try {
    saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })
    const externalLogBag = {}
    const res2 = makeRes()
    await handler(
      makeReq({
        url: '/v1/messages',
        groupType: 'all',
        body: { model: 'anti-claude-sonnet-4-6-high', max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] },
      }),
      res2,
      { logBag: externalLogBag },
    )
    assert.equal(res2.statusCode, 200)
    assert.equal(res2.jsonBody().model, 'anti-claude-sonnet-4-6')
    assert.equal(started.length, 1)
    assert.equal(finished.length, 1)
    assert.equal(externalLogBag.model, 'anti-claude-sonnet-4-6')
    assert.equal(externalLogBag.upstream_model, 'claude-sonnet-4-6-high')
    assert.equal(externalLogBag.vm_id, 'gemini:env-1')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }

  // 3. Panel handler exposes billing_ready ONLY when control plane enables it (still ignores untrusted host value).
  const panelWithBilling = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async () => ({}),
    billingReady: true,
    callHost: async () => ({
      payload_state: 'installed',
      environments: [
        {
          id: 'env-1',
          proxy_id: 'px-1',
          auth_state: 'authorized',
          auth_method: 'oauth',
          models: ['gemini-4-neon'],
          billing_ready: false,
          account: {
            state: 'ok',
            model_catalog: [{ id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' }],
          },
        },
      ],
    }),
  })
  const listed = await panelWithBilling({ method: 'GET' }, { setHeader() {} }, '/api/panel/gemini')
  assert.equal(listed.body.data.environments[0].billing_ready, true)
  assert.deepEqual(listed.body.data.environments[0].account.model_catalog, [
    { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
  ])
})

test('group quota rejects all exhausted accounts before acquisition, preserves 3p and recovers on refresh', async (t) => {
  const store = {}
  setGeminiModelPolicyTestHooks({
    settings: {
      get: (key, fallback = null) => (key in store ? store[key] : fallback),
      set: (key, value) => (store[key] = value),
    },
  })
  t.after(() => setGeminiModelPolicyTestHooks(null))
  saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })
  const reset = new Date(Date.now() + 120_000).toISOString()
  const env = {
    id: 'quota-env',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-4-neon', 'claude-sonnet-4-6-high'],
    capabilities: [...NATIVE_TUI_CAPABILITIES],
    account: {
      state: 'ok',
      quotas: [],
      quota_groups: [
        {
          name: 'Gemini Models',
          windows: [
            { id: 'gemini-5h', remaining_fraction: 0, reset_at: reset },
            { id: 'gemini-weekly', remaining_fraction: 0.5, reset_at: reset },
          ],
        },
      ],
    },
  }
  let acquisitions = 0
  let calls = 0
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime({
      onAcquire: () => {
        acquisitions++
      },
    }),
    callHost: async (op) => (op === 'list' ? { payload_state: 'installed', environments: [env] } : env),
    callHostStream: async () => {
      calls++
      return sseResponse([
        `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }] })}\n\n`,
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })
  const params = {
    model: 'gemini-4-neon',
    apiKeyRecord: { id: 'key', group_type: 'all' },
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
  }
  await assert.rejects(scheduler.stream(params), (error) => {
    assert.equal(error.code, 'gemini_quota_exhausted')
    assert.equal(error.status, 429)
    assert.equal(error.attemptCount, 0)
    assert.ok(error.retryAfter > 0 && error.retryAfter <= 120)
    return true
  })
  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    apiKeyStore: { users: { getById: () => ({ id: 7, role: 'admin' }) } },
  })
  const response = makeRes()
  const logBag = {}
  await handler(
    makeReq({ url: '/v1beta/models/gemini-4-neon:generateContent', groupType: 'all', body: params.geminiBody }),
    response,
    { logBag },
  )
  assert.equal(response.statusCode, 429)
  assert.equal(response.jsonBody().error.details[0].reason, 'gemini_quota_exhausted')
  assert.ok(Number(response.headers['retry-after']) > 0)
  assert.equal(logBag.attempt_count, 0)
  assert.equal(logBag.upstream_status ?? null, null)
  assert.equal(acquisitions, 0)
  assert.equal(calls, 0)
  assert.equal((await scheduler.stream({ ...params, model: 'anti-claude-sonnet-4-6-high' })).account_id, env.id)
  env.account.quota_groups[0].windows[0].remaining_fraction = 0.5
  scheduler.invalidateCatalogCache()
  assert.equal((await scheduler.stream(params)).account_id, env.id)
  assert.equal(calls, 2)
})

test('catalog folds cross-account tiers, /v1beta/models exposes rich metadata, and untiered upstream injects default effort across all 4 wire protocols', async (t) => {
  const settings = new Map()
  setGeminiModelPolicyTestHooks({
    settings: { get: (k, fb) => settings.get(k) ?? fb, set: (k, v) => settings.set(k, v) },
  })
  t.after(() => setGeminiModelPolicyTestHooks(null))
  assert.equal(DEFAULT_GEMINI_EFFORT, 'medium')

  const directRecords = []
  const directClient = {
    invalidate() {},
    async cancelDirectTurn() {},
    async resolveTarget({ id }) {
      return {
        kind: 'session',
        socketPath: `/tmp/${id}.sock`,
        token: 'tok',
        envId: id,
        capabilities: [...FULL_GEMINI_CAPABILITIES, 'acp_admission_v1', 'provider_result_v2'],
        protocolCapabilities: {
          internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-responses', 'openai-chat'],
          provider_result_v2: true,
          acp_admission_v1: true,
        },
      }
    },
    async openDirectStream(target, opts) {
      directRecords.push({
        envId: target.envId,
        model: opts.model,
        wireProtocol: opts.wireProtocol,
        body: opts.bodyObj,
      })
      return {
        ok: true,
        res: sseResponse([
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 4, totalTokenCount: 14 },
          })}\n\n`,
          `event: kin_provider_result\ndata: ${JSON.stringify({
            visible_output: true,
            provider_complete: true,
            finish_reason: 'STOP',
            usage: { input_tokens: 10, output_tokens: 4 },
          })}\n\n`,
        ]),
      }
    },
  }

  let envConfigs = [
    {
      id: 'env-tier-a',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-low', 'gemini-4-neon-medium', 'gemini-3.8-flash', 'gemini-3.1-flash-image'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
    {
      id: 'env-tier-b',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-high', 'gemini-4-neon-xhigh'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]

  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    directClient,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envConfigs }
      if (op === 'get') return { id: payload.id, proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: async () => {
      throw new Error('should use directClient')
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  // 1. Cross-account catalog folding merges `supported_efforts` union and emits Anthropic-aligned entries + /v1beta/models metadata.
  const cat = await scheduler.catalog()
  const ids = cat.models.map((m) => m.id)
  assert.equal(
    ids.some((id) => /^gemini-.*-(minimal|low|medium|high|xhigh)$/.test(id)),
    false,
    'catalog must never expose tiered Gemini IDs',
  )
  const neonEntry = cat.models.find((m) => m.id === 'gemini-4-neon')
  assert.ok(neonEntry)
  assert.deepEqual(neonEntry.capabilities.supported_efforts, ['low', 'medium', 'high', 'xhigh'])
  assert.equal(neonEntry.capabilities.effort.xhigh.supported, true)
  assert.equal(neonEntry.capabilities.thinking.supported, true)

  const betaList = formatGoogleModelList(cat.models)
  const betaNeon = betaList.models.find((m) => m.baseModelId === 'gemini-4-neon')
  assert.equal(betaNeon.displayName, 'Gemini 4 Neon')
  assert.equal(betaNeon.thinking, true)
  assert.ok(betaNeon.inputTokenLimit > 0)
  assert.ok(betaNeon.outputTokenLimit > 0)
  assert.deepEqual(betaNeon.supportedThinkingLevels, ['low', 'medium', 'high', 'xhigh'])
  assert.equal(betaNeon.defaultThinkingLevel, 'medium')
  assert.equal(betaNeon.capabilities.effort.supported, true)

  const betaImage = googleModelEntry(cat.models.find((m) => m.id === 'gemini-3.1-flash-image'))
  assert.equal(betaImage.thinking, false)
  assert.deepEqual(betaImage.supportedThinkingLevels, [])
  assert.equal(betaImage.defaultThinkingLevel, 'off')

  // 2. Untiered `gemini-3.8-flash` injects resolved default effort across all 4 wire protocols without overwriting explicit config.
  const adminApiKeyStore = { users: { getById: () => ({ id: 7, role: 'admin' }) } }
  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    apiKeyStore: adminApiKeyStore,
  })

  const outboundObserved = []
  const runStreamWithObserve = (params) =>
    scheduler.stream({
      ...params,
      onOutboundBody: (body, meta) => outboundObserved.push({ wire: meta.wireProtocol, body }),
    })

  // (a) Anthropic omitted thinking -> injects `thinking: { type: 'adaptive' }` + `output_config: { effort: 'medium' }`
  const anthTurn = await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    inboundProtocol: 'anthropic',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      max_tokens: 256,
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.equal(anthTurn.model, 'gemini-3.8-flash')
  assert.equal(anthTurn.dispatched_model, 'gemini-3.8-flash')
  assert.equal(anthTurn.resolved_effort, 'medium')
  assert.deepEqual(outboundObserved.at(-1).body.thinking, { type: 'adaptive' })
  assert.deepEqual(outboundObserved.at(-1).body.output_config, { effort: 'medium' })

  // (b) Anthropic bare `thinking: { type: 'adaptive' }` without `output_config.effort` -> injects `output_config.effort: 'medium'` & preserves `thinking`
  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    inboundProtocol: 'anthropic',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      max_tokens: 256,
      thinking: { type: 'adaptive', display: 'omitted' },
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.deepEqual(outboundObserved.at(-1).body.thinking, { type: 'adaptive', display: 'omitted' })
  assert.deepEqual(outboundObserved.at(-1).body.output_config, { effort: 'medium' })

  // (c) Anthropic explicit `enabled` budget or `output_config.effort` is NEVER overwritten
  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    requestedEffort: 'high',
    inboundProtocol: 'anthropic',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      max_tokens: 256,
      thinking: { type: 'enabled', budget_tokens: 6000 },
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.deepEqual(outboundObserved.at(-1).body.thinking, { type: 'enabled', budget_tokens: 6000 })
  assert.equal(outboundObserved.at(-1).body.output_config, undefined)

  // (d) Anthropic disabled (`thinking: { type: 'disabled' }` and `output_config: { effort: 'none' }`) NEVER injects effort
  const disTurn = await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    thinkingDisabled: true,
    inboundProtocol: 'anthropic',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      max_tokens: 256,
      thinking: { type: 'disabled' },
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.equal(disTurn.resolved_effort, 'off')
  assert.equal(outboundObserved.at(-1).body.output_config, undefined)

  // (e) OpenAI Chat omitted -> injects `reasoning_effort: 'medium'`; explicit preserved
  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    inboundProtocol: 'openai-chat',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.equal(outboundObserved.at(-1).body.reasoning_effort, 'medium')

  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    requestedEffort: 'high',
    inboundProtocol: 'openai-chat',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      reasoning_effort: 'high',
      messages: [{ role: 'user', content: 'hi' }],
    },
  })
  assert.equal(outboundObserved.at(-1).body.reasoning_effort, 'high')

  // (f) OpenAI Responses omitted -> injects `reasoning.effort: 'medium'` (preserving `summary`)
  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    inboundProtocol: 'openai-responses',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      reasoning: { summary: 'concise' },
      input: 'hi',
    },
  })
  assert.deepEqual(outboundObserved.at(-1).body.reasoning, { summary: 'concise', effort: 'medium' })

  // (g) Gemini native omitted -> injects `generationConfig.thinkingConfig.thinkingLevel: 'medium'`
  await runStreamWithObserve({
    model: 'gemini-3.8-flash',
    inboundProtocol: 'gemini',
    rawInboundBody: {
      model: 'gemini-3.8-flash',
      contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
    },
  })
  assert.equal(outboundObserved.at(-1).body.generationConfig.thinkingConfig.thinkingLevel, 'medium')

  // (h) Non-thinking image model NEVER injects effort
  const imgTurn = await runStreamWithObserve({
    model: 'gemini-3.1-flash-image',
    inboundProtocol: 'openai-chat',
    rawInboundBody: {
      model: 'gemini-3.1-flash-image',
      messages: [{ role: 'user', content: 'draw a cat' }],
    },
  })
  assert.equal(imgTurn.resolved_effort, 'off')
  assert.equal(outboundObserved.at(-1).body.reasoning_effort, undefined)

  // 3. Tiered account alignment: when an account only exposes `['gemini-4-neon-medium', 'gemini-4-neon-high']`,
  //    both `stream()` and `complete()` align defaultEffort to `'medium'` -> `dispatched_model: 'gemini-4-neon-medium'`.
  envConfigs = [
    {
      id: 'env-tier-med',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-medium', 'gemini-4-neon-high'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]
  scheduler.invalidateCatalogCache()
  const alignedComplete = await scheduler.complete({ model: 'gemini-4-neon', text: 'hi' })
  assert.equal(alignedComplete.model, 'gemini-4-neon')
  assert.equal(alignedComplete.dispatched_model, 'gemini-4-neon-medium')
  assert.equal(alignedComplete.resolved_effort, 'medium')

  // 4. `handleGeminiPublic` targetBodyFor fallback + `logBag` canonical model & `reasoning_effort`.
  const logBag = {}
  const publicRes = makeRes()
  await handler(
    makeReq({
      method: 'POST',
      url: '/v1/messages',
      groupType: 'all',
      body: {
        model: 'gemini-4-neon',
        max_tokens: 128,
        thinking: { type: 'adaptive' },
        messages: [{ role: 'user', content: 'hello' }],
      },
    }),
    publicRes,
    { logBag },
  )
  assert.equal(publicRes.statusCode, 200, publicRes.bodyText())
  assert.equal(logBag.model, 'gemini-4-neon')
  assert.equal(logBag.reasoning_effort, 'medium')

  // Fallback targetBodyFor (no direct anthropic wire) with omitted thinking on thinking-capable model injects thinkingConfig
  const fallbackSent = []
  const fallbackScheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op, payload) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-fb',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-3.8-flash'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: payload.id, proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: async (_op, payload) => {
      fallbackSent.push(payload.body)
      return sseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'fb-ok' }] }, finishReason: 'STOP' }],
          usageMetadata: { promptTokenCount: 5, candidatesTokenCount: 2, totalTokenCount: 7 },
        })}\n\n`,
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })
  const fallbackHandler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler: fallbackScheduler,
    apiKeyStore: adminApiKeyStore,
  })
  const fbLogBag = {}
  const fbRes = makeRes()
  await fallbackHandler(
    makeReq({
      method: 'POST',
      url: '/v1/messages',
      groupType: 'all',
      body: {
        model: 'gemini-3.8-flash',
        max_tokens: 128,
        thinking: { type: 'adaptive' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    }),
    fbRes,
    { logBag: fbLogBag },
  )
  assert.equal(fbRes.statusCode, 200)
  assert.equal(fallbackSent[0].generationConfig.thinkingConfig.thinkingLevel, 'medium')
  assert.equal(fbLogBag.model, 'gemini-3.8-flash')
  assert.equal(fbLogBag.reasoning_effort, 'medium')
})
