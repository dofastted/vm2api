import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import http from 'node:http'
import { Readable } from 'node:stream'
import test from 'node:test'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { normalizeStickyPlatform, scopeStickyKey } from '../../src/lib/pool/sticky-router.mjs'
import {
  buildDirectEnvelope,
  extractCragErrorFields,
  mapCragWorkerError,
  normalizeTargetCapabilities,
} from '../../src/lib/gemini/direct-client.mjs'
import {
  buildGeminiFailureReport,
  classifyGeminiFailure,
  isGeminiContextOverflowFailure,
  isTransientSameAccountRetryable,
  resolveGeminiErrorScope,
  shouldInvalidateGeminiCatalog,
  shouldTripGeminiCircuit,
} from '../../src/lib/gemini/error-policy.mjs'
import {
  DEFAULT_GEMINI_ROUTING,
  mergeGeminiRouting,
  normalizeGeminiRouting,
  validateGeminiRoutingPatch,
} from '../../src/lib/gemini/routing-config.mjs'
import {
  GEMINI_TOKEN_REFRESH_SKEW_SECS,
  checkGeminiAccounts,
  createGeminiPanelHandler,
  createGeminiPublicHandler,
  reconcileGeminiAccountCheck,
} from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler, localSocketResetFailure } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { isGeminiUsageProbeTarget } from '../../src/lib/gemini/usage-probe-monitor.mjs'
import { FULL_GEMINI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import {
  getGeminiModelPolicy,
  saveGeminiModelPolicy,
  setGeminiModelPolicyTestHooks,
} from '../../src/lib/protocol/gemini-model-policy.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

function makeMockGeminiRuntime() {
  let seq = 0
  return {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const key = allowed.find((k) => !excluded.has(k))
      if (!key) {
        throw new SchedulerApiError({
          status: 429,
          code: 'pool_exhausted',
          message: 'No gemini environment available',
          retryAfterSec: 5,
        })
      }
      const id = key.split(':').slice(1).join(':')
      return {
        lease_id: `gem-lease-${++seq}`,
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
  }
}

test('Gemini quota decisions distinguish group-scoped vs account-wide cooldown and honor real retryAfterMs', () => {
  const now = 1_700_000_000_000
  const modelQuota = classifyGeminiFailure(
    { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: 'model quota exhausted', retryAfterMs: 90_000 },
    { now, model: 'gemini-4-neon' },
  )
  assert.equal(modelQuota.scope, 'model')
  assert.equal(modelQuota.reason, 'quota_exhausted_cooldown')
  assert.equal(modelQuota.schedulerErrorClass, 'quota_exhausted')
  assert.equal(modelQuota.cooldownScope, 'group:gemini')
  assert.equal(modelQuota.decision.scope, 'model')
  assert.equal(modelQuota.decision.stateEffect, 'cooldown_model')
  assert.equal(modelQuota.decision.cooldownUntilMs, now + 90_000)
  assert.equal(modelQuota.decision.action, 'return')
  assert.equal(modelQuota.failoverable, false)

  const acctQuota = classifyGeminiFailure(
    {
      code: 'gemini_quota_exhausted',
      upstreamStatus: 429,
      message: 'subscription quota exhausted',
      retryAfterMs: 90_000,
    },
    { now, model: 'gemini-4-neon' },
  )
  assert.equal(acctQuota.scope, 'account')
  assert.equal(acctQuota.reason, 'account_quota_exhausted')
  assert.equal(acctQuota.schedulerErrorClass, 'quota_exhausted')
  // Account-level wording keeps the account decision but only cools the request's quota group.
  assert.equal(acctQuota.cooldownScope, 'group:gemini')
  assert.equal(acctQuota.decision.scope, 'account')
  assert.equal(acctQuota.decision.stateEffect, 'cooldown_account')
  assert.equal(acctQuota.decision.cooldownUntilMs, now + 90_000)
  assert.equal(acctQuota.decision.action, 'return')
  assert.equal(acctQuota.failoverable, false)
})

function sseResponse(chunks, { statusCode = 200, contentType = 'text/event-stream', headers = {} } = {}) {
  return {
    statusCode,
    headers: { 'content-type': contentType, ...headers },
    async *[Symbol.asyncIterator]() {
      for (const chunk of chunks) {
        yield Buffer.from(chunk)
      }
    },
    destroy() {},
  }
}

function okSse(text) {
  return sseResponse([
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text }] }, finishReason: 'STOP' }],
    })}\n\n`,
  ])
}

function makeEnv(id, extra = {}) {
  return {
    id,
    name: id,
    proxy_id: `px-${id}`,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    models_discovered: true,
    max_concurrency: 4,
    capabilities: ['streaming', 'multi_turn'],
    models: ['gemini-4-neon-high'],
    account: { state: 'ok', checked_at: '2026-11-26T00:00:00Z', quotas: [], quota_groups: [] },
    ...extra,
  }
}

function makeMemoryStickyRouter() {
  const rows = new Map()
  return {
    rows,
    extractPoolKey(req, body, { platform } = {}) {
      const sid = req?.headers?.['x-session-id'] || body?.conversation_id || ''
      if (!sid) return null
      return scopeStickyKey(`k1:${sid}`, platform)
    },
    resolve(key, { platform } = {}) {
      const scoped = scopeStickyKey(key, platform)
      return rows.get(scoped) || null
    },
    bind(key, value, { platform } = {}) {
      const scoped = scopeStickyKey(key, platform)
      rows.set(scoped, { ...value })
    },
    unbind(key, { platform } = {}) {
      const scoped = scopeStickyKey(key, platform)
      rows.delete(scoped)
    },
  }
}

test('agy maxMessageTokens context overflow maps to a request-scoped 400 that never trips circuits or poison', () => {
  const agyMessage =
    'agent executor error: generating and executing: serializing trajectory: maxMessageTokens must be positive, got 0'
  for (const [name, status, body] of [
    ['raw worker', 502, { error: agyMessage, code: 'acp_executor_error' }],
    ['raw worker no code', 502, { message: `Agent execution terminated due to error. ${agyMessage}` }],
    [
      'host flattened with failover hints',
      502,
      {
        code: 'gemini_inference_failed',
        message: agyMessage,
        upstream_status: 502,
        retryable: true,
        failoverable: true,
      },
    ],
    [
      'host mapped 400',
      400,
      { code: 'gemini_invalid_request', message: agyMessage, worker_code: 'acp_executor_error' },
    ],
    [
      'craggemini 0.6.12 direct 400 context_length_exceeded',
      400,
      {
        code: 'context_length_exceeded',
        error:
          'The input token count exceeds the maximum number of tokens allowed for this model. Compact or truncate the conversation history and retry.',
        retryable: false,
        failoverable: false,
      },
    ],
    [
      'craggemini 0.6.12 nested OpenAI 400 context_length_exceeded',
      400,
      {
        error: {
          type: 'invalid_request_error',
          code: 'context_length_exceeded',
          message:
            'The input token count exceeds the maximum number of tokens allowed for this model. Compact or truncate the conversation history and retry.',
        },
      },
    ],
    [
      'craggemini 0.6.12 nested Gemini ErrorInfo context_length_exceeded',
      400,
      {
        error: {
          code: 400,
          status: 'INVALID_ARGUMENT',
          message:
            'The input token count exceeds the maximum number of tokens allowed for this model. Compact or truncate the conversation history and retry.',
          details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'context_length_exceeded' }],
        },
      },
    ],
    [
      'python host forwarded worker_code=context_length_exceeded',
      400,
      {
        code: 'gemini_invalid_request',
        worker_code: 'context_length_exceeded',
        message:
          'The input token count exceeds the maximum number of tokens allowed for this model. Compact or truncate the conversation history and retry.',
        retryable: false,
        failoverable: false,
      },
    ],
    ['explicit context_length_exceeded code', 400, { code: 'context_length_exceeded', message: 'context window full' }],
    [
      'host flattened worker_code context_length_exceeded',
      400,
      { code: 'gemini_invalid_request', worker_code: 'context_length_exceeded', message: 'context window full' },
    ],
    [
      'serializing trajectory no messages fit',
      502,
      {
        code: 'acp_executor_error',
        error:
          'agent executor error: generating and executing: serializing trajectory: no messages fit in token budget',
      },
    ],
    [
      'serializing trajectory too many tokens',
      502,
      {
        code: 'gemini_inference_failed',
        message: 'serializing trajectory: too many tokens for model input window',
        retryable: true,
        failoverable: true,
      },
    ],
  ]) {
    const err = mapCragWorkerError(status, body)
    assert.equal(err.status, 400, name)
    assert.equal(err.upstreamStatus, 400, name)
    assert.equal(err.code, 'gemini_invalid_request', name)
    assert.deepEqual(err.details, { reason: 'context_length_exceeded' }, name)
    assert.match(err.message, /^The input token count exceeds the maximum number of tokens allowed/, name)
    assert.equal(err.retryable, false, name)
    assert.equal(err.failoverable, false, name)
    assert.equal(err.tripCircuit, false, name)
    assert.equal(err.localError, true, name)
    assert.equal(isGeminiContextOverflowFailure(err), true, name)

    const policy = classifyGeminiFailure(err, { attemptUpstreamStatus: err.upstreamStatus })
    assert.equal(policy.scope, 'request', name)
    assert.equal(policy.action, 'stop', name)
    assert.equal(policy.circuit, false, name)
    assert.equal(policy.schedulerErrorClass, 'context_too_long', name)
    assert.equal(shouldTripGeminiCircuit(err, policy), false, name)
    const report = buildGeminiFailureReport(err, err.upstreamStatus, policy)
    assert.equal(report.http_status, 400, name)
    assert.equal(report.error_class, 'context_too_long', name)
  }

  // A failure still carrying the raw agy text (e.g. a stream error that bypassed host mapping) is
  // recognized by message alone and is never retried, failed over or counted against the slot.
  const raw = { code: 'gemini_inference_failed', status: 502, upstreamStatus: 502, message: agyMessage }
  const rawPolicy = classifyGeminiFailure(raw, { attemptUpstreamStatus: 502 })
  assert.equal(rawPolicy.action, 'stop')
  assert.equal(rawPolicy.circuit, false)
  assert.equal(rawPolicy.retrySameAccount, false)
  assert.equal(rawPolicy.schedulerErrorClass, 'context_too_long')
  assert.equal(shouldTripGeminiCircuit(raw, rawPolicy), false)

  // A direct failure carrying code='context_length_exceeded' also maps to request-scoped stop with zero failover/circuit.
  const directCode = { code: 'context_length_exceeded', status: 400, upstreamStatus: 400, message: 'Input too long' }
  assert.equal(isGeminiContextOverflowFailure(directCode), true)
  const directCodePolicy = classifyGeminiFailure(directCode, { attemptUpstreamStatus: 400 })
  assert.equal(directCodePolicy.scope, 'request')
  assert.equal(directCodePolicy.action, 'stop')
  assert.equal(directCodePolicy.circuit, false)
  assert.equal(directCodePolicy.retrySameAccount, false)
  assert.equal(directCodePolicy.schedulerErrorClass, 'context_too_long')
  assert.equal(shouldTripGeminiCircuit(directCode, directCodePolicy), false)

  // Unrelated 502s keep their failover semantics.
  const other = mapCragWorkerError(502, { code: 'acp_executor_error', message: 'agent executor error: stream reset' })
  assert.equal(other.code, 'gemini_inference_invalid_output')
  assert.equal(isGeminiContextOverflowFailure(other), false)
  assert.equal(classifyGeminiFailure(other).action, 'continue')
})

test('StickyRouter platform normalization supports gemini and routing-config validates new 502 & account check fields', () => {
  assert.equal(normalizeStickyPlatform('gemini'), 'gemini')
  assert.equal(normalizeStickyPlatform('antigravity'), 'gemini')
  assert.equal(scopeStickyKey('k1:sess-1', 'gemini'), 'p:gemini:k1:sess-1')

  const def = normalizeGeminiRouting({})
  assert.equal(def.failover.unschedulable_on_502, false)
  assert.equal(def.pool.account_check_interval_secs, 300)

  assert.throws(() => validateGeminiRoutingPatch({ gemini: { failover: { unschedulable_on_502: 'yes' } } }), {
    code: 'invalid_gemini_failover',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { account_check_interval_secs: 30 } } }), {
    code: 'invalid_gemini_pool',
  })
  validateGeminiRoutingPatch({
    gemini: { failover: { unschedulable_on_502: false }, pool: { account_check_interval_secs: 0 } },
  })
  const merged = mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
    failover: { unschedulable_on_502: false },
    pool: { account_check_interval_secs: 600 },
  })
  assert.equal(merged.failover.unschedulable_on_502, false)
  assert.equal(merged.pool.account_check_interval_secs, 600)
})

test('Req 1: Gemini sticky session reuses Codex StickyRouter, fails over immediately on 429 when alternates exist, and retries once with restart_resume on single-account pool', async () => {
  const envs = [makeEnv('env-a'), makeEnv('env-b')]
  const stickyRouter = makeMemoryStickyRouter()
  const inferCalls = []
  let failAWith429 = false

  const stickyBySession = new Map()
  const activeLeases = new Map()
  let leaseSeq = 0
  const stickyRuntime = {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const pinned = params.sessionId ? stickyBySession.get(params.sessionId) : null
      const key =
        pinned && allowed.includes(pinned) && !excluded.has(pinned) ? pinned : allowed.find((k) => !excluded.has(k))
      if (!key) {
        throw new SchedulerApiError({
          status: 429,
          code: 'pool_exhausted',
          message: 'No gemini environment available',
          retryAfterSec: 5,
        })
      }
      const id = key.split(':').slice(1).join(':')
      const leaseId = `gem-sticky-${++leaseSeq}`
      activeLeases.set(leaseId, { sessionId: params.sessionId || null, nodeKey: key })
      return {
        lease_id: leaseId,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId || '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: pinned === key ? 'session_sticky' : 'balanced' } },
      }
    },
    async switchNode(body) {
      activeLeases.delete(body.release_lease_id)
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease(leaseId) {
      const rec = activeLeases.get(leaseId)
      if (rec?.sessionId) stickyBySession.set(rec.sessionId, rec.nodeKey)
    },
    async releaseLease(leaseId, payload) {
      const rec = activeLeases.get(leaseId)
      activeLeases.delete(leaseId)
      if (rec?.sessionId && payload?.outcome === 'ok') {
        stickyBySession.set(rec.sessionId, rec.nodeKey)
      }
    },
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: stickyRuntime,
    stickyRouter,
    rateLimitRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      inferCalls.push({
        id: payload.id,
        restart_resume: payload.restart_resume === true,
        conversation_id: payload.body?.conversation_id || null,
      })
      if (payload.id === 'env-a' && failAWith429) {
        return sseResponse([JSON.stringify({ code: 'gemini_upstream_unavailable', message: 'overloaded' })], {
          statusCode: 503,
          contentType: 'application/json',
        })
      }
      return okSse(`ok-from-${payload.id}`)
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  // Turn 1 pins sticky session to env-a in Rust scheduler runtime and remembers outbound conversation_id.
  const t1 = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'first turn',
    stickyKey: 'k1:sess-429',
  })
  assert.equal(t1.account_id, 'env-a')
  assert.equal(stickyBySession.get('k1:sess-429'), 'gemini_env:env-a')
  assert.ok(t1.conversation_id, 'outbound conversation_id is minted and returned')

  // Turn 2: env-a hits 429 with healthy alternate env-b -> must failover IMMEDIATELY to env-b
  // (no double-hammering env-a), releasing sticky and minting a new conv id!
  failAWith429 = true
  const beforeTurn2 = inferCalls.length
  const t2 = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'second turn hits 429',
    stickyKey: 'k1:sess-429',
  })
  assert.equal(t2.account_id, 'env-b')
  const turn2Calls = inferCalls.slice(beforeTurn2)
  assert.equal(turn2Calls.length, 2, '1st try env-a (429) -> immediate failover to env-b (ok)')
  assert.equal(turn2Calls[0].id, 'env-a')
  assert.equal(turn2Calls[0].restart_resume, false)
  assert.equal(turn2Calls[1].id, 'env-b')
  assert.equal(turn2Calls[1].restart_resume, false)
  assert.notEqual(
    turn2Calls[1].conversation_id,
    turn2Calls[0].conversation_id,
    'switching account must mint a new conversation_id',
  )

  // Single-account pool fallback: with no alternate account, 429 retries env-a ONCE with restart_resume:true
  // keeping the exact same conversation_id.
  const singleCalls = []
  let singleAttempt = 0
  // Single-account pool 429: no legacy Node-side silent sleep retry — releases lease to Rust with rate_limit429.
  const singleReleases = []
  const singleRt = makeMockGeminiRuntime()
  singleRt.releaseLease = async (_lid, payload) => {
    singleReleases.push(payload)
  }
  const singleScheduler = createGeminiScheduler({
    schedulerRuntime: singleRt,
    stickyRouter: makeMemoryStickyRouter(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [makeEnv('env-only')] }
      if (op === 'get') return payload.id === 'env-only' ? makeEnv('env-only') : null
      return {}
    },
    callHostStream: async (_op, payload) => {
      singleAttempt += 1
      singleCalls.push({
        id: payload.id,
        restart_resume: payload.restart_resume === true,
        conversation_id: payload.body?.conversation_id || null,
      })
      return sseResponse([JSON.stringify({ code: 'gemini_quota_exhausted', message: 'rate limited' })], {
        statusCode: 429,
        contentType: 'application/json',
      })
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  await assert.rejects(
    () =>
      singleScheduler.complete({
        model: 'gemini-4-neon-high',
        text: 'single account 429 reports to rust',
        stickyKey: 'k1:sess-single-429',
      }),
    (err) => err.status === 429 && err.code === 'gemini_quota_exhausted',
  )
  assert.equal(singleCalls.length, 1, 'Node must not silently retry 429 on single account behind Rust scheduler')
  assert.equal(singleCalls[0].restart_resume, false)
  assert.equal(singleReleases[0]?.error_class, 'rate_limit429')
  assert.equal(singleReleases[0]?.cooldown_scope, 'group:gemini')
  assert.equal(
    turn2Calls[1].conversation_id.includes(':'),
    false,
    'switched recovery conversation_id must use _r<epoch> without colon',
  )
  assert.equal(stickyBySession.get('k1:sess-429'), 'gemini_env:env-b', 'sticky binding migrated cleanly after failover')

  // Verify buildDirectEnvelope forwards restart_resume: true when requested and strips colon conv ids.
  const envPayload = buildDirectEnvelope({
    model: 'gemini-4-neon-high',
    requestId: 'req-1',
    bodyObj: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    restartResume: true,
    conversationId: 'cs_abcd1234_r1',
  })
  assert.equal(envPayload.restart_resume, true)
  assert.equal(envPayload.conversation_id, 'cs_abcd1234_r1')
  const colonPayload = buildDirectEnvelope({
    model: 'gemini-4-neon-high',
    requestId: 'req-2',
    bodyObj: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    conversationId: 'cs_abcd1234:r1',
  })
  assert.equal(colonPayload.conversation_id, undefined, 'colon conversation_id must be rejected before wire')
})

test('a large request Google rejects with RESOURCE_EXHAUSTED on two accounts is quarantined without touching the rest of the pool', async () => {
  const envs = [makeEnv('env-a'), makeEnv('env-b'), makeEnv('env-c')]
  const exhausted = 'Resource has been exhausted (e.g. check quota).: RESOURCE_EXHAUSTED (code 429)'
  const calls = []
  let reply = () => exhausted
  // The worker labels a bare upstream 429 with this reason.
  const bare = { upstream_reason: 'gemini_quota_exhausted' }
  let details = bare
  let holdAcquire = null
  const runtime = makeMockGeminiRuntime()
  const acquireNode = runtime.acquireNode.bind(runtime)
  let acquireTurn = 0
  runtime.acquireNode = async (params, ...rest) => {
    await holdAcquire
    // Alternate across env-a and env-b across separate requests (simulating post-429 account cooldown)
    // so repeatRateLimitGuard observes rejections from 2 distinct accounts without touching env-c.
    const preferred = acquireTurn++ % 2 === 0 ? 'env-a' : 'env-b'
    const excludeNodes = envs.filter((e) => e.id !== preferred).map((e) => `gemini_env:${e.id}`)
    return acquireNode({ ...params, excludeNodes }, ...rest)
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    stickyRouter: makeMemoryStickyRouter(),
    rateLimitRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      calls.push(payload.id)
      const message = reply(payload)
      if (!message) return okSse('ok')
      return sseResponse([JSON.stringify({ code: 'gemini_quota_exhausted', message, ...details })], {
        statusCode: 429,
        contentType: 'application/json',
      })
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  const send = (text) => {
    const body = { contents: [{ role: 'user', parts: [{ text }] }] }
    return scheduler.complete({ model: 'gemini-4-neon-high', text, geminiBody: body, rawInboundBody: body })
  }
  const large = 'x'.repeat(150_000)

  await assert.rejects(send(large), (err) => err.status === 429 && err.attemptCount === 1)
  assert.equal(new Set(calls).size, 1, 'Google upstream 429 must stop after 1 account without touching peers')
  assert.equal(calls.length, 1, 'no failover or same-account replay on 429')

  // Second request of the exact same large payload (on a second account after env-a cools) triggers repeatRateLimitGuard.
  await assert.rejects(send(large), (err) => err.status === 429)
  assert.equal(calls.length, 2, 'second request records rejection on second account')

  await assert.rejects(send(large), (err) => err.status === 429 && err.retryAfter > 0)
  assert.equal(calls.length, 2, 'a replay is answered locally once quarantined')

  reply = () => null
  assert.equal((await send(`${large}y`)).text, 'ok', 'a changed request is dispatched')
  assert.equal((await send('hi')).text, 'ok', 'other requests are unaffected')

  // The worker's own cooldown answer never reached Google, so it is not evidence against the request.
  reply = () => 'account env-a is in active rate_limited_generic cooldown for model gemini-4-neon-high'
  await assert.rejects(send(`${large}z`))
  reply = () => null
  assert.equal((await send(`${large}z`)).text, 'ok')

  // QUOTA_EXHAUSTED stops on 1 attempt without failing over across accounts.
  details = { upstream_reason: 'QUOTA_EXHAUSTED' }
  reply = () => exhausted
  await assert.rejects(send(`${large}q`), (err) => err.status === 429 && err.attemptCount === 1)
  details = bare

  // A replay already waiting for its lease when the quarantine starts is not dispatched either.
  let openGate
  holdAcquire = new Promise((resolve) => {
    openGate = resolve
  })
  const queued = send(`${large}w`)
  await new Promise((resolve) => setTimeout(resolve, 20))
  holdAcquire = null
  reply = () => exhausted
  await assert.rejects(send(`${large}w`))
  await assert.rejects(send(`${large}w`))
  const dispatched = calls.length
  openGate()
  await assert.rejects(queued, (err) => err.status === 429 && err.retryAfter > 0)
  assert.equal(calls.length, dispatched)

  // Small bodies (health probes) are never quarantined.
  reply = () => exhausted
  await assert.rejects(send('ping'))
  reply = () => null
  assert.equal((await send('ping')).text, 'ok')
})

test('Req 2: 503/529/502/520/empty/HTML-403 inherit Anthropic failover without parking accounts unschedulable', async () => {
  // Verify distinct 503, 529, 520, invalid_conversation, and HTML Cloudflare 403 mappings in direct-client.
  const err503 = mapCragWorkerError(503, {
    code: 'upstream_unavailable',
    upstream_status: 503,
    error: 'upstream 503',
  })
  assert.equal(err503.code, 'gemini_upstream_unavailable')
  assert.equal(err503.status, 503)
  assert.equal(err503.upstreamStatus, 503)

  const err529 = mapCragWorkerError(529, {
    code: 'upstream_overloaded',
    upstream_status: 529,
    error: 'overloaded',
  })
  assert.equal(err529.code, 'gemini_upstream_unavailable')
  assert.equal(err529.status, 529)
  assert.equal(err529.upstreamStatus, 529)

  const err520 = mapCragWorkerError(502, {
    code: 'upstream_error',
    upstream_status: 520,
    error: 'Cloudflare 520 origin error',
  })
  assert.equal(err520.code, 'gemini_inference_failed')
  assert.equal(err520.status, 520)
  assert.equal(err520.upstreamStatus, 520)

  const errInvalidConv = mapCragWorkerError(400, {
    code: 'invalid_conversation',
    error: 'invalid conversation_id',
  })
  assert.equal(errInvalidConv.code, 'gemini_invalid_request')
  assert.equal(errInvalidConv.status, 400)

  const errCf403 = mapCragWorkerError(502, {
    code: 'upstream_http',
    upstream_status: 403,
    error: '<html><title>Just a moment... Cloudflare</title></html>',
  })
  assert.equal(errCf403.code, 'gemini_proxy_error')
  assert.equal(errCf403.upstreamStatus, 403)
  assert.equal(errCf403.proxyEdgeForbidden, true)

  const envs = [makeEnv('env-a'), makeEnv('env-b')]
  const slotPrefs = createGeminiSlotPrefs()
  const pool = new PoolScheduler()
  pool.unitCircuit.configure({ failureThreshold: 3, openMs: 30_000 })
  const stickyRouter = makeMemoryStickyRouter()
  const reportedFailures = []
  const baseRt = makeMockGeminiRuntime()
  const recordingRt = {
    ...baseRt,
    async switchNode(body) {
      reportedFailures.push(body.failure)
      return baseRt.switchNode(body)
    },
  }
  const routing = { gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, { failover: { unschedulable_on_502: true } }) }
  let mode = '503_on_a'
  const calls = []

  const scheduler = createGeminiScheduler({
    schedulerRuntime: recordingRt,
    slotPrefs,
    poolScheduler: pool,
    stickyRouter,
    sameAccountRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      calls.push(payload.id)
      if (payload.id === 'env-a' && mode === '503_on_a') {
        return sseResponse([JSON.stringify({ code: 'gemini_upstream_unavailable', message: '503 overloaded' })], {
          statusCode: 503,
          contentType: 'application/json',
        })
      }
      if (payload.id === 'env-a' && mode === '502_on_a') {
        return sseResponse([JSON.stringify({ code: 'gemini_inference_failed', message: '502 bad gateway' })], {
          statusCode: 502,
          contentType: 'application/json',
        })
      }
      if (payload.id === 'env-a' && mode === '520_on_a') {
        return sseResponse([JSON.stringify({ code: 'gemini_inference_failed', message: '520 origin error' })], {
          statusCode: 520,
          contentType: 'application/json',
        })
      }
      if (payload.id === 'env-a' && mode === 'empty_on_a') {
        return sseResponse([JSON.stringify({ code: 'empty_upstream_stream', message: 'empty stream' })], {
          statusCode: 502,
          contentType: 'application/json',
        })
      }
      if (payload.id === 'env-a' && mode === 'cf403_on_a') {
        return sseResponse([JSON.stringify({ message: '<html>Cloudflare 403</html>' })], {
          statusCode: 403,
          contentType: 'application/json',
        })
      }
      return okSse(`ok-${payload.id}`)
    },
    getRoutingConfig: () => routing,
  })

  // 1. Upstream 503 on env-a -> switches to env-b, reports overloaded529, no circuit trip, no unschedulable.
  const r503 = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test 503', stickyKey: 'k1:s503' })
  assert.equal(r503.account_id, 'env-b')
  assert.deepEqual(calls, ['env-a', 'env-b'])
  assert.equal(reportedFailures.at(-1)?.error_class, 'overloaded529')
  assert.equal(pool.unitCircuit.inspect('gemini:env-a').ok, true, '503 must NOT trip circuit breaker')
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null, '503 must NOT mark account unschedulable')

  // 2. Upstream 502 on env-a -> switches directly to env-b, NEVER marks unschedulable even with legacy config!
  mode = '502_on_a'
  calls.length = 0
  const r502 = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test 502', stickyKey: 'k1:s502' })
  assert.equal(r502.account_id, 'env-b')
  assert.deepEqual(calls, ['env-a', 'env-b'])
  assert.equal(reportedFailures.at(-1)?.error_class, 'server5xx')
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null, 'single 502 must NEVER mark account unschedulable')

  // 3. Upstream 520 on env-a -> switches directly to env-b with exact http_status 520, never unschedulable!
  mode = '520_on_a'
  calls.length = 0
  const r520 = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test 520', stickyKey: 'k1:s520' })
  assert.equal(r520.account_id, 'env-b')
  assert.deepEqual(calls, ['env-a', 'env-b'])
  assert.equal(reportedFailures.at(-1)?.http_status, 520)
  assert.equal(reportedFailures.at(-1)?.error_class, 'server5xx')
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)

  // 4. Empty upstream stream on env-a -> switches to env-b without incrementing unitCircuit.
  pool.unitCircuit.reset('gemini:env-a')
  mode = 'empty_on_a'
  calls.length = 0
  const rEmpty = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test empty', stickyKey: 'k1:sempty' })
  assert.equal(rEmpty.account_id, 'env-b')
  assert.equal(
    pool.unitCircuit.snapshot('gemini:env-a')?.failures || 0,
    0,
    'empty stream must NOT increment unitCircuit',
  )

  // 5. Cloudflare HTML 403 on env-a -> switches to env-b and reports transport (NOT permanent_ban).
  mode = 'cf403_on_a'
  calls.length = 0
  const rCf403 = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test cf403', stickyKey: 'k1:scf403' })
  assert.equal(rCf403.account_id, 'env-b')
  assert.equal(reportedFailures.at(-1)?.error_class, 'transport', 'HTML/Cloudflare 403 must NOT report permanent_ban')
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)
})

test('Req 2b: single-account transient 502/520 retries once with bounded backoff and public error never leaks Chinese ops copy', async () => {
  const envs = [makeEnv('env-only', { capabilities: ['streaming', 'multi_turn', 'generation_config'] })]
  let attempts = 0
  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    sameAccountRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () => {
      attempts += 1
      if (attempts === 1) {
        return sseResponse([JSON.stringify({ code: 'gemini_inference_failed', message: 'origin 520' })], {
          statusCode: 520,
          contentType: 'application/json',
        })
      }
      return okSse('recovered-same-account')
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  const okRes = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'retry once' })
  assert.equal(okRes.text, 'recovered-same-account')
  assert.equal(attempts, 2, 'single account must do 1 bounded transient retry on 520')

  // When all attempts fail with 502/520, public protocol error must match Anthropic format and NEVER leak Chinese ops wording.
  let failAttempts = 0
  const failScheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    sameAccountRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () => {
      failAttempts += 1
      return sseResponse([JSON.stringify({ code: 'gemini_inference_failed', message: 'origin 520 error' })], {
        statusCode: 520,
        contentType: 'application/json',
      })
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  const handle = createGeminiPublicHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    scheduler: failScheduler,
  })
  const errRes = await handle(
    {
      method: 'POST',
      url: '/v1/messages',
      body: { model: 'gemini-4-neon-high', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k1', group_type: 'gemini' },
      headers: {},
      once() {},
    },
    { setHeader() {}, once() {} },
  )
  assert.equal(failAttempts, 2)
  assert.equal(errRes.status, 520)
  assert.equal(errRes.body.type, 'error')
  assert.equal(errRes.body.error.type, 'api_error')
  assert.equal(errRes.body.error.code, 'upstream_error')
  assert.doesNotMatch(errRes.body.error.message, /上游推理失败|Google 身份验证|风控|宿主服务日志/)

  // OpenAI-chat & Gemini native protocols also format 502/520 cleanly without Chinese ops guidance.
  const chatErr = await handle(
    {
      method: 'POST',
      url: '/v1/chat/completions',
      body: { model: 'gemini-4-neon-high', messages: [{ role: 'user', content: 'hi' }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k1', group_type: 'gemini' },
      headers: {},
      once() {},
    },
    { setHeader() {}, once() {} },
  )
  assert.equal(chatErr.status, 520)
  assert.equal(chatErr.body.error.code, 'upstream_error')
  assert.doesNotMatch(JSON.stringify(chatErr.body), /上游推理失败|Google 身份验证|风控|宿主服务日志/)

  const nativeErr = await handle(
    {
      method: 'POST',
      url: '/v1beta/models/gemini-4-neon-high:generateContent',
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k1', group_type: 'gemini' },
      headers: {},
      once() {},
    },
    { setHeader() {}, once() {} },
  )
  assert.equal(nativeErr.status, 520)
  assert.equal(nativeErr.body.error.status, 'UNAVAILABLE')
  assert.doesNotMatch(JSON.stringify(nativeErr.body), /上游推理失败|Google 身份验证|风控|宿主服务日志/)
})

test('Req 3: All Gemini accounts unschedulable returns HTTP 429 High Load (gemini_pool_overloaded) and rejects transient upstream_502 marks', async () => {
  const envs = [makeEnv('env-a'), makeEnv('env-b')]
  const slotPrefs = createGeminiSlotPrefs()
  assert.equal(
    slotPrefs.markUnschedulable('env-a', 'upstream_502', '502 bad gateway').unschedulable,
    null,
    'transient upstream_502 must not persist into slot_prefs.unschedulable',
  )
  assert.equal(
    slotPrefs.markUnschedulable('env-a', 'account_disabled', 'deterministic account fault').unschedulable_reason,
    'account_disabled',
  )
  slotPrefs.patch('env-b', { schedulable: false })

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    slotPrefs,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      return {}
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  const handle = createGeminiPublicHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    scheduler,
  })

  const headers = {}
  const res = await handle(
    {
      method: 'POST',
      url: '/v1/chat/completions',
      body: { model: 'gemini-4-neon-high', messages: [{ role: 'user', content: 'hi' }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k1', group_type: 'gemini' },
      headers: {},
      once() {},
    },
    {
      setHeader(k, v) {
        headers[k.toLowerCase()] = v
      },
      once() {},
    },
  )
  assert.equal(res.status, 429)
  assert.equal(res.body.error.type, 'rate_limit_error')
  assert.equal(res.body.error.code, 'gemini_pool_overloaded')
  assert.match(res.body.error.message, /负载过高/)
  assert.ok(Number(headers['retry-after']) >= 1)
})

test('Req 3b (#2049): legacy persisted 502 marks auto-prune on read so healthy accounts stay schedulable', async () => {
  const envs = [makeEnv('env-a')]
  const clock = { t: Date.parse('2026-11-28T06:24:57.670Z') }
  const backingStore = {
    gemini_slot_prefs: {
      'env-a': {
        unschedulable: {
          reason: 'upstream_502',
          detail: 'LLM response received',
          at: new Date(clock.t).toISOString(),
          upstream_status: 502,
        },
      },
    },
  }
  const slotPrefs = createGeminiSlotPrefs({
    now: () => clock.t,
    settingsRepo: {
      get: (k, def) => (Object.hasOwn(backingStore, k) ? backingStore[k] : def),
      set: (k, v) => {
        backingStore[k] = v
      },
    },
  })

  // Reading a legacy persisted upstream_502 mark immediately prunes it without parking the account.
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)
  assert.equal(backingStore.gemini_slot_prefs['env-a'], undefined)
  assert.equal(
    slotPrefs.markUnschedulable('env-a', 'upstream_502', 'LLM response received', { upstream_status: 502 })
      .unschedulable,
    null,
  )

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    slotPrefs,
    sameAccountRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      return {}
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  const handle = createGeminiPublicHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    scheduler,
  })
  const after = await handle(
    {
      method: 'POST',
      url: '/v1/chat/completions',
      body: { model: 'gemini-4-neon-high', messages: [{ role: 'user', content: 'hi' }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k1', group_type: 'gemini' },
      headers: {},
      once() {},
    },
    { setHeader() {}, once() {} },
  )
  assert.notEqual(
    after.body?.error?.code,
    'gemini_pool_overloaded',
    'legacy 502 mark must auto-prune instead of parking the pool',
  )
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)
})

test('Req 4: Periodic account status checker updates unschedulable errors, replenishes recovered quotas, and projects fields in panel API', async () => {
  const nowMs = Date.parse('2026-11-26T12:00:00Z')
  const envs = [
    makeEnv('env-reauth', {
      account: { state: 'ok', checked_at: '2026-11-26T10:00:00Z', quotas: [], quota_groups: [] },
    }),
    makeEnv('env-recovered', {
      account: {
        state: 'ok',
        checked_at: '2026-11-26T10:00:00Z',
        quotas: [{ model: 'gemini-3-pro', remaining_fraction: 0.8, reset_at: null }],
        quota_groups: [],
      },
    }),
    makeEnv('env-fresh', {
      account: { state: 'ok', checked_at: '2026-11-26T11:58:00Z', quotas: [], quota_groups: [] },
    }),
  ]
  const slotPrefs = createGeminiSlotPrefs({ now: () => nowMs })
  slotPrefs.markUnschedulable('env-recovered', 'verification_required', 'need verify')
  const refreshedIds = []
  let syncedQuotaArgs = null

  const proxyPool = {
    snapshot: () => ({
      proxies: envs.map((e) => ({
        id: e.proxy_id,
        enabled: true,
        status: 'ok',
      })),
    }),
    getProxyByIdWithAuth: (id) => ({ id, url: 'socks5h://u:p@192.0.2.15:1080' }),
  }

  const report = await checkGeminiAccounts({
    now: () => nowMs,
    proxyPool,
    slotPrefs,
    getRoutingConfig: () => ({ gemini: { pool: { account_check_interval_secs: 300 } } }),
    geminiScheduler: {
      invalidateCatalogCache() {},
      syncAccountQuotaState(id, account) {
        syncedQuotaArgs = { id, account }
        return { clearedModels: 1, clearedGroups: 0 }
      },
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'refresh') {
        if (payload.periodic === true) refreshedIds.push(payload.id)
        if (payload.id === 'env-reauth') {
          return {
            ...envs[0],
            auth_state: 'reauth_required',
            account: {
              state: 'reauth_required',
              checked_at: '2026-11-26T12:00:00Z',
              error_code: 'gemini_oauth_required',
              error_message: 'OAuth token revoked (401)',
              http_status: 401,
              quotas: [],
              quota_groups: [],
              credits: [],
            },
          }
        }
        return {
          ...envs[1],
          auth_state: 'authorized',
          account: {
            state: 'ok',
            checked_at: '2026-11-26T12:00:00Z',
            quotas: [{ model: 'gemini-3-pro', remaining_fraction: 0.85, reset_at: null }],
            quota_groups: [],
            credits: [],
          },
        }
      }
      return {}
    },
  })

  assert.deepEqual(refreshedIds, ['env-reauth', 'env-recovered'], 'only stale environments should be checked')
  assert.equal(report.checked, 2)
  assert.equal(report.ok, 1)
  assert.equal(report.errors, 1)
  assert.equal(report.skipped, 1)
  assert.equal(slotPrefs.resolved('env-reauth').unschedulable?.reason, 'reauth_required')
  assert.equal(slotPrefs.resolved('env-reauth').unschedulable?.detail, 'OAuth token revoked (401)')
  assert.equal(slotPrefs.resolved('env-recovered').unschedulable, null, 'recovered eligibility clears unschedulable')
  assert.equal(syncedQuotaArgs?.id, 'env-recovered')

  // Verify panel GET projects error_code / error_message / http_status and unschedulable cleanly.
  let listRes = null
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => {
      listRes = { status, body }
      return true
    },
    readBody: async () => ({}),
    proxyPool: () => proxyPool,
    geminiSlotPrefs: slotPrefs,
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              ...envs[0],
              auth_state: 'reauth_required',
              account: {
                state: 'reauth_required',
                checked_at: '2026-11-26T12:00:00Z',
                error_code: 'gemini_oauth_required',
                error_message: 'OAuth token revoked (401)',
                http_status: 401,
                quotas: [],
                quota_groups: [],
                credits: [],
              },
            },
          ],
        }
      }
      return {}
    },
  })
  await panel({ method: 'GET', url: '/api/panel/gemini' }, { setHeader() {} }, '/api/panel/gemini')
  assert.equal(listRes?.status, 200)
  const projected = listRes.body.data.environments[0]
  assert.equal(projected.unschedulable_reason, 'reauth_required')
  assert.equal(projected.account.error_code, 'gemini_oauth_required')
  assert.equal(projected.account.error_message, 'OAuth token revoked (401)')
  assert.equal(projected.account.http_status, 401)
})

test('local bridge_disconnected 502 does not mark accounts unschedulable or cascade across entire pool (#1985)', async (t) => {
  const mapped = mapCragWorkerError(502, {
    code: 'bridge_disconnected',
    error: 'native bridge disconnected',
  })
  assert.equal(mapped.code, 'gemini_inference_failed')
  assert.equal(mapped.status, 502)
  assert.equal(mapped.workerCode, 'bridge_disconnected')
  assert.equal(mapped.bridgeDisconnected, true)

  // Genuine upstream 502 is NOT flagged as bridgeDisconnected.
  const real502 = mapCragWorkerError(502, {
    code: 'upstream_error',
    upstream_status: 502,
    error: '502 bad gateway',
  })
  assert.equal(real502.bridgeDisconnected, undefined)

  const envs = [makeEnv('env-bridge-a'), makeEnv('env-bridge-b'), makeEnv('env-bridge-c')]
  const slotPrefs = createGeminiSlotPrefs()
  const pool = new PoolScheduler()
  pool.unitCircuit.configure({ failureThreshold: 1, openMs: 30_000 })
  for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  t.after(() => {
    for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  })
  const stickyRouter = makeMemoryStickyRouter()
  const routing = { gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, { failover: { unschedulable_on_502: true } }) }
  const calls = []

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    slotPrefs,
    poolScheduler: pool,
    stickyRouter,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      calls.push(payload.id)
      return sseResponse([JSON.stringify({ code: 'bridge_disconnected', error: 'native bridge disconnected' })], {
        statusCode: 502,
        contentType: 'application/json',
      })
    },
    getRoutingConfig: () => routing,
  })

  await assert.rejects(
    () =>
      scheduler.complete({ model: 'gemini-4-neon-high', text: 'trigger bridge disconnect', stickyKey: 'k1:bridge' }),
    (err) => err?.code === 'gemini_inference_failed',
  )

  // At most 2 attempts (initial + 1 failover), never cascading to env-bridge-c.
  assert.deepEqual(calls, ['env-bridge-a', 'env-bridge-b'])
  // Zero accounts marked unschedulable and zero circuits tripped.
  for (const env of envs) {
    assert.equal(slotPrefs.resolved(env.id).unschedulable, null, `${env.id} must stay schedulable`)
    assert.equal(pool.unitCircuit.inspect(`gemini:${env.id}`).ok, true, `${env.id} circuit must stay closed`)
  }
})

test('account-level 403s (ToS disabled / suspended / location / auth_failed / proxy 403 / nested 5-mode JSON) auto-failover across 3-account pool until healthy account succeeds', async () => {
  // 1. Nested 5-mode Gemini / Anthropic / OpenAI 403 & 409 error payload parsing in mapCragWorkerError
  const nestedGeminiTos = mapCragWorkerError(403, {
    error: {
      code: 403,
      message:
        'This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.',
      status: 'PERMISSION_DENIED',
      details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'TOS_VIOLATION' }],
    },
  })
  assert.equal(nestedGeminiTos.code, 'gemini_account_ineligible')
  assert.equal(nestedGeminiTos.status, 403)
  assert.equal(nestedGeminiTos.upstreamReason, 'TOS_VIOLATION')
  assert.match(nestedGeminiTos.message, /Terms of Service/i)

  const cragMisclassifiedTos = mapCragWorkerError(403, {
    error: {
      code: 'gemini_account_verification_required',
      message:
        'This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.',
      upstream_status: 403,
      validation_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
    },
  })
  assert.equal(cragMisclassifiedTos.code, 'gemini_account_ineligible')
  assert.equal(cragMisclassifiedTos.status, 403)
  assert.equal(cragMisclassifiedTos.upstreamReason, 'TOS_VIOLATION')
  assert.equal(cragMisclassifiedTos.validationUrl, 'https://forms.gle/hGzM9MEUv2azZsrb9')

  const nestedAnthropicSuspended = mapCragWorkerError(403, {
    type: 'error',
    error: {
      type: 'permission_error',
      code: 'ACCOUNT_SUSPENDED',
      message: 'Account has been suspended',
    },
  })
  assert.equal(nestedAnthropicSuspended.code, 'gemini_account_suspended')
  assert.equal(nestedAnthropicSuspended.status, 403)

  const nestedGeminiCancelled409 = mapCragWorkerError(409, {
    error: {
      code: 409,
      message: 'native turn cancelled',
      status: 'ABORTED',
      details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'cancelled' }],
    },
  })
  assert.equal(nestedGeminiCancelled409.code, 'gemini_inference_cancelled')
  assert.equal(nestedGeminiCancelled409.status, 499)
  assert.equal(nestedGeminiCancelled409.message, 'native turn cancelled')

  const nestedGeminiNonSession409 = mapCragWorkerError(409, {
    error: {
      code: 409,
      message: 'specified env_id does not match account_id strict binding',
      status: 'ABORTED',
      details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'account_env_mismatch' }],
    },
  })
  assert.equal(nestedGeminiNonSession409.code, 'gemini_inference_failed')
  assert.equal(nestedGeminiNonSession409.status, 409)
  assert.match(nestedGeminiNonSession409.message, /env_id/)

  // 2. 3-account pool failover (s1 fails -> switches to s0 -> switches to s2)
  const envs = [makeEnv('env-s1'), makeEnv('env-s0'), makeEnv('env-s2')]
  const reportedSwitches = []
  const switchExcludes = []
  const baseRt = makeMockGeminiRuntime()
  const recordingRt = {
    ...baseRt,
    async switchNode(body) {
      reportedSwitches.push(body.failure)
      switchExcludes.push([...(body.next_attempt?.excludeNodes || [])])
      return baseRt.switchNode(body)
    },
  }

  let scenario = 'tos_on_s1'
  const attemptsSeen = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: recordingRt,
    stickyRouter: makeMemoryStickyRouter(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      attemptsSeen.push(payload.id)
      if (scenario === 'tos_on_s1' && payload.id === 'env-s1') {
        return sseResponse(
          [
            JSON.stringify({
              error: {
                code: 403,
                message: 'This service has been disabled in this account for violation of Terms of Service.',
                status: 'PERMISSION_DENIED',
                details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'TOS_VIOLATION' }],
              },
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (scenario === 'suspended_on_s1' && payload.id === 'env-s1') {
        return sseResponse([JSON.stringify({ code: 'gemini_account_suspended', message: 'Account suspended (403)' })], {
          statusCode: 403,
          contentType: 'application/json',
        })
      }
      if (scenario === 'location_on_s1_and_s0' && (payload.id === 'env-s1' || payload.id === 'env-s0')) {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_location_unsupported',
              upstream_reason: 'UNSUPPORTED_REGION',
              message: 'Location not supported',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (scenario === 'verify_on_s1' && payload.id === 'env-s1') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_verification_required',
              upstream_reason: 'VALIDATION_REQUIRED',
              message: 'Browser verification required',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (scenario === 'sub_required_on_s1' && payload.id === 'env-s1') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_ineligible',
              upstream_reason: 'SUBSCRIPTION_REQUIRED',
              message: 'Subscription required for this tier',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (scenario === 'auth_failed_on_s1' && payload.id === 'env-s1') {
        return sseResponse([JSON.stringify({ code: 'gemini_auth_failed', message: 'Auth rejected (403)' })], {
          statusCode: 403,
          contentType: 'application/json',
        })
      }
      if (scenario === 'proxy_403_on_s1' && payload.id === 'env-s1') {
        return sseResponse([JSON.stringify({ message: '<html>Cloudflare proxy 403</html>' })], {
          statusCode: 403,
          contentType: 'application/json',
        })
      }
      if (scenario === 'all_403') {
        return sseResponse(
          [
            JSON.stringify({
              error: {
                code: 403,
                message: 'This service has been disabled in this account for violation of Terms of Service.',
                status: 'PERMISSION_DENIED',
                details: [{ reason: 'TOS_VIOLATION' }],
              },
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      return okSse(`healthy-${payload.id}`)
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  // Case A: s1 returns nested Google 403 PERMISSION_DENIED / TOS_VIOLATION -> switches to s0 (200)
  const resTos = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:tos' })
  assert.equal(resTos.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'permanent_ban')
  assert.ok(switchExcludes.at(-1)?.includes('gemini_env:env-s1'))

  // Case B: s1 returns gemini_account_suspended -> switches to s0 (200)
  scenario = 'suspended_on_s1'
  attemptsSeen.length = 0
  const resSusp = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:susp' })
  assert.equal(resSusp.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'permanent_ban')

  // Case C: s1 and s0 both return 403 gemini_location_unsupported -> switches across both to s2 (200),
  // reports recoverable auth_error (NEVER permanent_ban).
  scenario = 'location_on_s1_and_s0'
  attemptsSeen.length = 0
  const resLoc = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:loc' })
  assert.equal(resLoc.account_id, 'env-s2')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0', 'env-s2'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'auth_error')
  assert.deepEqual(switchExcludes.at(-1)?.sort(), ['gemini_env:env-s0', 'gemini_env:env-s1'])

  // Case C2: s1 returns 403 gemini_account_verification_required -> auth_error (NEVER permanent_ban)
  scenario = 'verify_on_s1'
  attemptsSeen.length = 0
  const resVerify = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:verify' })
  assert.equal(resVerify.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'auth_error')

  // Case C3: s1 returns 403 gemini_account_ineligible (SUBSCRIPTION_REQUIRED) -> auth_error (NEVER permanent_ban)
  scenario = 'sub_required_on_s1'
  attemptsSeen.length = 0
  const resSubReq = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:subreq' })
  assert.equal(resSubReq.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'auth_error')

  // Case D: s1 returns gemini_auth_failed -> reports auth_error, switches to s0 (200)
  scenario = 'auth_failed_on_s1'
  attemptsSeen.length = 0
  const resAuth = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:auth' })
  assert.equal(resAuth.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'auth_error')

  // Case E: s1 returns proxy/Cloudflare 403 -> reports transport, switches to s0 (200)
  scenario = 'proxy_403_on_s1'
  attemptsSeen.length = 0
  const resProxy = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:proxy' })
  assert.equal(resProxy.account_id, 'env-s0')
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0'])
  assert.equal(reportedSwitches.at(-1)?.error_class, 'transport')

  // Case F: all 3 accounts fail with 403 -> tries all 3 accounts, only throws 403 when pool exhausted
  scenario = 'all_403'
  attemptsSeen.length = 0
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:all403' }),
    (err) => err?.status === 403 && err?.code === 'gemini_account_ineligible' && err?.attemptCount === 3,
  )
  assert.deepEqual(attemptsSeen, ['env-s1', 'env-s0', 'env-s2'])
})

test('Step 2 guard: closed §4 error dictionary, generic 400/413/422 zero-circuit/zero-failover, retryable/failoverable flags, protocolCapabilities passthrough, and single cache_read releaseLease metering', async (t) => {
  // 1. Direct error field extraction & mapping parity
  const extracted = extractCragErrorFields({
    error: {
      code: 'acp_builtin_tool_denied',
      message: 'builtin bash denied',
      details: { retryable: true, failoverable: false },
    },
  })
  assert.equal(extracted.code, 'acp_builtin_tool_denied')
  assert.equal(extracted.retryable, true)
  assert.equal(extracted.failoverable, false)

  for (const valCode of [
    'unsupported_field',
    'invalid_messages',
    'invalid_media',
    'unsupported_media_type',
    'prompt_part_too_long',
    'invalid_system_prompt',
    'invalid_rules_config',
  ]) {
    const m = mapCragWorkerError(400, { code: valCode, message: `bad ${valCode}` })
    assert.equal(m.status, 400, valCode)
    assert.equal(m.code, 'gemini_invalid_request', valCode)
    assert.equal(m.retryable, false, valCode)
    assert.equal(m.failoverable, false, valCode)
  }

  // `prompt_part_too_long` keeps its byte bounds as `details` (nested protocol envelope), but only for that code
  // and only for a safe-integer pair; a nested `error.limit/actual` must not leak onto other validation codes.
  const bounded = mapCragWorkerError(400, {
    error: { code: 'prompt_part_too_long', message: 'too long', limit: 190000, actual: 196215 },
  })
  assert.deepEqual(bounded.details, { reason: 'prompt_part_too_long', limit: 190000, actual: 196215 })
  assert.equal(bounded.workerCode, 'prompt_part_too_long')
  for (const [code, extra] of [
    ['invalid_messages', { limit: 190000, actual: 196215 }],
    ['prompt_part_too_long', { limit: 190000 }],
    ['prompt_part_too_long', { limit: 190000, actual: Number.MAX_SAFE_INTEGER + 2 }],
  ]) {
    const m = mapCragWorkerError(400, { code, message: 'bad', ...extra })
    assert.equal(m.details, undefined, `${code} ${JSON.stringify(extra)}`)
  }

  // Generic unmapped 400 / 413 / 422 must map to gemini_invalid_request, NEVER gemini_inference_failed
  const unk400 = mapCragWorkerError(400, { code: 'future_unmapped_400', message: 'unknown 400' })
  assert.equal(unk400.code, 'gemini_invalid_request')
  assert.equal(unk400.status, 400)
  assert.equal(unk400.failoverable, false)

  const unk413 = mapCragWorkerError(413, { code: 'request_size', message: 'payload too large' })
  assert.equal(unk413.code, 'gemini_invalid_request')
  assert.equal(unk413.status, 413)
  assert.equal(unk413.failoverable, false)

  const unk422 = mapCragWorkerError(422, { code: 'future_unmapped_422', message: 'unprocessable' })
  assert.equal(unk422.code, 'gemini_invalid_request')
  assert.equal(unk422.status, 400)
  assert.equal(unk422.failoverable, false)

  const modelsUninit = mapCragWorkerError(502, { code: 'acp_models_uninitialized', message: 'availableModels empty' })
  assert.equal(modelsUninit.status, 502)
  assert.equal(modelsUninit.code, 'gemini_inference_invalid_output')
  assert.equal(modelsUninit.failoverable, true)

  const builtinDenied = mapCragWorkerError(502, { code: 'acp_builtin_tool_denied', message: 'denied' })
  assert.equal(builtinDenied.status, 502)
  assert.equal(builtinDenied.code, 'gemini_inference_invalid_output')
  assert.equal(builtinDenied.failoverable, false)

  // Literal 403 account codes without HTTP/upstream_status 403 still map to 403 (not 502)
  for (const acc403Code of [
    'gemini_account_ineligible',
    'gemini_account_verification_required',
    'gemini_client_unsupported',
    'gemini_location_unsupported',
  ]) {
    const m403 = mapCragWorkerError(null, { code: acc403Code, message: acc403Code })
    assert.equal(m403.status, 403, acc403Code)
    assert.equal(m403.code, acc403Code, acc403Code)
  }

  // Google upstream 429 QUOTA_EXHAUSTED / INSUFFICIENT_G1_CREDITS_BALANCE always sets retryable=false, failoverable=false
  for (const hardReason of ['QUOTA_EXHAUSTED', 'INSUFFICIENT_G1_CREDITS_BALANCE']) {
    const m429 = mapCragWorkerError(429, {
      code: 'gemini_quota_exhausted',
      upstream_reason: hardReason,
      message: 'exhausted',
    })
    assert.equal(m429.status, 429, hardReason)
    assert.equal(m429.code, 'gemini_quota_exhausted', hardReason)
    assert.equal(m429.retryable, false, hardReason)
    assert.equal(m429.failoverable, false, hardReason)
  }

  // 2. normalizeTargetCapabilities preserves extended protocol_capabilities while validating internal_wire_protocols
  const normCaps = normalizeTargetCapabilities(['provider_result_v2'], {
    internal_wire_protocols: ['anthropic', 'gemini', 'bogus_proto'],
    provider_result_v2: true,
    per_session_mcp: true,
    acp_admission_v1: true,
    error_contract_v2: true,
    acp_process_per_session_v1: true,
  })
  assert.deepEqual(normCaps.protocolCapabilities, {
    acp_admission_v1: true,
    error_contract_v2: true,
    acp_process_per_session_v1: true,
    internal_wire_protocols: ['anthropic', 'gemini'],
    provider_result_v2: true,
    per_session_mcp: true,
  })

  // 3. Scheduler end-to-end: HTTP & SSE 400/422 zero-circuit/zero-failover, acp_models_uninitialized failover,
  //    acp_builtin_tool_denied non-failover, 429 retryable:false direct failover, and releaseLease single cache_read count
  const envs = [makeEnv('env-g1'), makeEnv('env-g2')]
  const pool = new PoolScheduler()
  pool.unitCircuit.configure({ failureThreshold: 1, openMs: 30_000 })
  for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  t.after(() => {
    for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  })

  const releasedPayloads = []
  const baseRt = makeMockGeminiRuntime()
  const runtime = {
    ...baseRt,
    async releaseLease(leaseId, payload) {
      releasedPayloads.push(payload)
      return baseRt.releaseLease(leaseId, payload)
    },
  }

  let mode = 'http_unmapped_400'
  const seenAccounts = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    poolScheduler: pool,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      seenAccounts.push(payload.id)
      if (mode === 'http_unmapped_400') {
        return sseResponse([JSON.stringify({ code: 'future_unmapped_400', message: 'bad field' })], {
          statusCode: 400,
          contentType: 'application/json',
        })
      }
      if (mode === 'sse_unmapped_422') {
        return sseResponse([
          `event: error\ndata: ${JSON.stringify({ status: 422, error: { code: 'future_unmapped_422', message: 'bad sse turn' } })}\n\n`,
        ])
      }
      if (mode === 'models_uninit_first' && payload.id === 'env-g1') {
        return sseResponse([JSON.stringify({ code: 'acp_models_uninitialized', message: 'models empty' })], {
          statusCode: 502,
          contentType: 'application/json',
        })
      }
      if (mode === 'builtin_denied') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'acp_builtin_tool_denied',
              message: 'denied',
              retryable: true,
              failoverable: false,
            }),
          ],
          { statusCode: 502, contentType: 'application/json' },
        )
      }
      if (mode === 'hard_429_first' && payload.id === 'env-g1') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_quota_exhausted',
              upstream_reason: 'QUOTA_EXHAUSTED',
              retryable: false,
              failoverable: true,
              message: 'quota exhausted',
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      return sseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: `ok-${payload.id}` }] }, finishReason: 'STOP' }],
        })}\n\n`,
        `event: kin_provider_result\ndata: ${JSON.stringify({
          conversation_id: 'cs_0123456789abcdef01234567',
          visible_output: true,
          provider_complete: true,
          finish_reason: 'STOP',
          usage: {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_input_tokens: 1000,
            cache_creation_input_tokens: 20,
            thinking_tokens: 10,
          },
        })}\n\n`,
      ])
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  // (a) Unmapped HTTP 400 -> gemini_invalid_request, 0 failovers, 0 circuit failures
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:u400' }),
    (err) => err?.code === 'gemini_invalid_request' && err?.status === 400,
  )
  assert.deepEqual(seenAccounts, ['env-g1'])
  assert.equal(pool.unitCircuit.inspect('gemini:env-g1').ok, true)

  // (b) Unmapped mid-stream SSE 422 -> gemini_invalid_request, 0 failovers, 0 circuit failures
  mode = 'sse_unmapped_422'
  seenAccounts.length = 0
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:u422' }),
    (err) => err?.code === 'gemini_invalid_request' && err?.status === 400,
  )
  assert.deepEqual(seenAccounts, ['env-g1'])
  assert.equal(pool.unitCircuit.inspect('gemini:env-g1').ok, true)

  // (c) acp_models_uninitialized -> fails over from env-g1 to env-g2; releaseLease counts cache_read ONCE (100+50+1000+20+10 = 1180, NOT 2180!)
  mode = 'models_uninit_first'
  seenAccounts.length = 0
  releasedPayloads.length = 0
  const okAfterUninit = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:uninit' })
  assert.equal(okAfterUninit.account_id, 'env-g2')
  assert.deepEqual(seenAccounts, ['env-g1', 'env-g2'])
  const okRelease = releasedPayloads.find((p) => p.outcome === 'ok')
  assert.equal(okRelease?.tokens_used, 1180, 'cache_read_input_tokens must be counted once in tokens_used')

  // (d) acp_builtin_tool_denied (failoverable: false) -> stops on env-g1 without failover or circuit trip
  mode = 'builtin_denied'
  seenAccounts.length = 0
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:denied' }),
    (err) => err?.code === 'gemini_inference_invalid_output' && err?.status === 502,
  )
  assert.deepEqual(seenAccounts, ['env-g1'])
  assert.equal(pool.unitCircuit.inspect('gemini:env-g1').ok, true)

  // (e) 429 QUOTA_EXHAUSTED (even if worker hints failoverable: true) -> stops immediately on env-g1 without switching to env-g2
  mode = 'hard_429_first'
  seenAccounts.length = 0
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi', stickyKey: 'k:hard429' }),
    (err) => err?.code === 'gemini_quota_exhausted' && err?.attemptCount === 1,
  )
  assert.deepEqual(
    seenAccounts,
    ['env-g1'],
    'Google upstream 429 must stop on attempt 1 without failing over to env-g2',
  )
})

test('environmentView collapses Google models + emits model_efforts, and panel test-chat fails closed without loopback while resolving effort via loopback', async (t) => {
  const settings = new Map()
  setGeminiModelPolicyTestHooks({
    settings: { get: (k, fb) => settings.get(k) ?? fb, set: (k, v) => settings.set(k, v) },
  })
  t.after(() => setGeminiModelPolicyTestHooks(null))
  saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })

  // Direct host test-chat bypass removed (#3141): environmentView via panel GET /environments still works,
  // while POST /test-chat without loopback must fail closed with 503 gemini_loopback_unavailable.
  const hostCalls = []
  const envObj = {
    id: 'env-tc-1',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: [
      'gemini-4-neon-medium',
      'gemini-4-neon-high',
      'gemini-3.8-flash',
      'gemini-3.1-flash-image',
      'claude-sonnet-4-6-high',
    ],
    call_models: ['gemini-4-neon-medium', 'gemini-4-neon-high', 'gemini-3.8-flash'],
    capabilities: [...FULL_GEMINI_CAPABILITIES],
  }
  const proxyPool = () => ({
    snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok', owner_user_id: null }] }),
    getProxyByIdWithAuth: () => ({ id: 'px-1', enabled: true, status: 'ok', url: 'socks5h://192.0.2.10:1080' }),
  })
  const noLoopbackPanel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool,
    callHost: async (op, payload) => {
      hostCalls.push([op, payload])
      if (op === 'list') return { payload_state: 'installed', environments: [envObj] }
      if (op === 'get') return envObj
      throw new Error(`unexpected op ${op}`)
    },
  })
  const listRes = await noLoopbackPanel(
    {
      method: 'GET',
      url: '/api/panel/gemini',
      headers: { origin: 'http://127.0.0.1', host: '127.0.0.1' },
    },
    { setHeader() {} },
    '/api/panel/gemini',
  )
  assert.equal(listRes.status, 200)
  const view = listRes.body.data.environments[0]
  assert.deepEqual(view.models, [
    'gemini-4-neon',
    'gemini-3.8-flash',
    'gemini-3.1-flash-image',
    'anti-claude-sonnet-4-6',
  ])
  assert.deepEqual(view.call_models, ['gemini-4-neon', 'gemini-3.8-flash'])
  assert.deepEqual(view.model_efforts, {
    'gemini-4-neon': { supported_efforts: ['medium', 'high'], default_effort: 'medium' },
    'gemini-3.8-flash': { supported_efforts: ['low', 'medium', 'high'], default_effort: 'medium' },
    'gemini-3.1-flash-image': { supported_efforts: [], default_effort: 'off' },
    'anti-claude-sonnet-4-6': { supported_efforts: ['high'], default_effort: 'high' },
  })
  const noLoopbackRes = await noLoopbackPanel(
    {
      method: 'POST',
      url: '/api/panel/gemini/environments/env-tc-1/test-chat',
      headers: { origin: 'http://127.0.0.1', host: '127.0.0.1' },
      body: { model: 'gemini-4-neon', prompt: 'hello', effort: 'high' },
    },
    { setHeader() {} },
    '/api/panel/gemini/environments/env-tc-1/test-chat',
  )
  assert.equal(noLoopbackRes.status, 503)
  assert.equal(noLoopbackRes.body.error.code, 'gemini_loopback_unavailable')
  assert.equal(
    hostCalls.some(([op]) => op === 'test-chat'),
    false,
  )

  // Loopback test-chat sends `/v1beta/models/<publicId>:streamGenerateContent?alt=sse` with `thinkingConfig`.
  const loopbackCaptured = []
  const directDispatched = []
  const { Readable } = await import('node:stream')
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [envObj] }
      if (op === 'get') return envObj
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      throw new Error('should use directClient')
    },
    directClient: {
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
      async openDirectStream(_target, opts) {
        directDispatched.push({ model: opts.model, body: opts.bodyObj })
        const res = Readable.from([
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'loop-ok' }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 5, candidatesTokenCount: 2, totalTokenCount: 7 },
          })}\n\n`,
          `event: kin_provider_result\ndata: ${JSON.stringify({
            visible_output: true,
            provider_complete: true,
            finish_reason: 'STOP',
            usage: { input_tokens: 5, output_tokens: 2 },
          })}\n\n`,
        ])
        res.statusCode = 200
        res.headers = { 'content-type': 'text/event-stream' }
        return { ok: true, res }
      },
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const publicHandler = createGeminiPublicHandler({
    json: (res, status, payload) => {
      const raw = JSON.stringify(payload)
      res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(raw) })
      res.end(raw)
    },
    readBody: async (req) => {
      const chunks = []
      for await (const c of req) chunks.push(c)
      return JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
    },
    scheduler,
  })
  const server = http.createServer(async (req, res) => {
    const chunks = []
    for await (const c of req) chunks.push(c)
    const rawBody = Buffer.concat(chunks).toString('utf8')
    req.body = rawBody ? JSON.parse(rawBody) : {}
    loopbackCaptured.push({ url: req.url, body: req.body })
    req.apiKeyKind = 'master'
    await publicHandler(req, res)
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  t.after(() => new Promise((resolve) => server.close(resolve)))
  const baseUrl = `http://127.0.0.1:${server.address().port}`

  const loopbackPanel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool,
    geminiScheduler: scheduler,
    callHost: async (op) => {
      if (op === 'get') return envObj
      throw new Error(`unexpected op ${op}`)
    },
    testChatLoopback: { baseUrl, apiKey: 'test-master' },
  })
  const pollDone = async (rid) => {
    for (let i = 0; i < 40; i += 1) {
      const r = await loopbackPanel(
        {
          method: 'GET',
          url: `/api/panel/gemini/environments/env-tc-1/test-chat/${rid}`,
          headers: { origin: 'http://127.0.0.1', host: '127.0.0.1' },
        },
        { setHeader() {} },
        `/api/panel/gemini/environments/env-tc-1/test-chat/${rid}`,
      )
      if (r.body.data.state !== 'running') return r.body.data
      await new Promise((res) => setTimeout(res, 20))
    }
    throw new Error('loopback test-chat timed out')
  }

  const started = await loopbackPanel(
    {
      method: 'POST',
      url: '/api/panel/gemini/environments/env-tc-1/test-chat',
      headers: { origin: 'http://127.0.0.1', host: '127.0.0.1' },
      body: { model: 'gemini-4-neon', prompt: 'hi', reasoning_effort: 'high' },
    },
    { setHeader() {} },
    '/api/panel/gemini/environments/env-tc-1/test-chat',
  )
  assert.equal(started.status, 200)
  const done = await pollDone(started.body.data.run_id)
  assert.equal(done.state, 'completed')
  assert.equal(loopbackCaptured[0].url, '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse')
  assert.equal(loopbackCaptured[0].body.generationConfig.thinkingConfig.thinkingLevel, 'high')
  assert.ok(
    typeof loopbackCaptured[0].body.systemInstruction?.parts?.[0]?.text === 'string' &&
      loopbackCaptured[0].body.systemInstruction.parts[0].text.length > 0,
  )
  assert.ok(
    Array.isArray(loopbackCaptured[0].body.tools?.[0]?.functionDeclarations) &&
      loopbackCaptured[0].body.tools[0].functionDeclarations.length > 0,
  )
  assert.equal(loopbackCaptured[0].body.toolConfig?.functionCallingConfig?.mode, 'AUTO')
  assert.equal(directDispatched[0].model, 'gemini-4-neon-high')
  const dispatchedSystemText =
    directDispatched[0].body.systemInstruction?.parts?.[0]?.text ||
    (Array.isArray(directDispatched[0].body.contents?.[0]?.parts)
      ? directDispatched[0].body.contents[0].parts.map((p) => (typeof p?.text === 'string' ? p.text : '')).join('\n')
      : '')
  assert.ok(
    typeof dispatchedSystemText === 'string' && dispatchedSystemText.includes('You are a helpful AI assistant'),
    'loopback test-chat must carry system prompt via systemInstruction or default contents placement',
  )
  assert.ok(
    Array.isArray(directDispatched[0].body.tools?.[0]?.functionDeclarations) &&
      directDispatched[0].body.tools[0].functionDeclarations.length > 0,
  )

  const loopbackBad = await loopbackPanel(
    {
      method: 'POST',
      url: '/api/panel/gemini/environments/env-tc-1/test-chat',
      headers: { origin: 'http://127.0.0.1', host: '127.0.0.1' },
      body: { model: 'no-such-model', prompt: 'hello' },
    },
    { setHeader() {} },
    '/api/panel/gemini/environments/env-tc-1/test-chat',
  )
  assert.equal(loopbackBad.status, 409)
  assert.equal(loopbackBad.body.error.code, 'gemini_model_unavailable')
})

test('Phase B SSOT: classifyGeminiFailure, FailureDecision contract, 403 attribution, OAuth 401, worker-before-503, and helper parity', () => {
  const now = 1_700_000_000_000

  // 1. Committed stream stops immediately with zero circuit trip while preserving root schedulerErrorClass
  const committed = classifyGeminiFailure(
    { code: 'gemini_upstream_unavailable', status: 503, message: 'mid-stream 503' },
    { attemptUpstreamStatus: 503, committed: true, now },
  )
  assert.equal(committed.scope, 'stream')
  assert.equal(committed.action, 'stop')
  assert.equal(committed.reason, 'downstream_committed_or_incomplete')
  assert.equal(committed.circuit, false)
  assert.equal(committed.retrySameAccount, false)
  assert.equal(committed.schedulerErrorClass, 'overloaded529')
  assert.equal(committed.decision.scope, 'stream')
  assert.equal(committed.decision.action, 'return')

  // 2. License / subscription sync failures stop without circuit trip
  for (const licCode of ['license_invalid', 'license_required', 'gemini_subscription_sync_pending']) {
    const f = { code: licCode, status: licCode === 'gemini_subscription_sync_pending' ? 503 : 403 }
    const p = classifyGeminiFailure(f, { attemptUpstreamStatus: f.status, now })
    assert.equal(p.action, 'stop', licCode)
    assert.equal(p.circuit, false, licCode)
    assert.equal(p.retrySameAccount, false, licCode)
    assert.equal(shouldTripGeminiCircuit(f, p), false, licCode)
    assert.notEqual(buildGeminiFailureReport(f, f.status, p).error_class, 'permanent_ban', licCode)
  }
  assert.equal(shouldInvalidateGeminiCatalog('license_invalid'), true)
  assert.equal(shouldInvalidateGeminiCatalog('gemini_oauth_required'), true)
  assert.equal(shouldInvalidateGeminiCatalog('gemini_quota_exhausted'), false)

  // 3. Content policy refusal (429 content_rejected) -> origin: client, rememberRefusal: true, refusal
  const refusalFail = {
    code: 'gemini_content_rejected',
    status: 429,
    upstreamStatus: 429,
    contentRejected: true,
    message: 'blocked by content policy',
  }
  const refusal = classifyGeminiFailure(refusalFail, { attemptUpstreamStatus: 429, now })
  assert.equal(refusal.decision.origin, 'client')
  assert.equal(refusal.scope, 'request')
  assert.equal(refusal.action, 'stop')
  assert.equal(refusal.reason, 'content_policy_refusal')
  assert.equal(refusal.rememberRefusal, true)
  assert.equal(refusal.circuit, false)
  assert.equal(refusal.schedulerErrorClass, 'refusal')
  assert.equal(buildGeminiFailureReport(refusalFail, 429, refusal).error_class, 'refusal')
  assert.equal(resolveGeminiErrorScope('gemini_content_rejected', refusal, { failure: refusalFail }), 'request')

  // 4. Local tool contract failures: undeclared_tool_call allows account switch, forbids same-account retry & circuit
  const undeclaredFail = {
    code: 'gemini_inference_invalid_output',
    status: 502,
    localError: true,
    upstreamReason: 'undeclared_tool_call',
    message: 'undeclared',
  }
  const undeclared = classifyGeminiFailure(undeclaredFail, { attemptUpstreamStatus: 200, now })
  assert.equal(undeclared.scope, 'request')
  assert.equal(undeclared.action, 'continue')
  assert.equal(undeclared.retrySameAccount, false)
  assert.equal(undeclared.circuit, false)
  assert.equal(undeclared.schedulerErrorClass, 'request_protocol')
  assert.equal(isTransientSameAccountRetryable(undeclared, undeclaredFail.code, 200), false)
  assert.equal(shouldTripGeminiCircuit(undeclaredFail, undeclared), false)

  // 5. Local worker busy / unavailable / bridge disconnect MUST precede generic 503/529
  const busyFail = { code: 'gemini_operation_busy', status: 503, message: 'slot busy' }
  const busy = classifyGeminiFailure(busyFail, { attemptUpstreamStatus: 503, now })
  assert.equal(busy.scope, 'worker')
  assert.equal(busy.reason, 'slot_busy')
  assert.equal(busy.decision.origin, 'local')
  assert.equal(busy.decision.scope, 'worker')
  assert.equal(busy.circuit, false)
  assert.equal(busy.schedulerErrorClass, 'server5xx')
  assert.equal(isTransientSameAccountRetryable(busy, busyFail.code, 503), false)
  assert.notEqual(buildGeminiFailureReport(busyFail, 503, busy).error_class, 'overloaded529')

  for (const workerErr of [
    { code: 'gemini_native_worker_unavailable', status: 503, expectedClass: 'server5xx' },
    { code: 'gemini_native_bridge_timeout', status: 503, expectedClass: 'timeout' },
    { code: 'gemini_inference_start_failed', status: 503, expectedClass: 'server5xx' },
  ]) {
    const p = classifyGeminiFailure(workerErr, { attemptUpstreamStatus: 503, now })
    assert.equal(p.scope, 'worker', workerErr.code)
    assert.equal(p.action, 'continue', workerErr.code)
    assert.equal(p.circuit, false, workerErr.code)
    assert.equal(p.schedulerErrorClass, workerErr.expectedClass, workerErr.code)
    assert.equal(isTransientSameAccountRetryable(p, workerErr.code, 503), false, workerErr.code)
  }

  const bridgeFail = {
    code: 'gemini_inference_failed',
    status: 502,
    bridgeDisconnected: true,
    message: 'native bridge disconnected',
  }
  const bridge = classifyGeminiFailure(bridgeFail, { attemptUpstreamStatus: 502, now })
  assert.equal(bridge.scope, 'worker')
  assert.equal(bridge.circuit, false)
  assert.equal(shouldTripGeminiCircuit(bridgeFail, bridge, { attemptUpstreamStatus: 502 }), false)

  // 6. Upstream 503 / 529 overload
  const overload = classifyGeminiFailure(
    { code: 'gemini_upstream_unavailable', status: 503, message: 'overloaded' },
    { attemptUpstreamStatus: 503, now },
  )
  assert.equal(overload.scope, 'provider')
  assert.equal(overload.action, 'continue')
  assert.equal(overload.reason, 'provider_overloaded')
  assert.equal(overload.circuit, false)
  assert.equal(overload.retrySameAccount, true)
  assert.equal(overload.schedulerErrorClass, 'overloaded529')

  // 7. Quota / 429 Contract B: distinguish account-wide & group hard quota (`quota_exhausted`) vs transient `rate_limit429`,
  //    preserving real upstream retry_after_sec instead of overwriting with fixed 300s.
  const accountQuota = classifyGeminiFailure(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 45_000, message: 'daily limit reached' },
    { attemptUpstreamStatus: 429, now, model: 'gemini-4-neon' },
  )
  assert.equal(accountQuota.scope, 'account')
  assert.equal(accountQuota.cooldownUntil, now + 45_000)
  assert.equal(accountQuota.circuit, false)
  assert.equal(accountQuota.schedulerErrorClass, 'quota_exhausted')
  assert.equal(accountQuota.cooldownScope, 'group:gemini')
  const accountQuotaRep = buildGeminiFailureReport(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 45_000, message: 'daily limit reached' },
    429,
    accountQuota,
  )
  assert.equal(accountQuotaRep.retry_after_sec, 45)
  assert.equal(accountQuotaRep.cooldown_scope, 'group:gemini')

  const shortRate = classifyGeminiFailure(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 3_000, message: 'slow down' },
    { attemptUpstreamStatus: 429, now, model: 'gemini-4-neon' },
  )
  assert.equal(shortRate.scope, 'model')
  assert.equal(shortRate.cooldownUntil, now + 3_000)
  assert.equal(shortRate.circuit, false)
  assert.equal(shortRate.schedulerErrorClass, 'rate_limit429')
  assert.equal(shortRate.cooldownScope, 'group:gemini')
  const shortRateRep = buildGeminiFailureReport(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 3_000, message: 'slow down' },
    429,
    shortRate,
  )
  assert.equal(shortRateRep.error_class, 'rate_limit429')
  assert.equal(shortRateRep.retry_after_sec, 3)
  assert.equal(shortRateRep.cooldown_scope, 'group:gemini')

  const longRate = classifyGeminiFailure(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 552_000, message: 'RESOURCE_EXHAUSTED' },
    { attemptUpstreamStatus: 429, now, model: 'anti-claude-sonnet-4-6' },
  )
  assert.equal(longRate.scope, 'model')
  assert.equal(longRate.cooldownUntil, now + 552_000)
  assert.equal(longRate.schedulerErrorClass, 'quota_exhausted')
  assert.equal(longRate.cooldownScope, 'group:3p')
  const longRateRep = buildGeminiFailureReport(
    { code: 'gemini_quota_exhausted', status: 429, retryAfterMs: 552_000, message: 'RESOURCE_EXHAUSTED' },
    429,
    longRate,
  )
  assert.equal(longRateRep.retry_after_sec, 552)
  assert.equal(longRateRep.cooldown_scope, 'group:3p')

  // Generic bare 429 RESOURCE_EXHAUSTED without retryAfterMs stops without failover (`action: 'stop'`) and emits transient `rate_limit429`.
  const generic429 = { code: 'gemini_quota_exhausted', status: 429, message: 'RESOURCE_EXHAUSTED' }
  const generic429Pol = classifyGeminiFailure(generic429, { attemptUpstreamStatus: 429, now, model: 'gemini-4-neon' })
  assert.equal(generic429Pol.scope, 'model')
  assert.equal(generic429Pol.action, 'stop')
  assert.equal(generic429Pol.failoverable, false)
  assert.equal(generic429Pol.reason, 'rate_limited')
  assert.equal(generic429Pol.cooldownUntil, null)
  assert.equal(generic429Pol.schedulerErrorClass, 'rate_limit429')
  const generic429Report = buildGeminiFailureReport(generic429, 429, generic429Pol)
  assert.equal(generic429Report.error_class, 'rate_limit429')
  assert.equal(generic429Report.retry_after_sec, undefined)
  assert.equal(generic429Report.cooldown_scope, 'group:gemini')

  // Account-wide quota exhaustion without retryAfterMs falls back to default 60s (quota_cooldown_ms) with "*" scope.
  const accountQuotaNoHint = { code: 'gemini_quota_exhausted', status: 429, message: 'daily limit reached' }
  const accountQuotaNoHintPol = classifyGeminiFailure(accountQuotaNoHint, { attemptUpstreamStatus: 429, now })
  assert.equal(accountQuotaNoHintPol.reason, 'account_quota_exhausted')
  assert.equal(accountQuotaNoHintPol.cooldownUntil, now + 60_000)
  const accountQuotaNoHintRep = buildGeminiFailureReport(accountQuotaNoHint, 429, accountQuotaNoHintPol)
  assert.equal(accountQuotaNoHintRep.retry_after_sec, 60)
  assert.equal(accountQuotaNoHintRep.cooldown_scope, '*')
  // 8. Proxy / edge 403 -> origin: transport, scope: proxy
  const proxyFail = { code: 'gemini_proxy_error', status: 502, message: 'socks dial failed' }
  const proxyPol = classifyGeminiFailure(proxyFail, { attemptUpstreamStatus: 502, now })
  assert.equal(proxyPol.decision.origin, 'transport')
  assert.equal(proxyPol.scope, 'proxy')
  assert.equal(proxyPol.action, 'continue')
  assert.equal(proxyPol.schedulerErrorClass, 'transport')

  // 9. OAuth 401 (including status 503 on gemini_oauth_required) -> credential refresh, NEVER MAX_SAFE_INTEGER / oauth_no_refresh
  for (const oauthCase of [
    { code: 'gemini_oauth_required', status: 401, upstream: 401, expectCircuit: false },
    { code: 'gemini_oauth_required', status: 503, upstream: 503, expectCircuit: false },
    { code: 'gemini_auth_failed', status: 403, upstream: 403, expectCircuit: true },
  ]) {
    const p = classifyGeminiFailure(oauthCase, { attemptUpstreamStatus: oauthCase.upstream, now })
    assert.equal(p.scope, 'credential', `${oauthCase.code}:${oauthCase.upstream}`)
    assert.equal(p.action, 'continue')
    assert.equal(p.reason, 'oauth_refresh_required')
    assert.equal(p.decision.credentialRefreshNeeded, true)
    assert.equal(p.cooldownUntil, null)
    assert.notEqual(p.cooldownUntil, Number.MAX_SAFE_INTEGER)
    assert.equal(p.circuit, oauthCase.expectCircuit)
    assert.equal(p.schedulerErrorClass, 'auth_error')
  }

  // 10. Fine-grained 403 attribution: confirmed ban vs recoverable 403 vs client_unsupported
  for (const banCase of [
    { code: 'gemini_account_suspended', status: 403, message: 'suspended' },
    { code: 'gemini_account_ineligible', status: 403, upstreamReason: 'TOS_VIOLATION', message: 'ineligible' },
    {
      code: 'gemini_account_ineligible',
      status: 403,
      message: 'This service has been disabled in this account for violation of Terms of Service.',
    },
  ]) {
    const p = classifyGeminiFailure(banCase, { attemptUpstreamStatus: 403, now })
    assert.equal(p.scope, 'account')
    assert.equal(p.action, 'continue')
    assert.equal(p.circuit, true)
    assert.equal(p.schedulerErrorClass, 'permanent_ban')
  }

  for (const recoverableCase of [
    { code: 'gemini_account_verification_required', status: 403, upstreamReason: 'VALIDATION_REQUIRED' },
    { code: 'gemini_location_unsupported', status: 403, upstreamReason: 'UNSUPPORTED_REGION' },
    { code: 'gemini_account_ineligible', status: 403, upstreamReason: 'SUBSCRIPTION_REQUIRED' },
    { code: 'gemini_account_ineligible', status: 403, upstreamReason: 'INSUFFICIENT_TIER' },
    {
      code: 'gemini_account_ineligible',
      status: 403,
      upstreamReason: 'ACCOUNT_INELIGIBLE',
      message:
        'Google rejected this account as ineligible or it may be disabled (403). If upstream reason is TOS_VIOLATION, appeal with Google or use a different account.',
    },
    { code: 'gemini_inference_failed', status: 403, upstreamReason: 'PERMISSION_DENIED', message: 'permission denied' },
  ]) {
    const p = classifyGeminiFailure(recoverableCase, { attemptUpstreamStatus: 403, now })
    assert.equal(p.scope, 'account', `${recoverableCase.code}:${recoverableCase.upstreamReason}`)
    assert.equal(p.action, 'continue')
    assert.equal(p.circuit, true)
    assert.equal(p.schedulerErrorClass, 'auth_error', `${recoverableCase.code}:${recoverableCase.upstreamReason}`)
    assert.notEqual(
      buildGeminiFailureReport(recoverableCase, 403, p).error_class,
      'permanent_ban',
      `${recoverableCase.code}:${recoverableCase.upstreamReason} must NEVER report permanent_ban`,
    )
  }

  // The same recoverable faults answered with a 400 are no ban either.
  for (const code of ['gemini_account_verification_required', 'gemini_location_unsupported']) {
    assert.equal(buildGeminiFailureReport({ code, status: 400 }, 400).error_class, 'auth_error', code)
  }

  const clientUnsup = classifyGeminiFailure(
    { code: 'gemini_client_unsupported', status: 403, upstreamReason: 'UNSUPPORTED_CLIENT' },
    { attemptUpstreamStatus: 403, now },
  )
  assert.equal(clientUnsup.scope, 'worker')
  assert.equal(clientUnsup.action, 'continue')
  assert.equal(clientUnsup.schedulerErrorClass, 'transport')
  assert.equal(resolveGeminiErrorScope('gemini_client_unsupported', clientUnsup), 'worker')

  // 11. Special worker codes: partial_output_nonretryable & acp_builtin_tool_denied
  const partial = classifyGeminiFailure(
    { code: 'gemini_inference_invalid_output', workerCode: 'partial_output_nonretryable', status: 502 },
    { attemptUpstreamStatus: 502, now },
  )
  assert.equal(partial.action, 'stop')
  assert.equal(partial.circuit, false)

  const builtinDenied = classifyGeminiFailure(
    {
      code: 'gemini_inference_invalid_output',
      workerCode: 'acp_builtin_tool_denied',
      status: 502,
      retryable: true,
      failoverable: false,
    },
    { attemptUpstreamStatus: 502, now },
  )
  assert.equal(builtinDenied.retrySameAccount, true)
  assert.equal(builtinDenied.failoverable, false)
  assert.equal(builtinDenied.circuit, false)
})

test('Phase B routes parity: observeGeminiError feeds 429 content_rejected to refusal risk and publicError masks license_invalid / 503 only for non-diagnostic clients', async (t) => {
  const envs = [makeEnv('env-route-1', { capabilities: ['streaming', 'multi_turn', 'generation_config'] })]
  let mode = 'content_rejected'
  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () => {
      if (mode === 'content_rejected') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_content_rejected',
              upstream_status: 429,
              content_rejected: true,
              message: 'Prompt rejected by upstream safety filter',
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (mode === 'quota_429') {
        return sseResponse(
          [JSON.stringify({ code: 'gemini_quota_exhausted', upstream_status: 429, message: 'rate limit hit' })],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (mode === 'license_invalid') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'license_invalid',
              message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      return sseResponse(
        [JSON.stringify({ code: 'gemini_subscription_sync_pending', message: 'Subscription sync pending' })],
        { statusCode: 503, contentType: 'application/json' },
      )
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  const remembered = []
  const logs = []
  const warnings = []
  t.mock.method(console, 'warn', (...args) => warnings.push(args.join(' ')))

  const handle = createGeminiPublicHandler({
    json: (res, status, body) => {
      res._emitFinish?.()
      return { status, body }
    },
    readBody: async (req) => req.body,
    scheduler,
    settings: { get: (_key, fallback) => fallback },
    refusalGuards: {
      get: () => null,
      listSignatures: () => [],
      remember: (entry) => remembered.push(entry),
    },
    refusalDevices: {
      findBan: () => null,
      recordViolation: () => null,
      blockSession: (identity, { requestId, reason, ttlMs, now = Date.now() }) => ({
        device_id: `sess:${identity.sessionId}`,
        subject_kind: 'session',
        identity_value: identity.sessionId,
        session_id: identity.sessionId,
        source_request_id: requestId,
        reason,
        expires_at: new Date(now + ttlMs).toISOString(),
      }),
    },
    requestLog: {
      start: () => ({ request_id: `req-pb-${logs.length + 1}` }),
      finish: (_ctx, bag) => logs.push(bag),
    },
  })

  const call = async ({ apiKeyKind = 'managed', text = 'sensitive prompt', reqHeaders = {} } = {}) => {
    const headers = {}
    const finishHooks = []
    const res = await handle(
      {
        method: 'POST',
        url: '/v1/messages',
        body: { model: 'gemini-4-neon-high', max_tokens: 16, messages: [{ role: 'user', content: text }] },
        apiKeyKind,
        apiKeyRecord: { id: 'k-pb', group_type: 'gemini' },
        headers: reqHeaders,
        once() {},
      },
      {
        setHeader(k, v) {
          headers[k.toLowerCase()] = v
        },
        once(ev, fn) {
          if (ev === 'finish') finishHooks.push(fn)
        },
        _emitFinish() {
          for (const fn of finishHooks.splice(0)) fn()
        },
      },
    )
    return { ...res, headers }
  }

  // 1. 429 gemini_content_rejected feeds observeUpstreamRisk (records refusal fingerprint & policy risk bucket)
  const resRefusal = await call({ text: 'blocked content prompt' })
  assert.equal(resRefusal.status, 429)
  assert.equal(remembered.length, 1, '429 content_rejected must persist refusal fingerprint via observeUpstreamRisk')
  assert.equal(logs.at(-1).risk_upstream_reason, 'upstream:api_error_refusal')
  assert.equal(logs.at(-1).error_details?.risk_bucket, 'policy')
  assert.notEqual(logs.at(-1).audit_upstream_400, true, '429 content_rejected must not trigger upstream 400 path')

  // 2. Normal 429 quota_exhausted passes through 429 by default (gemini_429_block_enabled=false) without polluting global refusal_guards
  mode = 'quota_429'
  const resQuota = await call({ text: 'normal quota prompt' })
  assert.equal(resQuota.status, 429)
  assert.equal(remembered.length, 1, 'ordinary 429 quota must NOT remember global refusal_guards')

  // 3. license_invalid: non-diagnostic client gets masked 429 + warning; internal log retains license_invalid
  mode = 'license_invalid'
  const resLicClient = await call({ apiKeyKind: 'managed', text: 'client license check' })
  assert.equal(resLicClient.status, 429)
  assert.equal(resLicClient.body.error.code, 'upstream_overloaded')
  assert.match(resLicClient.body.error.message, /负载过高/)
  assert.doesNotMatch(JSON.stringify(resLicClient.body), /license|encrypted package/i)
  assert.ok(Number(resLicClient.headers['retry-after']) >= 5)
  assert.equal(resLicClient.headers['x-should-retry'], undefined)
  assert.equal(logs.at(-1).error_code, 'license_invalid')
  assert.match(logs.at(-1).error_message, /license or encrypted package is invalid/i)
  assert.ok(warnings.some((w) => w.includes('[crag-license] masked license_invalid')))

  // 4. license_invalid: admin/panelDiagnostics caller keeps real 403 diagnostic error
  const adminDiagHeaders = { 'x-kin-pin-vm': 'gemini:env-route-1' }
  const resLicAdmin = await call({ apiKeyKind: 'master', text: 'admin license check', reqHeaders: adminDiagHeaders })
  assert.equal(resLicAdmin.status, 403)
  assert.equal(resLicAdmin.body.error.code, 'license_invalid')

  // 5. gemini_subscription_sync_pending (503): non-diagnostic client gets 429; admin keeps 503
  mode = 'sync_pending'
  const resSyncClient = await call({ apiKeyKind: 'managed', text: 'client sync check' })
  assert.equal(resSyncClient.status, 429)
  assert.match(resSyncClient.body.error.message, /负载过高/)
  assert.equal(logs.at(-1).error_code, 'gemini_subscription_sync_pending')

  const resSyncAdmin = await call({ apiKeyKind: 'master', text: 'admin sync check', reqHeaders: adminDiagHeaders })
  assert.equal(resSyncAdmin.status, 503)
  assert.equal(resSyncAdmin.body.error.code, 'gemini_subscription_sync_pending')
})

test('L2-16: Gemini quota exhaustion routes in one shot via Rust model_group_quotas telemetry and never touches JS unitCircuit', async () => {
  const unitCircuitCalls = []
  const unitCircuitSpy = {
    view: (...a) => unitCircuitCalls.push(['view', ...a]) && null,
    reset: (...a) => unitCircuitCalls.push(['reset', ...a]),
    recordSuccess: (...a) => unitCircuitCalls.push(['recordSuccess', ...a]),
    recordFailure: (...a) => unitCircuitCalls.push(['recordFailure', ...a]),
    releaseProbe: (...a) => unitCircuitCalls.push(['releaseProbe', ...a]),
  }

  const envs = [makeEnv('env-a'), makeEnv('env-b')]
  const dispatchCalls = []
  const switchCalls = []
  const unrestCalls = []
  const pushedTelemetry = []
  const mockRt = createMockSchedulerRuntime()
  const origSwitch = mockRt.switchNode.bind(mockRt)
  const origPush = mockRt.pushTelemetryNow.bind(mockRt)
  const origEnqueue = mockRt.enqueueTelemetry.bind(mockRt)
  const runtime = {
    ...mockRt,
    invalidateGeminiEnvsCache() {},
    enqueueTelemetry(batch) {
      if (Array.isArray(batch)) pushedTelemetry.push(...batch)
      return origEnqueue(batch)
    },
    async pushTelemetryNow(batch) {
      if (Array.isArray(batch)) pushedTelemetry.push(...batch)
      return origPush(batch)
    },
    liveNodeState(nodeKey) {
      if (nodeKey === 'gemini_env:env-a') {
        return {
          node_key: nodeKey,
          in_cooldown: true,
          cooldown_reason: 'quota',
          cooldown_until_ms: 99_999_999_999_999,
          cooldown_left_ms: 15_000,
          probe_in_flight: false,
        }
      }
      return null
    },
    async unrestNode(nodeKey) {
      unrestCalls.push(nodeKey)
      return { ok: true }
    },
    async switchNode(body, opts) {
      switchCalls.push(body)
      return origSwitch(body, opts)
    },
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    poolScheduler: { unitCircuit: unitCircuitSpy },
    stickyRouter: makeMemoryStickyRouter(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      dispatchCalls.push(payload.id)
      return okSse(`ok-from-${payload.id}`)
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  // Rust liveNodeState drives environmentRestriction, and clearRestriction drives unrestNode with 0 unitCircuit calls.
  const restricted = scheduler.environmentRestriction('env-a', 1_000)
  assert.equal(restricted.restriction?.reason, 'quota')
  assert.equal(restricted.circuit, null)
  scheduler.clearRestriction('env-a')
  assert.deepEqual(unrestCalls, ['gemini_env:env-a'])

  // Mark env-a's gemini-4-neon-high quota exhausted; syncAccountQuotaState pushes model_group_quotas telemetry
  // immediately so Rust admits env-b in a single shot with zero JS post-acquire switch thrash.
  envs[0].account.quotas = [
    { model: 'gemini-4-neon-high', remaining_fraction: 0, reset_at: '2099-01-01T00:00:00.000Z' },
  ]
  scheduler.syncAccountQuotaState('env-a', {
    ...envs[0],
    state: 'ok',
    eligibility: null,
    quotas: envs[0].account.quotas,
  })
  assert.ok(
    pushedTelemetry.some(
      (u) => u?.node_key === 'gemini_env:env-a' && u?.model_group_quotas?.['gemini-4-neon-high']?.exhausted === true,
    ),
    'syncAccountQuotaState must push model_group_quotas telemetry immediately',
  )

  const result = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'hello after quota telemetry sync',
  })
  assert.equal(result.account_id, 'env-b')
  assert.equal(switchCalls.length, 0, 'single-shot Rust admission needs no post-acquire JS switch loop')
  assert.deepEqual(dispatchCalls, ['env-b'])
  assert.deepEqual(unitCircuitCalls, [])
})

test('ACP overrides validation, direct-client capability passthrough, decoupled attemptRequestId, post-canon admission, and Rust permanent_unschedulable SSOT', async () => {
  const { resolveTargetAcpCapabilities } = await import('../../src/lib/gemini/direct-client.mjs')

  // 1. routing-config acp_overrides validation & merge
  validateGeminiRoutingPatch({
    gemini: {
      acp_overrides: {
        extra_allowed_body_keys: ['custom_flag'],
        max_acp_prompt_text_bytes: 180_000,
        prompt_overflow_policy: 'truncate',
        extra_decodable_text_mimes: ['application/x-custom-log'],
      },
    },
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { acp_overrides: { prompt_overflow_policy: 'drop' } } }), {
    code: 'invalid_gemini_acp_overrides',
  })
  assert.throws(
    () => validateGeminiRoutingPatch({ gemini: { acp_overrides: { extra_decodable_text_mimes: ['image/svg+xml'] } } }),
    { code: 'invalid_gemini_acp_overrides' },
  )
  const mergedRouting = mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
    acp_overrides: { extra_allowed_body_keys: ['custom_flag'], prompt_overflow_policy: 'reject' },
  })
  assert.deepEqual(mergedRouting.acp_overrides.extra_allowed_body_keys, ['custom_flag'])
  assert.equal(mergedRouting.acp_overrides.prompt_overflow_policy, 'reject')

  // 2. direct-client capability normalization & resolveTargetAcpCapabilities
  const normalizedCaps = normalizeTargetCapabilities(['internal_wire_protocol_v1'], {
    internal_wire_protocols: ['anthropic', 'gemini'],
    acp_admission_v1: true,
    kernel_version: '0.6.4',
    agy_version: '1.5.20',
    min_agy_version: '1.5.20',
    agy_version_compatible: true,
    acp_spec_sha256: 'a'.repeat(64),
    max_acp_prompt_text_bytes: 190_000,
    prompt_overflow_policy: 'truncate',
    extra_allowed_body_keys: ['vendor_ext'],
  })
  const acpCaps = resolveTargetAcpCapabilities({ protocolCapabilities: normalizedCaps.protocolCapabilities })
  assert.equal(acpCaps.kernel_version, '0.6.4')
  assert.equal(acpCaps.agy_version, '1.5.20')
  assert.equal(acpCaps.agy_version_compatible, true)
  assert.equal(acpCaps.prompt_overflow_policy, 'truncate')
  assert.deepEqual(acpCaps.extra_allowed_body_keys, ['vendor_ext'])

  // 3. 409 session conflict classifies as request_protocol with circuit: false
  const conflictPolicy = classifyGeminiFailure({ code: 'gemini_session_conflict', upstreamStatus: 409 })
  assert.equal(conflictPolicy.circuit, false)
  assert.equal(conflictPolicy.schedulerErrorClass, 'request_protocol')

  // 4. K4 decoupled attemptRequestId + post-canonicalization admission check + Rust permanent_unschedulable SSOT
  const envs = [makeEnv('env-live')]
  const seenWorkerReqIds = []
  let liveOverride = null
  const rt = {
    ...makeMockGeminiRuntime(),
    liveNodeState(nodeKey) {
      if (nodeKey === 'gemini_env:env-live' && liveOverride) {
        return {
          node_key: nodeKey,
          in_cooldown: false,
          cooldown_until_ms: 0,
          cooldown_left_ms: 0,
          cooldown_reason: null,
          probe_in_flight: false,
          ...liveOverride,
        }
      }
      return null
    },
  }
  let routingAcpOverrides = { prompt_overflow_policy: 'truncate', max_acp_prompt_text_bytes: null }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: rt,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      seenWorkerReqIds.push(payload.request_id)
      return okSse('ok')
    },
    getRoutingConfig: () => ({
      gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, { acp_overrides: routingAcpOverrides }),
    }),
  })

  // Identical client requestId across two dispatches MUST mint distinct worker request_ids (never collide 409)
  await scheduler.stream({
    model: 'gemini-4-neon-high',
    requestId: 'client-duplicate-x-request-id',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'first' }] }] },
  })
  await scheduler.stream({
    model: 'gemini-4-neon-high',
    requestId: 'client-duplicate-x-request-id',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'second' }] }] },
  })
  assert.equal(seenWorkerReqIds.length, 2)
  assert.notEqual(seenWorkerReqIds[0], 'client-duplicate-x-request-id')
  assert.notEqual(seenWorkerReqIds[1], 'client-duplicate-x-request-id')
  assert.notEqual(seenWorkerReqIds[0], seenWorkerReqIds[1])
  assert.match(seenWorkerReqIds[0], /^gem_[a-f0-9]{24}$/)

  // Post-canonicalization admission catches folded mid-turn system reminder pushing user turn over reject limit
  routingAcpOverrides = { prompt_overflow_policy: 'reject', max_acp_prompt_text_bytes: 16_384 }
  const beforeRejectCount = seenWorkerReqIds.length
  const midSystemOverflowBody = {
    model: 'gemini-4-neon-high',
    messages: [
      { role: 'user', content: 'start' },
      { role: 'assistant', content: 'ack' },
      { role: 'system', content: 'R'.repeat(16_300) },
      { role: 'user', content: 'U'.repeat(500) },
    ],
  }
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        inboundProtocol: 'openai-chat',
        rawInboundBody: midSystemOverflowBody,
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'prompt_part_too_long' && err?.tripCircuit === false,
  )
  assert.equal(seenWorkerReqIds.length, beforeRejectCount, 'post-canon 400 must not dispatch to worker')

  // Non-permanent schedulable=false (e.g. env_not_ready, operator schedulable_false) must NOT be misclassified as permanent
  for (const nonPermReason of ['env_not_ready', 'schedulable_false']) {
    liveOverride = {
      schedulable: false,
      permanent_unschedulable: false,
      permanent_reason: null,
      unschedulable_reason: nonPermReason,
    }
    const nonPermRest = scheduler.environmentRestriction('env-live')
    assert.equal(nonPermRest.restriction, null, `${nonPermReason} must not produce a permanent restriction`)
    assert.equal(nonPermRest.liveUnschedulable, null, `${nonPermReason} must not set liveUnschedulable`)
  }

  // Rust permanent_unschedulable surfaces cleanly in environmentRestriction and panel environmentView
  liveOverride = {
    schedulable: false,
    permanent_unschedulable: true,
    permanent_reason: 'permanent_ban',
    unschedulable_reason: 'permanent_ban',
  }
  const rest = scheduler.environmentRestriction('env-live')
  assert.equal(rest.restriction?.reason, 'permanent_ban')
  assert.equal(rest.restriction?.permanent, true)
  assert.equal(rest.liveUnschedulable?.reason, 'permanent_ban')
  assert.equal(rest.circuit, null)

  const panelHandle = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async () => ({}),
    proxyPool: () => ({ snapshot: () => ({ proxies: [{ id: 'px-env-live', url: 'socks5h://127.0.0.1:1080' }] }) }),
    geminiScheduler: scheduler,
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      return {}
    },
  })
  const listRes = await panelHandle(
    { method: 'GET', url: '/api/panel/gemini', headers: {} },
    { setHeader() {} },
    '/api/panel/gemini',
  )
  assert.equal(listRes.status, 200)
  const projected = listRes.body?.data?.environments?.[0]
  assert.equal(projected?.schedulable, false)
  assert.equal(projected?.unschedulable_reason, 'permanent_ban')
  assert.equal(projected?.restriction?.permanent, true)
  assert.equal(projected?.circuit, undefined)
})

test('Gemini error contract separates local validation/infra errors from real upstream 400/404/builtin_denied and recovers pre-commit idle_timeout', async () => {
  // 1. Local CRAGGemini validation/license/bridge/proxy/host errors explicitly stamp localError=true
  for (const [status, payload] of [
    [400, { code: 'invalid_messages', message: 'empty user turn' }],
    [400, { code: 'unsupported_field', message: 'bad field' }],
    [400, { code: 'prompt_part_too_long', message: 'too long', limit: 190000, actual: 200000 }],
    [413, { code: 'request_size', message: 'envelope too large' }],
    [400, { code: 'unsupported_turn', message: 'unsupported turn' }],
    [403, { code: 'license_invalid', message: 'bad license' }],
    [503, { code: 'gemini_subscription_sync_pending', message: 'sync pending' }],
    [502, { code: 'bridge_disconnected', message: 'native bridge disconnected' }],
    [502, { code: 'gemini_proxy_error', message: 'proxy failed' }],
    [502, { code: 'gemini_host_protocol_error', message: 'bad host frame' }],
    [503, { code: 'queue_full', message: 'queue full' }],
    [403, { code: 'forbidden', message: '<html>Cloudflare Just a moment</html>' }],
  ]) {
    const mapped = mapCragWorkerError(status, payload)
    assert.equal(mapped.localError, true, `${payload.code} must be marked localError=true`)
  }

  // 2. Real Google upstream 400/413/422, 404 model_not_found, and acp_builtin_tool_denied keep localError !== true
  const up400 = mapCragWorkerError(400, {
    code: 'gemini_invalid_request',
    upstream_status: 400,
    message: 'Request contains an invalid argument.',
  })
  assert.equal(up400.code, 'gemini_invalid_request')
  assert.equal(up400.upstreamStatus, 400)
  assert.notEqual(up400.localError, true)

  const up413 = mapCragWorkerError(413, {
    code: 'upstream_http',
    upstream_status: 413,
    message: 'Payload too large upstream',
  })
  assert.equal(up413.code, 'gemini_invalid_request')
  assert.equal(up413.upstreamStatus, 413)
  assert.notEqual(up413.localError, true)

  const up422 = mapCragWorkerError(422, {
    code: 'upstream_http',
    upstream_status: 422,
    message: 'Unprocessable entity upstream',
  })
  assert.equal(up422.code, 'gemini_invalid_request')
  assert.equal(up422.upstreamStatus, 422)
  assert.notEqual(up422.localError, true)

  const up404 = mapCragWorkerError(404, {
    code: 'model_not_found',
    upstream_status: 404,
    message: 'Model not supported upstream',
  })
  assert.equal(up404.code, 'gemini_model_unavailable')
  assert.equal(up404.upstreamStatus, 404)
  assert.notEqual(up404.localError, true)

  const builtinDenied = mapCragWorkerError(502, {
    code: 'acp_builtin_tool_denied',
    message: 'model attempted disabled host built-in tool',
    retryable: true,
    failoverable: false,
  })
  assert.equal(builtinDenied.workerCode, 'acp_builtin_tool_denied')
  assert.notEqual(builtinDenied.localError, true)
  const builtinPolicy = classifyGeminiFailure(builtinDenied, { attemptUpstreamStatus: 502 })
  assert.equal(builtinPolicy.scope, 'request')
  assert.equal(builtinPolicy.action, 'stop')
  assert.equal(builtinPolicy.failoverable, false)
  assert.equal(builtinPolicy.circuit, false)
  assert.equal(builtinPolicy.schedulerErrorClass, 'request_protocol')
  assert.equal(buildGeminiFailureReport(builtinDenied, 502, builtinPolicy).error_class, 'request_protocol')

  // 3. Pre-commit idle_timeout with CRAGGemini's real `retryable: false, failoverable: true` payload:
  //    (a) switches accounts on a multi-account pool
  const idleSseFrame = `event: error\ndata: ${JSON.stringify({
    error: {
      code: 504,
      status: 'DEADLINE_EXCEEDED',
      message: 'native stream idle timed out',
      details: [
        {
          '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
          reason: 'idle_timeout',
          metadata: { retryable: 'false', failoverable: 'true' },
        },
      ],
    },
  })}\n\n`
  const okSseFrame = `data: ${JSON.stringify({
    candidates: [{ content: { role: 'model', parts: [{ text: 'recovered-after-idle' }] }, finishReason: 'STOP' }],
  })}\n\n`

  const multiSeen = []
  const multiEnvs = [makeEnv('env-idle-1'), makeEnv('env-idle-2')]
  const multiScheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: multiEnvs }
      if (op === 'get') return multiEnvs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      multiSeen.push(payload.id)
      if (multiSeen.length === 1) return sseResponse([idleSseFrame])
      return sseResponse([okSseFrame])
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
    sameAccountRetryDelayMs: 0,
  })
  const multiResult = await multiScheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'hello',
    stickyKey: 'k:idle:multi',
  })
  assert.equal(multiResult.text, 'recovered-after-idle')
  assert.deepEqual(multiSeen, ['env-idle-1', 'env-idle-2'])

  //    (b) performs bounded same-account short retry with fresh recovery conversation_id on a single-account pool
  const singleSeen = []
  const singleEnvs = [makeEnv('env-idle-solo')]
  const singleScheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: singleEnvs }
      if (op === 'get') return singleEnvs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      singleSeen.push({ id: payload.id, convId: payload.conversation_id || payload.body?.conversation_id })
      if (singleSeen.length === 1) return sseResponse([idleSseFrame])
      return sseResponse([okSseFrame])
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
    sameAccountRetryDelayMs: 0,
  })
  const singleResult = await singleScheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'hello',
    stickyKey: 'k:idle:solo',
  })
  assert.equal(singleResult.text, 'recovered-after-idle')
  assert.equal(singleSeen.length, 2)
  assert.equal(singleSeen[0].id, 'env-idle-solo')
  assert.equal(singleSeen[1].id, 'env-idle-solo')
  assert.notEqual(singleSeen[1].convId, singleSeen[0].convId, 'same-account idle_timeout retry must rotate session')
})

test('#2554: multi-account 429 switches immediately without same-account snowball; single-account respects retry hint and max_same_account_retries: 0', async () => {
  const run = async ({ envs = [makeEnv('env-a'), makeEnv('env-b')], body429, routing, succeedOnSecond = false }) => {
    const calls = []
    const releaseFailures = []
    const baseRuntime = makeMockGeminiRuntime()
    const runtime = {
      ...baseRuntime,
      async releaseLease(leaseId, payload) {
        releaseFailures.push(payload)
        return baseRuntime.releaseLease(leaseId, payload)
      },
    }
    const scheduler = createGeminiScheduler({
      schedulerRuntime: runtime,
      rateLimitRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: envs }
        if (op === 'get') return envs.find((e) => e.id === payload.id)
        return {}
      },
      callHostStream: async (_op, payload) => {
        calls.push(payload.id)
        if (payload.id === 'env-a' && !(succeedOnSecond && calls.length >= 2)) {
          return sseResponse([JSON.stringify(body429)], { statusCode: 429, contentType: 'application/json' })
        }
        return okSse(`ok-from-${payload.id}`)
      },
      getRoutingConfig: () => routing,
    })
    let err = null
    try {
      await scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi' })
    } catch (e) {
      err = e
    }
    return { calls, err, releaseFailures }
  }

  // Multi-account pool: generic bare 429 stops immediately on env-a (no failover) and reports rate_limit429 (group:gemini).
  const genericMulti = await run({
    body429: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' },
    routing: { gemini: DEFAULT_GEMINI_ROUTING },
  })
  assert.equal(genericMulti.err?.status, 429)
  assert.deepEqual(genericMulti.calls, ['env-a'])
  assert.equal(genericMulti.releaseFailures[0]?.error_class, 'rate_limit429')
  assert.equal(genericMulti.releaseFailures[0]?.retry_after_sec, undefined)
  assert.equal(genericMulti.releaseFailures[0]?.cooldown_scope, 'group:gemini')

  // A 30 s hint stops immediately on env-a preserving 30s retry_after_sec.
  const short30sHint = await run({
    body429: { code: 'gemini_quota_exhausted', message: 'rate limited', retry_after_ms: 30_000 },
    routing: { gemini: DEFAULT_GEMINI_ROUTING },
  })
  assert.equal(short30sHint.err?.status, 429)
  assert.deepEqual(short30sHint.calls, ['env-a'])
  assert.equal(short30sHint.releaseFailures[0]?.error_class, 'rate_limit429')
  assert.equal(short30sHint.releaseFailures[0]?.retry_after_sec, 30)

  // A 90 s hint (>60s) stops immediately on env-a as hard quota_exhausted preserving 90s retry_after_sec.
  const longHint = await run({
    body429: { code: 'gemini_quota_exhausted', message: 'rate limited', retry_after_ms: 90_000 },
    routing: { gemini: DEFAULT_GEMINI_ROUTING },
  })
  assert.equal(longHint.err?.status, 429)
  assert.deepEqual(longHint.calls, ['env-a'])
  assert.equal(longHint.releaseFailures[0]?.error_class, 'quota_exhausted')
  assert.equal(longHint.releaseFailures[0]?.retry_after_sec, 90)
  assert.equal(longHint.releaseFailures[0]?.cooldown_scope, 'group:gemini')

  // Multi-account pool with a short 1 s hint stops on env-a preserving 1s retry_after_sec.
  const shortHintMulti = await run({
    body429: { code: 'gemini_quota_exhausted', message: 'rate limited', retry_after_ms: 1_000 },
    routing: { gemini: DEFAULT_GEMINI_ROUTING },
  })
  assert.equal(shortHintMulti.err?.status, 429)
  assert.deepEqual(shortHintMulti.calls, ['env-a'])
  assert.equal(shortHintMulti.releaseFailures[0]?.error_class, 'rate_limit429')
  assert.equal(shortHintMulti.releaseFailures[0]?.retry_after_sec, 1)
  // Single-account pool (no alternates): 429 never silently sleeps/retries in Node; reports to Rust and returns 429.
  const singleRes = await run({
    envs: [makeEnv('env-a')],
    body429: { code: 'gemini_quota_exhausted', message: 'rate limited', retry_after_ms: 1_000 },
    routing: { gemini: DEFAULT_GEMINI_ROUTING },
    succeedOnSecond: true,
  })
  assert.equal(singleRes.err?.status, 429)
  assert.equal(singleRes.err?.code, 'gemini_quota_exhausted')
  assert.deepEqual(singleRes.calls, ['env-a'])

  // Single-account pool with max_same_account_retries: 0 or long retry hint does NOT retry same account.
  for (const [label, opts] of [
    [
      'max_same_account_retries: 0',
      {
        body429: { code: 'gemini_quota_exhausted', message: 'rate limited' },
        routing: { gemini: DEFAULT_GEMINI_ROUTING, failover: { max_same_account_retries: 0 } },
      },
    ],
    [
      'long retry hint',
      {
        body429: { code: 'gemini_quota_exhausted', message: 'rate limited', retry_after_ms: 30_000 },
        routing: { gemini: DEFAULT_GEMINI_ROUTING },
      },
    ],
  ]) {
    const calls = []
    const scheduler = createGeminiScheduler({
      schedulerRuntime: makeMockGeminiRuntime(),
      rateLimitRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: [makeEnv('env-a')] }
        if (op === 'get') return payload.id === 'env-a' ? makeEnv('env-a') : null
        return {}
      },
      callHostStream: async (_op, payload) => {
        calls.push(payload.id)
        return sseResponse([JSON.stringify(opts.body429)], { statusCode: 429, contentType: 'application/json' })
      },
      getRoutingConfig: () => opts.routing,
    })
    await assert.rejects(
      () => scheduler.complete({ model: 'gemini-4-neon-high', text: 'hi' }),
      (err) => err.code === 'gemini_quota_exhausted',
      label,
    )
    assert.deepEqual(calls, ['env-a'], label)
  }
})

test('post-commit stream timeout awaits commitLease before releaseLease and 503 No capacity emits 5s overloaded529 across all 4 wire protocols', async () => {
  // 1. Unit contract: fast-failed 503 gemini_upstream_unavailable / No capacity -> overloaded529 + 5s retry_after_sec
  const mappedNoCap = mapCragWorkerError(502, {
    code: 'gemini_upstream_unavailable',
    message: 'transport error (Unavailable, HTTP 503): No capacity available for model gemini-4-neon',
    retryable: true,
    failoverable: true,
  })
  assert.equal(mappedNoCap.status, 503)
  assert.equal(mappedNoCap.code, 'gemini_upstream_unavailable')
  const polNoCap = classifyGeminiFailure(mappedNoCap)
  assert.equal(polNoCap.reason, 'provider_overloaded')
  assert.equal(polNoCap.schedulerErrorClass, 'overloaded529')
  const repNoCap = buildGeminiFailureReport(mappedNoCap, null, polNoCap)
  assert.equal(repNoCap.http_status, 503)
  assert.equal(repNoCap.error_class, 'overloaded529')
  assert.equal(repNoCap.retry_after_sec, 5)

  const repExplicit = buildGeminiFailureReport({ ...mappedNoCap, retryAfterMs: 12_000 }, 503, polNoCap)
  assert.equal(repExplicit.retry_after_sec, 12)

  // Raw 503 / No capacity without pre-mapped code also classifies as overloaded529 (not server5xx)
  const raw503 = { code: 'gemini_inference_failed', status: 503, message: 'No capacity available for model x' }
  const rawPol = classifyGeminiFailure(raw503)
  assert.equal(rawPol.schedulerErrorClass, 'overloaded529')
  assert.equal(buildGeminiFailureReport(raw503, null, rawPol).retry_after_sec, 5)

  // 2. Production entry `scheduler.stream({ wantStream: true })` post-commit timeout ordering:
  //    Even when `commitLease` has async UDS latency, `commitLease` MUST finish BEFORE `releaseLease`!
  const lifecycleEvents = []
  const baseRt = makeMockGeminiRuntime()
  const slowCommitRt = {
    ...baseRt,
    async acquireNode(params, opts) {
      lifecycleEvents.push('acquire')
      return baseRt.acquireNode(params, opts)
    },
    async commitLease(leaseId) {
      lifecycleEvents.push('commit_start')
      await new Promise((r) => setTimeout(r, 30))
      lifecycleEvents.push('commit_done')
      return baseRt.commitLease?.(leaseId)
    },
    async releaseLease(leaseId, payload) {
      lifecycleEvents.push(`release:${payload?.outcome}:${payload?.error_class}`)
      return baseRt.releaseLease(leaseId, payload)
    },
  }
  const soloEnvs = [
    makeEnv('env-stream-commit', {
      capabilities: [
        'streaming',
        'multi_turn',
        'generation_config',
        'internal_anthropic_wire_v1',
        'internal_gemini_wire_v1',
        'internal_openai_responses_wire_v1',
        'internal_openai_chat_wire_v1',
      ],
    }),
  ]
  const streamTimeoutScheduler = createGeminiScheduler({
    schedulerRuntime: slowCommitRt,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: soloEnvs }
      if (op === 'get') return soloEnvs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () =>
      sseResponse([
        `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'first-chunk' }] } }] })}\n\n`,
        `event: error\ndata: ${JSON.stringify({
          error: {
            code: 504,
            status: 'DEADLINE_EXCEEDED',
            message: 'mid-stream idle timeout',
            details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'idle_timeout' }],
          },
        })}\n\n`,
      ]),
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  const emittedEvents = []
  await assert.rejects(
    streamTimeoutScheduler.stream({
      model: 'gemini-4-neon-high',
      inboundProtocol: 'gemini',
      rawInboundBody: { model: 'gemini-4-neon-high', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      wantStream: true,
      onEvent: (ev) => emittedEvents.push(ev),
    }),
    { code: 'gemini_inference_timeout', status: 504 },
  )
  assert.ok(
    emittedEvents.some((ev) => ev?.kind === 'text'),
    'first chunk committed downstream',
  )
  assert.deepEqual(lifecycleEvents, ['acquire', 'commit_start', 'commit_done', 'release:timeout:timeout'])

  // Also verify passthrough stream (`directClient` + `onRawSseFrame`) post-commit timeout ordering:
  lifecycleEvents.length = 0
  const passthroughFrames = []
  const passthroughTimeoutScheduler = createGeminiScheduler({
    schedulerRuntime: slowCommitRt,
    directClient: {
      async resolveTarget({ id: envId }) {
        return {
          socketPath: `/tmp/${envId}.sock`,
          token: 'tok',
          messagePath: '/v1/messages',
          cancelPath: '/v1/cancel',
          capabilities: soloEnvs[0].capabilities,
          protocolCapabilities: {
            internal_wire_protocols: ['anthropic', 'gemini', 'openai-responses', 'openai-chat'],
          },
        }
      },
      async openDirectStream() {
        return {
          ok: true,
          res: sseResponse([
            `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'first-raw' }] } }] })}\n\n`,
            `event: error\ndata: ${JSON.stringify({
              error: {
                code: 504,
                status: 'DEADLINE_EXCEEDED',
                message: 'mid-stream idle timeout',
                details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'idle_timeout' }],
              },
            })}\n\n`,
          ]),
        }
      },
      async cancelDirectTurn() {
        return true
      },
      invalidate() {},
    },
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: soloEnvs }
      if (op === 'get') return soloEnvs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () => {
      throw new Error('unexpected host stream fallback')
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  await assert.rejects(
    passthroughTimeoutScheduler.stream({
      model: 'gemini-4-neon-high',
      inboundProtocol: 'gemini',
      rawInboundBody: { model: 'gemini-4-neon-high', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      wantStream: true,
      onRawSseFrame: (f) => passthroughFrames.push(f),
    }),
    { code: 'gemini_inference_timeout', status: 504 },
  )
  assert.ok(passthroughFrames.length >= 1, 'first passthrough SSE chunk committed downstream')
  assert.deepEqual(lifecycleEvents, ['acquire', 'commit_start', 'commit_done', 'release:timeout:timeout'])

  // 3. Production entry `scheduler.stream()` across all 4 passthrough wire protocols on fast-failed 503 No capacity:
  const wireCases = [
    {
      protocol: 'anthropic',
      rawBody: { model: 'anti-claude-sonnet-4-5', max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] },
      model: 'anti-claude-sonnet-4-5',
      errFrame: `event: error\ndata: ${JSON.stringify({
        type: 'error',
        error: {
          type: 'api_error',
          code: 'gemini_upstream_unavailable',
          message: 'No capacity available for model claude-sonnet-4-5',
        },
      })}\n\n`,
      okFrames: [
        `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_1', model: 'anti-claude-sonnet-4-5', usage: { input_tokens: 4, output_tokens: 0 } } })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'anth-ok' } })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
        `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 2 } })}\n\n`,
        `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
      ],
    },
    {
      protocol: 'openai-responses',
      rawBody: { model: 'gemini-4-neon-high', input: 'hi' },
      model: 'gemini-4-neon-high',
      errFrame: `event: error\ndata: ${JSON.stringify({
        type: 'error',
        error: { code: 'gemini_upstream_unavailable', message: 'No capacity available for model gemini-4-neon' },
      })}\n\n`,
      okFrames: [
        `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_1', status: 'in_progress', model: 'gemini-4-neon-high' } })}\n\n`,
        `event: response.output_text.delta\ndata: ${JSON.stringify({ type: 'response.output_text.delta', output_index: 0, content_index: 0, delta: 'resp-ok' })}\n\n`,
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id: 'resp_1', status: 'completed', output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'resp-ok' }] }], usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 } } })}\n\n`,
      ],
    },
    {
      protocol: 'openai-chat',
      rawBody: { model: 'gemini-4-neon-high', messages: [{ role: 'user', content: 'hi' }] },
      model: 'gemini-4-neon-high',
      errFrame: `event: error\ndata: ${JSON.stringify({
        error: { code: 'gemini_upstream_unavailable', message: 'No capacity available for model gemini-4-neon' },
      })}\n\n`,
      okFrames: [
        `data: ${JSON.stringify({ id: 'chatcmpl_1', choices: [{ index: 0, delta: { role: 'assistant', content: 'chat-ok' }, finish_reason: null }] })}\n\n`,
        `data: ${JSON.stringify({ id: 'chatcmpl_1', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 4, completion_tokens: 2, total_tokens: 6 } })}\n\n`,
        'data: [DONE]\n\n',
      ],
    },
    {
      protocol: 'gemini',
      rawBody: { model: 'gemini-4-neon-high', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      model: 'gemini-4-neon-high',
      errFrame: `event: error\ndata: ${JSON.stringify({
        error: { code: 503, status: 'UNAVAILABLE', message: 'No capacity available for model gemini-4-neon' },
      })}\n\n`,
      okFrames: [
        `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'gem-ok' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 4, candidatesTokenCount: 2, totalTokenCount: 6 } })}\n\n`,
      ],
    },
  ]

  const twoEnvs = [
    makeEnv('env-cap-a', {
      models: ['gemini-4-neon-high', 'anti-claude-sonnet-4-5'],
      capabilities: [
        'streaming',
        'multi_turn',
        'generation_config',
        'internal_anthropic_wire_v1',
        'internal_gemini_wire_v1',
        'internal_openai_responses_wire_v1',
        'internal_openai_chat_wire_v1',
      ],
    }),
    makeEnv('env-cap-b', {
      models: ['gemini-4-neon-high', 'anti-claude-sonnet-4-5'],
      capabilities: [
        'streaming',
        'multi_turn',
        'generation_config',
        'internal_anthropic_wire_v1',
        'internal_gemini_wire_v1',
        'internal_openai_responses_wire_v1',
        'internal_openai_chat_wire_v1',
      ],
    }),
  ]

  for (const wc of wireCases) {
    const rt = makeMockGeminiRuntime()
    const switchedReports = []
    const origSwitch = rt.switchNode.bind(rt)
    rt.switchNode = async (body, opts) => {
      switchedReports.push(body.failure)
      return origSwitch(body, opts)
    }
    const wireClient = {
      async resolveTarget({ id: envId }) {
        return {
          socketPath: `/tmp/${envId}.sock`,
          token: 'tok',
          messagePath: '/v1/messages',
          cancelPath: '/v1/cancel',
          capabilities: twoEnvs[0].capabilities,
          protocolCapabilities: {
            internal_wire_protocols: ['anthropic', 'gemini', 'openai-responses', 'openai-chat'],
          },
        }
      },
      async openDirectStream(target) {
        if (target.socketPath.includes('env-cap-a')) {
          return { ok: true, res: sseResponse([wc.errFrame]) }
        }
        return { ok: true, res: sseResponse(wc.okFrames) }
      },
      async cancelDirectTurn() {
        return true
      },
      invalidate() {},
    }
    const sched = createGeminiScheduler({
      schedulerRuntime: rt,
      directClient: wireClient,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: twoEnvs }
        if (op === 'get') return twoEnvs.find((e) => e.id === payload.id)
        return {}
      },
      callHostStream: async () => {
        throw new Error('unexpected host stream fallback')
      },
      getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
      sameAccountRetryDelayMs: 0,
    })
    const res = await sched.stream({
      model: wc.model,
      inboundProtocol: wc.protocol,
      rawInboundBody: wc.rawBody,
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      wantStream: true,
      onRawSseFrame: () => {},
    })
    assert.equal(res.account_id, 'env-cap-b', `wireProtocol=${wc.protocol}`)
    assert.equal(switchedReports.length, 1, `wireProtocol=${wc.protocol}`)
    assert.equal(switchedReports[0].http_status, 503, `wireProtocol=${wc.protocol}`)
    assert.equal(switchedReports[0].error_class, 'overloaded529', `wireProtocol=${wc.protocol}`)
    assert.equal(switchedReports[0].retry_after_sec, 5, `wireProtocol=${wc.protocol}`)
  }

  // Also verify 429 RESOURCE_EXHAUSTED (gemini_quota_exhausted) across all 4 wire protocols reports
  // account-wide quota_exhausted with >=60s retry_after_sec.
  const quota429Frames = {
    anthropic: `event: error\ndata: ${JSON.stringify({
      type: 'error',
      error: { type: 'rate_limit_error', code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' },
    })}\n\n`,
    'openai-responses': `event: response.failed\ndata: ${JSON.stringify({
      type: 'response.failed',
      response: { error: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' } },
    })}\n\n`,
    'openai-chat': `event: error\ndata: ${JSON.stringify({
      error: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' },
    })}\n\n`,
    gemini: `event: error\ndata: ${JSON.stringify({
      error: { code: 429, status: 'RESOURCE_EXHAUSTED', message: 'Quota exceeded' },
    })}\n\n`,
  }
  for (const wc of wireCases) {
    const rt = makeMockGeminiRuntime()
    const switchedReports = []
    const origSwitch = rt.switchNode.bind(rt)
    rt.switchNode = async (body, opts) => {
      switchedReports.push(body.failure)
      return origSwitch(body, opts)
    }
    const wireClient = {
      async resolveTarget({ id: envId }) {
        return {
          socketPath: `/tmp/${envId}.sock`,
          token: 'tok',
          messagePath: '/v1/messages',
          cancelPath: '/v1/cancel',
          capabilities: twoEnvs[0].capabilities,
          protocolCapabilities: {
            internal_wire_protocols: ['anthropic', 'gemini', 'openai-responses', 'openai-chat'],
          },
        }
      },
      async openDirectStream(target) {
        if (target.socketPath.includes('env-cap-a')) {
          return { ok: true, res: sseResponse([quota429Frames[wc.protocol]]) }
        }
        return { ok: true, res: sseResponse(wc.okFrames) }
      },
      async cancelDirectTurn() {
        return true
      },
      invalidate() {},
    }
    const sched = createGeminiScheduler({
      schedulerRuntime: rt,
      directClient: wireClient,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: twoEnvs }
        if (op === 'get') return twoEnvs.find((e) => e.id === payload.id)
        return {}
      },
      callHostStream: async () => {
        throw new Error('unexpected host stream fallback')
      },
      getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
      sameAccountRetryDelayMs: 0,
      rateLimitRetryDelayMs: 0,
    })
    const releasedReports = []
    const origRelease = rt.releaseLease.bind(rt)
    rt.releaseLease = async (leaseId, payload) => {
      releasedReports.push(payload)
      return origRelease(leaseId, payload)
    }
    await assert.rejects(
      () =>
        sched.stream({
          model: wc.model,
          inboundProtocol: wc.protocol,
          rawInboundBody: wc.rawBody,
          geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
          wantStream: true,
          onRawSseFrame: () => {},
        }),
      (err) => err.status === 429 && err.attemptCount === 1 && err.accountId === 'env-cap-a',
      `429 wireProtocol=${wc.protocol} must stop on attempt 1 without failing over`,
    )
    assert.equal(switchedReports.length, 0, `429 wireProtocol=${wc.protocol} must not switch`)
    assert.equal(releasedReports.length, 1, `429 wireProtocol=${wc.protocol}`)
    assert.equal(releasedReports[0].http_status, 429, `429 wireProtocol=${wc.protocol}`)
    assert.equal(releasedReports[0].error_class, 'rate_limit429', `429 wireProtocol=${wc.protocol}`)
    assert.equal(releasedReports[0].retry_after_sec, undefined, `429 wireProtocol=${wc.protocol}`)
    assert.equal(
      releasedReports[0].cooldown_scope,
      wc.model.startsWith('anti-claude') ? 'group:3p' : 'group:gemini',
      `429 wireProtocol=${wc.protocol}`,
    )
  }
})

test('Gemini permanent_ban inference arms slotPrefs + lifecycle banned + auto_stop; 429/502/VALIDATION_REQUIRED/location_unsupported never arm auto_stop', async () => {
  const { createDeadSlotReaper } = await import('../../src/lib/vm/dead-slot-reaper.mjs')
  const { reconcileGeminiAccountCheck } = await import('../../src/lib/gemini/routes.mjs')
  const envs = [makeEnv('env-ban'), makeEnv('env-safe'), makeEnv('env-ok')]
  const slotPrefs = createGeminiSlotPrefs()
  const ended = []
  const events = []
  const lifecycleTracker = {
    onCredentialEnded(ev) {
      ended.push(ev)
    },
    onCredentialStateChange() {},
    recordEvent(ev) {
      events.push(ev)
    },
  }
  const deadSlotReaper = createDeadSlotReaper({
    config: { enabled: true, delay_sec: 3600, scan_interval_sec: 30 },
    slotPrefs,
    onLifecycleEvent: (ev) => lifecycleTracker.recordEvent(ev),
  })

  let mode = 'ban'
  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    slotPrefs,
    lifecycleTracker,
    deadSlotReaper,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      if (payload.id === 'env-ban' && mode === 'ban') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_suspended',
              upstream_status: 403,
              upstream_reason: 'ACCOUNT_SUSPENDED',
              message: 'Account has been suspended for TOS violation',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (payload.id === 'env-safe' && mode === 'validation') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_verification_required',
              upstream_status: 403,
              upstream_reason: 'VALIDATION_REQUIRED',
              message: 'Verify your account in browser',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (payload.id === 'env-safe' && mode === 'location') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_location_unsupported',
              upstream_status: 403,
              message: 'Location unsupported',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (payload.id === 'env-safe' && mode === '429') {
        return sseResponse(
          [JSON.stringify({ code: 'gemini_quota_exhausted', upstream_status: 429, message: 'quota exhausted' })],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (payload.id === 'env-safe' && mode === '502') {
        return sseResponse(
          [JSON.stringify({ code: 'gemini_inference_failed', upstream_status: 502, message: 'bad gateway' })],
          { statusCode: 502, contentType: 'application/json' },
        )
      }
      return okSse('ok-from-peer')
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING, dead_slot_reap: { enabled: true, delay_sec: 3600 } }),
  })

  // 1. Confirmed permanent_ban on env-ban -> marks unschedulable, ends lifecycle as banned, arms auto_stop
  mode = 'ban'
  const rBan = await scheduler.complete({ model: 'gemini-4-neon-high', text: 'test ban', stickyKey: 'k:ban' })
  assert.equal(rBan.text, 'ok-from-peer')
  assert.equal(slotPrefs.resolved('env-ban').unschedulable?.reason, 'account_suspended')
  assert.equal(slotPrefs.resolved('env-ban').auto_stop?.state, 'pending')
  assert.equal(slotPrefs.resolved('env-ban').auto_stop?.reason, 'account_suspended')
  assert.ok(
    ended.some((e) => e.slotId === 'gemini:env-ban' && e.status === 'banned' && e.reason === 'account_suspended'),
  )
  assert.ok(events.some((e) => e.slotId === 'gemini:env-ban' && e.eventType === 'auto_close_scheduled'))

  // 2. Non-terminal errors (VALIDATION_REQUIRED, location_unsupported, 429, 502) MUST NOT arm auto_stop
  for (const nonTerm of ['validation', 'location', '429', '502']) {
    mode = nonTerm
    if (nonTerm === '429') {
      await assert.rejects(
        () => scheduler.complete({ model: 'gemini-4-neon-high', text: `test ${nonTerm}`, stickyKey: `k:${nonTerm}` }),
        (err) => err.status === 429 && err.attemptCount === 1,
      )
    } else {
      await scheduler.complete({ model: 'gemini-4-neon-high', text: `test ${nonTerm}`, stickyKey: `k:${nonTerm}` })
    }
    assert.equal(slotPrefs.resolved('env-safe').auto_stop, null, `${nonTerm} must not arm auto_stop`)
    assert.equal(
      ended.some((e) => e.slotId === 'gemini:env-safe'),
      false,
      `${nonTerm} must not end credential lifecycle`,
    )
    if (nonTerm === 'validation') {
      assert.equal(
        slotPrefs.resolved('env-safe').unschedulable?.reason,
        'verification_required',
        'VALIDATION_REQUIRED must mark env unschedulable without arming auto_stop',
      )
      slotPrefs.clearUnschedulable('env-safe')
      await scheduler.clearRestriction('env-safe')
    }
  }

  // 3. reconcileGeminiAccountCheck: reauth_required & confirmed TOS ineligible arm auto_stop; unconfirmed ineligible does not; manual refresh recovery cancels
  reconcileGeminiAccountCheck(
    'env-reauth',
    {
      id: 'env-reauth',
      auth_state: 'reauth_required',
      account: { state: 'reauth_required', error_code: 'gemini_oauth_required', error_message: 'invalid_grant' },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper },
  )
  assert.equal(slotPrefs.resolved('env-reauth').auto_stop?.state, 'pending')
  assert.equal(slotPrefs.resolved('env-reauth').auto_stop?.reason, 'reauth_required')

  reconcileGeminiAccountCheck(
    'env-reauth',
    {
      id: 'env-reauth',
      auth_state: 'authorized',
      account: { state: 'ok', email: 'recovered@example.com' },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper, manual: true },
  )
  assert.equal(slotPrefs.resolved('env-reauth').auto_stop, null)
  assert.ok(events.some((e) => e.slotId === 'gemini:env-reauth' && e.eventType === 'auto_close_cancelled'))

  reconcileGeminiAccountCheck(
    'env-tos',
    {
      id: 'env-tos',
      auth_state: 'authorized',
      account: {
        state: 'ok',
        eligibility: 'ineligible',
        upstream_reason: 'TOS_VIOLATION',
        error_message: 'Terms of Service violation',
      },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper },
  )
  assert.equal(slotPrefs.resolved('env-tos').unschedulable?.reason, 'account_tos_disabled')
  assert.equal(slotPrefs.resolved('env-tos').auto_stop?.state, 'pending')
  assert.ok(
    ended.some((e) => e.slotId === 'gemini:env-tos' && e.status === 'banned' && e.reason === 'account_tos_disabled'),
  )

  reconcileGeminiAccountCheck(
    'env-generic-inelig',
    {
      id: 'env-generic-inelig',
      auth_state: 'authorized',
      account: { state: 'ok', eligibility: 'ineligible', error_message: 'not eligible for preview' },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper },
  )
  assert.equal(slotPrefs.resolved('env-generic-inelig').unschedulable?.reason, 'ineligible')
  assert.equal(slotPrefs.resolved('env-generic-inelig').auto_stop, null)

  // oauth_client_mismatch marks unschedulable (blocks routing without arming destructive auto_stop) and auto-recovers on ok check
  reconcileGeminiAccountCheck(
    'env-mismatch',
    {
      id: 'env-mismatch',
      auth_state: 'authorized',
      account: {
        state: 'error',
        error_code: 'gemini_oauth_client_mismatch',
        error_message: 'Unauthorized',
        http_status: 503,
      },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper },
  )
  assert.equal(slotPrefs.resolved('env-mismatch').unschedulable?.reason, 'oauth_client_mismatch')
  assert.equal(slotPrefs.resolved('env-mismatch').auto_stop, null)
  reconcileGeminiAccountCheck(
    'env-mismatch',
    {
      id: 'env-mismatch',
      auth_state: 'authorized',
      account: { state: 'ok', email: 'recovered@example.com' },
    },
    { slotPrefs, lifecycleTracker, deadSlotReaper, manual: false },
  )
  assert.equal(slotPrefs.resolved('env-mismatch').unschedulable, null)

  // A blocking OAuth error code that is not a mismatch (e.g. a 401 on an authorized slot) reaches the scheduler's quota
  // projection so routing stops, but it does not arm a slotPrefs restriction of its own.
  const synced = []
  reconcileGeminiAccountCheck(
    'env-oauth-required',
    {
      id: 'env-oauth-required',
      auth_state: 'authorized',
      account: { state: 'error', error_code: 'gemini_oauth_required', http_status: 401 },
    },
    {
      slotPrefs,
      lifecycleTracker,
      deadSlotReaper,
      geminiScheduler: { syncAccountQuotaState: (id) => synced.push(id) },
    },
  )
  assert.deepEqual(synced, ['env-oauth-required'])
  assert.equal(slotPrefs.resolved('env-oauth-required').unschedulable, null)
})

test('proxy/transient faults remain retryable with zero node cooldown while confirmed upstream account faults still gate the account', () => {
  const now = 1_700_000_000_000

  // Proxy errors and edge 403s emit bounded 3s short sink cooldown (never 0s and never 30s-600s ladder).
  for (const proxyCase of [
    { code: 'gemini_proxy_error', status: 502, upstream: 502, message: 'socks dial failed' },
    { code: 'gemini_proxy_unavailable', status: 503, upstream: 503, message: 'proxy temporarily unreachable' },
    {
      code: 'gemini_proxy_error',
      status: 403,
      upstream: 403,
      proxyEdgeForbidden: true,
      message: '<html>Cloudflare Just a moment</html>',
    },
  ]) {
    const pol = classifyGeminiFailure(proxyCase, { attemptUpstreamStatus: proxyCase.upstream, now })
    assert.equal(pol.scope, 'proxy', proxyCase.code)
    assert.equal(pol.cooldownUntil, null, `${proxyCase.code} must not set account cooldownUntil`)
    assert.equal(pol.retrySameAccount, true, `${proxyCase.code} must remain retryable`)
    assert.equal(pol.circuit, false, `${proxyCase.code} must not trip account circuit`)
    assert.equal(pol.decision.stateEffect, 'none', `${proxyCase.code} must not cool down the account`)
    assert.equal(isTransientSameAccountRetryable(pol, proxyCase.code, proxyCase.upstream), true)
    assert.equal(shouldTripGeminiCircuit(proxyCase, pol, { attemptUpstreamStatus: proxyCase.upstream }), false)
    const report = buildGeminiFailureReport(proxyCase, proxyCase.upstream, pol)
    assert.equal(report.error_class, 'transport')
    assert.equal(report.retry_after_sec, 3, `${proxyCase.code} must emit bounded 3s short sink cooldown`)
  }

  // Transient 5xx/empty/worker faults emit bounded 5s short sink cooldown; timeout omits retry_after_sec for Rust model-level 15s cooldown.
  for (const [transientCase, expectedRetryAfter] of [
    [{ code: 'gemini_inference_failed', status: 502, upstream: 502, message: 'upstream 502' }, 5],
    [{ code: 'gemini_inference_timeout', status: 504, upstream: 504, message: 'timed out' }, undefined],
    [{ code: 'gemini_inference_invalid_output', status: 502, upstream: 502, message: 'empty body' }, 5],
    [{ code: 'gemini_native_worker_unavailable', status: 503, upstream: 503, message: 'worker restarting' }, 5],
  ]) {
    const pol = classifyGeminiFailure(transientCase, { attemptUpstreamStatus: transientCase.upstream, now })
    assert.equal(pol.circuit, false, `${transientCase.code} must not trip circuit`)
    const report = buildGeminiFailureReport(transientCase, transientCase.upstream, pol)
    assert.equal(report.retry_after_sec, expectedRetryAfter, `${transientCase.code} short sink cooldown contract`)
  }

  // Confirmed upstream account-type errors still report permanent_ban / auth_error without 0s exemption.
  const suspended = { code: 'gemini_account_suspended', status: 403, message: 'account suspended' }
  const suspendedReport = buildGeminiFailureReport(
    suspended,
    403,
    classifyGeminiFailure(suspended, { attemptUpstreamStatus: 403, now }),
  )
  assert.equal(suspendedReport.error_class, 'permanent_ban')
  assert.equal(suspendedReport.retry_after_sec, undefined)

  // Bare 429 RESOURCE_EXHAUSTED maps to transient rate_limit429 (group-scoped), while 503/529 provider_overloaded emits 5s.
  const rate429 = { code: 'gemini_quota_exhausted', status: 429, message: 'RESOURCE_EXHAUSTED' }
  const rate429Report = buildGeminiFailureReport(
    rate429,
    429,
    classifyGeminiFailure(rate429, { attemptUpstreamStatus: 429, now, model: 'gemini-4-neon' }),
  )
  assert.equal(rate429Report.error_class, 'rate_limit429')
  assert.equal(rate429Report.retry_after_sec, undefined)
  assert.equal(rate429Report.cooldown_scope, 'group:gemini')

  const overloaded = { code: 'gemini_upstream_unavailable', status: 503, message: 'No capacity available' }
  const overloadedReport = buildGeminiFailureReport(
    overloaded,
    503,
    classifyGeminiFailure(overloaded, { attemptUpstreamStatus: 503, now }),
  )
  assert.equal(overloadedReport.error_class, 'overloaded529')
  assert.equal(overloadedReport.retry_after_sec, 5)

  const oauthRevoked = { code: 'gemini_oauth_required', status: 401, message: 'invalid_grant' }
  const oauthReport = buildGeminiFailureReport(
    oauthRevoked,
    401,
    classifyGeminiFailure(oauthRevoked, { attemptUpstreamStatus: 401, now }),
  )
  assert.equal(oauthReport.error_class, 'auth_error')
  assert.equal(oauthReport.retry_after_sec, undefined)

  // Metadata-only check: location_unsupported does not mark unschedulable without real inference failure;
  // confirmed upstream account blocks (verification_required / ineligible / reauth_required) still do.
  const slotPrefs = createGeminiSlotPrefs({ now: () => now })
  reconcileGeminiAccountCheck(
    'env-region',
    { auth_state: 'authorized', account: { state: 'ok', eligibility: 'location_unsupported' } },
    { slotPrefs },
  )
  assert.equal(slotPrefs.resolved('env-region').unschedulable, null)

  reconcileGeminiAccountCheck(
    'env-tos',
    { auth_state: 'authorized', account: { state: 'ok', eligibility: 'ineligible', error_message: 'TOS_VIOLATION' } },
    { slotPrefs },
  )
  assert.equal(slotPrefs.resolved('env-tos').unschedulable?.reason, 'ineligible')

  // syncAccountQuotaState keeps partial checks schedulable and ignores transient check errors (state: 'error').
  const telemetry = []
  const sched = createGeminiScheduler({
    schedulerRuntime: {
      ...makeMockGeminiRuntime(),
      enqueueTelemetry(items) {
        telemetry.push(...items)
      },
      pushTelemetryNow: async () => {},
      unrestNode: async () => ({ ok: true }),
      invalidateGeminiEnvsCache() {},
    },
    callHost: async () => ({ payload_state: 'installed', environments: [] }),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
  })
  sched.syncAccountQuotaState('env-partial', { state: 'partial', eligibility: null, quotas: [] })
  assert.equal(telemetry.at(-1)?.schedulable, true)
  assert.equal(telemetry.at(-1)?.unschedulable_reason, null)

  const beforeTransientCount = telemetry.length
  sched.syncAccountQuotaState('env-proxy-err', {
    state: 'error',
    error_code: 'gemini_proxy_error',
    eligibility: null,
    quotas: [],
  })
  assert.equal(telemetry.length, beforeTransientCount, 'transient account check error must not mark node unschedulable')

  // Deterministic OAuth faults reported by the account check do block, each with the reason of its own kind.
  for (const [code, reason] of [
    ['gemini_oauth_client_mismatch', 'oauth_client_mismatch'],
    ['gemini_oauth_required', 'reauth_required'],
    ['gemini_auth_failed', 'reauth_required'],
  ]) {
    const before = telemetry.length
    sched.syncAccountQuotaState(`env-${code}`, { state: 'error', error_code: code, eligibility: null, quotas: [] })
    assert.equal(telemetry.length, before + 1, `${code} must push its own telemetry`)
    assert.equal(telemetry.at(-1)?.schedulable, false, code)
    assert.equal(telemetry.at(-1)?.unschedulable_reason, reason, code)
  }
})

test('Contract B/C regressions: syncAccountQuotaState respects slotPrefs, clearRestriction awaits unrest + legacy reset_circuit, syncConfigNow refreshes Rust, and direct-client unwraps upstream detail + external_scheduler_ssot_v1', async () => {
  // 1. Contract C direct-client payload unwrapping & capability negotiation
  const capsFromProto = normalizeTargetCapabilities(['streaming'], { external_scheduler_ssot_v1: true })
  assert.equal(capsFromProto.protocolCapabilities.external_scheduler_ssot_v1, true)
  const capsFromList = normalizeTargetCapabilities(['streaming', 'external_scheduler_ssot_v1'], {})
  assert.equal(capsFromList.protocolCapabilities.external_scheduler_ssot_v1, true)

  const wrapped429 = {
    error: {
      code: 'gemini_quota_exhausted',
      message: 'account env-1 is in active quota_exhausted cooldown for model gemini-3.1-pro',
      upstream_status: 429,
      retryable: false,
      failoverable: true,
      upstream: {
        http_status: 429,
        grpc_status: 'RESOURCE_EXHAUSTED',
        reason: 'QUOTA_EXHAUSTED',
        retry_after_ms: 1_800_000,
        retry_after_raw: '1800s',
        model: 'gemini-3.1-pro',
      },
    },
  }
  const fields = extractCragErrorFields(wrapped429)
  assert.equal(fields.upstreamStatus, 429)
  assert.equal(fields.grpcStatus, 'RESOURCE_EXHAUSTED')
  assert.equal(fields.upstreamReason, 'QUOTA_EXHAUSTED')
  assert.equal(fields.retryAfterMs, 1_800_000)
  assert.equal(fields.upstreamModel, 'gemini-3.1-pro')
  assert.equal(fields.cooldownFastFail, true)
  const mapped429 = mapCragWorkerError(429, wrapped429)
  assert.equal(mapped429.upstreamGrpcStatus, 'RESOURCE_EXHAUSTED')
  assert.equal(mapped429.upstreamModel, 'gemini-3.1-pro')
  assert.equal(mapped429.cooldownFastFail, true)
  assert.equal(mapped429.retryAfterMs, 1_800_000)

  // 2. syncAccountQuotaState MUST respect slotPrefs manual off & non-auto-recoverable ban
  const slotPrefs = createGeminiSlotPrefs()
  slotPrefs.patch('env-off', { schedulable: false })
  slotPrefs.markUnschedulable('env-banned', 'account_suspended', 'suspended')

  const telemetryPushed = []
  const unrestCalls = []
  const syncCalls = []
  const hostCalls = []
  let ssotSupported = false
  const mockDirect = {
    hasExternalSchedulerSsot: () => ssotSupported,
    invalidate() {},
  }
  const mockRt = {
    ...makeMockGeminiRuntime(),
    enqueueTelemetry(items) {
      telemetryPushed.push(...items)
    },
    pushTelemetryNow: async () => {},
    syncConfigNow: async (reason) => {
      syncCalls.push(reason)
    },
    invalidateGeminiEnvsCache() {},
    fetchAuthoritativeLiveSnapshot: async () => ({
      ok: true,
      snapshot: {
        nodes: [
          { node_key: 'gemini_env:env-off', permanent_unschedulable: false, node_cooldown_until_ms: 0 },
          { node_key: 'gemini_env:env-banned', permanent_unschedulable: false, node_cooldown_until_ms: 0 },
        ],
      },
    }),
    unrestNode: async (nodeKey, opts) => {
      unrestCalls.push({ nodeKey, opts })
      return { ok: true }
    },
  }
  const sched = createGeminiScheduler({
    slotPrefs,
    schedulerRuntime: mockRt,
    directClient: mockDirect,
    callHost: async (op, payload) => {
      hostCalls.push({ op, payload })
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [makeEnv('env-off'), makeEnv('env-banned'), makeEnv('env-ok')],
        }
      }
      return { ok: true }
    },
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
  })

  await sched.warmEnvironments()
  assert.equal(sched.listEnvironments().length, 3)

  sched.syncAccountQuotaState('env-off', { state: 'ok', eligibility: null, quotas: [] })
  assert.equal(telemetryPushed.at(-1)?.node_key, 'gemini_env:env-off')
  assert.equal(telemetryPushed.at(-1)?.schedulable, false, 'manual schedulable=false must never be overwritten to true')
  assert.equal(unrestCalls.length, 0)

  sched.syncAccountQuotaState('env-banned', { state: 'ok', eligibility: null, quotas: [] })
  assert.equal(telemetryPushed.at(-1)?.node_key, 'gemini_env:env-banned')
  assert.equal(telemetryPushed.at(-1)?.schedulable, false, 'banned slotPrefs.unschedulable must never be overwritten')
  assert.equal(unrestCalls.length, 0)

  // 3. clearRestriction awaits unrestNode, invokes legacy reset_circuit when !external_scheduler_ssot_v1,
  //    and skips reset_circuit once kernel advertises external_scheduler_ssot_v1.
  await sched.clearRestriction('env-banned')
  assert.equal(unrestCalls.length, 1)
  assert.equal(unrestCalls[0].nodeKey, 'gemini_env:env-banned')
  assert.equal(unrestCalls[0].opts?.clearDbPenalties, true)
  assert.ok(
    hostCalls.some((c) => c.op === 'daemon-action' && c.payload?.lifecycle_action === 'reset_circuit'),
    'legacy kernel without external_scheduler_ssot_v1 must receive reset_circuit on clearRestriction',
  )

  const hostCountBeforeSsot = hostCalls.length
  ssotSupported = true
  await sched.clearRestriction('env-off')
  assert.equal(
    hostCalls.slice(hostCountBeforeSsot).some((c) => c.op === 'daemon-action'),
    false,
    'kernel advertising external_scheduler_ssot_v1 must not need legacy reset_circuit',
  )
  assert.equal(
    telemetryPushed.at(-1)?.schedulable,
    false,
    'clearRestriction must not push schedulable=true while manual schedulable=false is set',
  )

  // 4. syncConfigNow refreshes host environments and forwards reason to Rust schedulerRuntime
  await sched.syncConfigNow('gemini_prefs_update')
  assert.deepEqual(syncCalls, ['gemini_prefs_update'])
})

test('Contract A regressions: reconcile ban guard, proactive AT pre-refresh, oauth_imported check, usage-probe filter, disable seat release, enable & import auto-stop audit', async () => {
  // 1. reconcileGeminiAccountCheck must NEVER cancel auto_stop or push quota state for confirmed banned slots on non-manual check
  const slotPrefs = createGeminiSlotPrefs()
  slotPrefs.markUnschedulable('gem-ban', 'account_tos_disabled', 'TOS violation')
  slotPrefs.setAutoStop('gem-ban', {
    state: 'pending',
    reason: 'account_tos_disabled',
    detected_at: '2026-12-06T00:00:00.000Z',
    due_at: '2026-12-06T01:00:00.000Z',
    delay_sec: 3600,
    attempts: 0,
  })
  let syncQuotaCalls = 0
  let cancelStopCalls = 0
  let reopenedLifecycle = null
  const mockReaper = {
    cancelGeminiAutoStop: () => {
      cancelStopCalls += 1
      return { ok: true, cancelled: true, auto_stop: null }
    },
  }
  const mockSched = {
    syncAccountQuotaState: () => {
      syncQuotaCalls += 1
      return { clearedModels: 0, clearedGroups: 0 }
    },
    invalidateCatalogCache: () => {},
  }
  reconcileGeminiAccountCheck(
    'gem-ban',
    { id: 'gem-ban', auth_state: 'authorized', account: { state: 'ok', email: 'ban@example.test' } },
    { slotPrefs, geminiScheduler: mockSched, deadSlotReaper: mockReaper, manual: false },
  )
  assert.equal(cancelStopCalls, 0, 'non-manual refresh must NOT cancel auto_stop on confirmed ban')
  assert.equal(syncQuotaCalls, 0, 'non-manual refresh must NOT push quota state for confirmed ban')
  assert.equal(slotPrefs.resolved('gem-ban').unschedulable?.reason, 'account_tos_disabled')

  // 1b. Recovering auto-recoverable slot reopens active lifecycle when activeBySlot was ended
  slotPrefs.markUnschedulable('gem-rec', 'reauth_required', 'expired')
  reconcileGeminiAccountCheck(
    'gem-rec',
    {
      id: 'gem-rec',
      auth_state: 'authorized',
      auth_method: 'oauth',
      account: { state: 'ok', email: 'rec@example.test' },
    },
    {
      slotPrefs,
      geminiScheduler: mockSched,
      lifecycleTracker: {
        getSlotLifecycleSummary: () => null,
        onCredentialLoaded: (arg) => {
          reopenedLifecycle = arg
        },
        onCredentialStateChange: () => {},
      },
      manual: false,
    },
  )
  assert.equal(slotPrefs.resolved('gem-rec').unschedulable, null)
  assert.equal(reopenedLifecycle?.slotId, 'gemini:gem-rec')
  assert.equal(reopenedLifecycle?.loadSource, 'refresh_recovered')

  // 2. isGeminiUsageProbeTarget skips manual disabled / unschedulable slots
  const baseTarget = { id: 'gem-u1', auth_method: 'oauth', auth_state: 'authorized', proxy_id: 'px-1' }
  assert.equal(isGeminiUsageProbeTarget(baseTarget), true)
  assert.equal(isGeminiUsageProbeTarget({ ...baseTarget, schedulable: false }), false)
  assert.equal(isGeminiUsageProbeTarget({ ...baseTarget, unschedulable: { reason: 'account_tos_disabled' } }), false)

  // 3. checkGeminiAccounts: proactive AT pre-refresh (60s window) + checks oauth_imported (no unconditional skip)
  assert.equal(GEMINI_TOKEN_REFRESH_SKEW_SECS, 60)
  const nowMs = Date.parse('2026-12-06T12:00:00.000Z')
  const checkHostOps = []
  const checkSyncs = []
  const checkLifecycleEvents = []
  const checkPrefs = createGeminiSlotPrefs()
  checkPrefs.patch('gem-manual-off', { schedulable: false })
  const checkReport = await checkGeminiAccounts({
    now: () => nowMs,
    tokenRefreshStaggerMs: 0,
    slotPrefs: checkPrefs,
    lifecycleTracker: {
      onCredentialRefresh(ev) {
        checkLifecycleEvents.push(ev)
      },
    },
    syncSchedulerConfig: async (reason) => {
      checkSyncs.push(reason)
    },
    proxyPool: {
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
    },
    callHost: async (op, payload) => {
      checkHostOps.push({ op, id: payload?.id, skew_seconds: payload?.skew_seconds })
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'gem-preref',
              proxy_id: 'px-1',
              auth_method: 'oauth',
              auth_state: 'authorized',
              account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
              credential_state: {
                present: true,
                state: 'refresh_window',
                has_access: true,
                has_refresh: true,
                needs_refresh: true,
                expires_at: nowMs + 45_000,
              },
            },
            {
              id: 'gem-outside-window',
              proxy_id: 'px-1',
              auth_method: 'oauth',
              auth_state: 'authorized',
              account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
              credential_state: {
                present: true,
                state: 'refresh_window',
                has_access: true,
                has_refresh: true,
                needs_refresh: true,
                expires_at: nowMs + 120_000,
              },
            },
            {
              id: 'gem-manual-off',
              proxy_id: 'px-1',
              auth_method: 'oauth',
              auth_state: 'authorized',
              account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
              credential_state: {
                present: true,
                state: 'refresh_window',
                has_access: true,
                has_refresh: true,
                needs_refresh: true,
                expires_at: nowMs + 45_000,
              },
            },
            {
              id: 'gem-imp',
              proxy_id: 'px-1',
              auth_method: 'oauth',
              auth_state: 'authorized',
              oauth_imported: true,
              account: { state: 'ok', checked_at: '2026-12-06T11:00:00.000Z' },
            },
          ],
        }
      }
      if (op === 'token-refresh') {
        return { ok: true, id: payload.id, state: 'ok', refreshed: true, expires_at: nowMs + 3600_000 }
      }
      if (op === 'refresh') {
        return {
          id: payload.id,
          auth_state: 'reauth_required',
          account: { state: 'reauth_required', error_code: 'gemini_oauth_required' },
        }
      }
      return {}
    },
  })
  assert.equal(checkReport.token_refreshed, 1)
  assert.equal(checkReport.checked, 1)
  const preRefreshOp = checkHostOps.find((c) => c.op === 'token-refresh' && c.id === 'gem-preref')
  assert.equal(preRefreshOp?.skew_seconds, 60)
  assert.ok(
    !checkHostOps.some((c) => c.op === 'token-refresh' && c.id === 'gem-outside-window'),
    'token outside 60s window must skip even if state is refresh_window',
  )
  assert.ok(!checkHostOps.some((c) => c.op === 'token-refresh' && c.id === 'gem-manual-off'))
  assert.ok(
    checkHostOps.some((c) => c.op === 'refresh' && c.id === 'gem-imp'),
    'oauth_imported must be checked when due',
  )
  assert.equal(checkLifecycleEvents.length, 1)
  assert.equal(checkLifecycleEvents[0].provider, 'gemini')
  assert.equal(checkLifecycleEvents[0].ok, true)
  assert.match(checkLifecycleEvents[0].slotId, /gem-preref/)
  assert.deepEqual(checkSyncs, ['gemini_account_check'])

  // 4. Panel handler: disable releases seat & syncs; enable restores disabled without unbanning confirmed ban; syncs Rust
  const panelPrefs = createGeminiSlotPrefs()
  panelPrefs.markUnschedulable('gem-ban-dis', 'account_suspended', 'suspended')
  const panelEnvs = new Map([
    [
      'gem-ok-dis',
      {
        id: 'gem-ok-dis',
        name: 'ok',
        proxy_id: 'px-1',
        auth_method: 'oauth',
        auth_state: 'authorized',
        account: { state: 'ok', email: 'ok@example.test' },
      },
    ],
    [
      'gem-ban-dis',
      {
        id: 'gem-ban-dis',
        name: 'ban',
        proxy_id: 'px-1',
        auth_method: 'oauth',
        auth_state: 'disabled',
        account: { state: 'error', email: 'ban@example.test' },
      },
    ],
  ])
  const panelSyncs = []
  const releasedSeats = []
  const clearedRestrictions = []
  const panelHandler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.statusCode = status
      res.body = data
    },
    readBody: async (req) => req.body || {},
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
    }),
    geminiSlotPrefs: panelPrefs,
    cragSubscription: {
      releaseEnvironment: async (id) => {
        releasedSeats.push(id)
        return { released: true }
      },
      ensureEnvironmentSeat: async () => ({ bound: false }),
    },
    geminiScheduler: {
      invalidateCatalogCache: () => {},
      clearRestriction: async (id) => {
        clearedRestrictions.push(id)
      },
      clearPermanentBan: async () => {},
    },
    syncSchedulerConfig: async (reason) => {
      panelSyncs.push(reason)
    },
    callHost: async (op, payload) => {
      const env = panelEnvs.get(payload.id)
      if (op === 'disable') {
        env.auth_state = 'disabled'
        return {}
      }
      if (op === 'enable') {
        const already = env.auth_state !== 'disabled'
        env.auth_state = 'authorized'
        return { enabled: true, already_enabled: already, environment: { ...env } }
      }
      if (op === 'refresh' || op === 'get') return { ...env }
      return {}
    },
  })

  const invoke = async (method, pathname, body = {}) => {
    const res = { statusCode: 0, body: null, setHeader() {} }
    await panelHandler({ method, url: pathname, body, auth: { role: 'admin', username: 'admin' } }, res, pathname)
    return res
  }

  const disRes = await invoke('POST', '/api/panel/gemini/environments/gem-ok-dis/disable')
  assert.equal(disRes.statusCode, 200)
  assert.deepEqual(releasedSeats, ['gem-ok-dis'])
  assert.equal(disRes.body.data.seat_released, true)

  const enOk = await invoke('POST', '/api/panel/gemini/environments/gem-ok-dis/enable')
  assert.equal(enOk.statusCode, 200)
  assert.equal(enOk.body.data.enabled, true)
  assert.equal(enOk.body.data.environment.auth_state, 'authorized')
  assert.ok(clearedRestrictions.includes('gem-ok-dis'))

  const enBan = await invoke('POST', '/api/panel/gemini/environments/gem-ban-dis/enable')
  assert.equal(enBan.statusCode, 200)
  assert.equal(
    panelPrefs.resolved('gem-ban-dis').unschedulable?.reason,
    'account_suspended',
    'enable must NOT force-clear confirmed ban',
  )
  assert.ok(!clearedRestrictions.includes('gem-ban-dis'))
  assert.ok(panelSyncs.includes('gemini_disable'))
  assert.ok(panelSyncs.includes('gemini_enable'))
})

test('Gemini credential-json export (admin-only, no-store, RT round-trip) and in-place RT reauthorization', async () => {
  const slotPrefs = createGeminiSlotPrefs()
  slotPrefs.patch('gem-rt-01', { slot_code: 'g-01', display_name: '主力 Gemini' })
  slotPrefs.markUnschedulable('gem-rt-01', 'reauth_required', 'invalid_grant')
  slotPrefs.setAutoStop('gem-rt-01', {
    state: 'pending',
    reason: 'reauth_required',
    detected_at: '2026-12-06T00:00:00.000Z',
    due_at: '2026-12-06T01:00:00.000Z',
    delay_sec: 3600,
    attempts: 0,
  })
  const envState = {
    id: 'gem-rt-01',
    name: '主力 Gemini',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'reauth_required',
    account: { state: 'reauth_required', email: 'old@example.test', project_id: 'proj-old' },
  }
  const exportedRawDoc = {
    token: {
      access_token: 'ya29.raw-export-at',
      refresh_token: '1//06RawExportSecretRefreshTokenABC',
      token_type: 'Bearer',
      expiry: '2030-06-01T00:00:00Z',
    },
    auth_method: 'consumer',
    email: 'old@example.test',
    project_id: 'proj-old',
  }
  const hostCalls = []
  const syncCalls = []
  const clearedRestrictions = []
  const lifecycleEvents = []
  const loadedRecords = []
  let cancelledAutoStop = null

  const handler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.statusCode = status
      res.body = data
    },
    readBody: async (req) => req.body || {},
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
    }),
    geminiSlotPrefs: slotPrefs,
    geminiOwnersRepo: { getOwner: () => 'tenant-7' },
    deadSlotReaper: {
      cancelGeminiAutoStop: (arg) => {
        cancelledAutoStop = arg
        slotPrefs.clearAutoStop(arg.envId)
        return { ok: true, cancelled: true, auto_stop: null }
      },
    },
    lifecycleTracker: {
      onCredentialLoaded: (arg) => loadedRecords.push(arg),
      recordEvent: (ev) => lifecycleEvents.push(ev),
      onCredentialStateChange: () => {},
    },
    geminiScheduler: {
      invalidateCatalogCache: () => {},
      clearRestriction: async (id) => clearedRestrictions.push(id),
    },
    syncSchedulerConfig: async (reason) => syncCalls.push(reason),
    callHost: async (op, payload) => {
      hostCalls.push({ op, payload })
      if (op === 'credential-json') {
        if (payload.id === 'gem-api-01') {
          throw Object.assign(new Error('oauth only'), { code: 'gemini_credential_json_oauth_only', status: 409 })
        }
        if (payload.id === 'gem-miss-01') {
          throw Object.assign(new Error('not found'), { code: 'gemini_credential_not_found', status: 404 })
        }
        return {
          id: payload.id,
          auth_method: 'oauth',
          format: 'antigravity_oauth_token',
          has_refresh_token: true,
          credential: exportedRawDoc,
        }
      }
      if (op === 'get') return { ...envState }
      if (op === 'authorize-rt') {
        envState.auth_state = 'authorized'
        envState.account = { state: 'ok', email: 'reauthed@example.test', project_id: 'proj-new' }
        return { ...envState, models: ['gemini-4-neon'] }
      }
      return {}
    },
  })

  const invoke = async (method, pathname, { body = {}, role = 'admin' } = {}) => {
    const headers = {}
    const res = {
      statusCode: 0,
      body: null,
      headers,
      setHeader(k, v) {
        headers[k.toLowerCase()] = v
      },
    }
    await handler(
      { method, url: pathname, body, panelRole: role, panelUser: role, auth: { role, username: role } },
      res,
      pathname,
    )
    return res
  }

  // 1. Non-admin denied 403 before touching host
  const denied = await invoke('GET', '/api/panel/gemini/environments/gem-rt-01/credential-json', { role: 'user' })
  assert.equal(denied.statusCode, 403)
  assert.equal(hostCalls.length, 0)

  // 2. Admin downloads raw JSON with Cache-Control: no-store & RT intact
  const dl = await invoke('GET', '/api/panel/gemini/environments/gem-rt-01/credential-json')
  assert.equal(dl.statusCode, 200)
  assert.equal(dl.headers['cache-control'], 'no-store')
  assert.equal(dl.headers['x-content-type-options'], 'nosniff')
  assert.equal(dl.body.data.slot_code, 'g-01')
  assert.equal(dl.body.data.has_refresh_token, true)
  assert.equal(dl.body.data.credential.token.refresh_token, '1//06RawExportSecretRefreshTokenABC')

  // 3. API Key and missing credential return clean mapped errors
  const apiErr = await invoke('GET', '/api/panel/gemini/environments/gem-api-01/credential-json')
  assert.equal(apiErr.statusCode, 409)
  assert.equal(apiErr.body.error.code, 'gemini_credential_json_oauth_only')
  const missErr = await invoke('GET', '/api/panel/gemini/environments/gem-miss-01/credential-json')
  assert.equal(missErr.statusCode, 404)
  assert.equal(missErr.body.error.code, 'gemini_credential_not_found')

  // 4. PUT /authorization with invalid RT / access-only JSON rejects 400 without calling host
  const hostCallsBeforeBad = hostCalls.length
  const badRt = await invoke('PUT', '/api/panel/gemini/environments/gem-rt-01/authorization', {
    body: { mode: 'refresh_token', raw_json: JSON.stringify({ access_token: 'ya29.only-access', expiry: 1999999999 }) },
  })
  assert.equal(badRt.statusCode, 400)
  assert.equal(badRt.body.error.code, 'gemini_oauth_import_invalid')
  assert.equal(hostCalls.length, hostCallsBeforeBad)

  // 5. Round-trip: exported raw JSON passed directly into PUT /authorization reauthorizes in-place without leaking RT
  const reauth = await invoke('PUT', '/api/panel/gemini/environments/gem-rt-01/authorization', {
    body: { mode: 'refresh_token', raw_json: JSON.stringify(dl.body.data.credential) },
  })
  assert.equal(reauth.statusCode, 200)
  assert.equal(reauth.body.data.id, 'gem-rt-01')
  assert.equal(reauth.body.data.auth_state, 'authorized')
  assert.equal(reauth.body.data.owner_user_id, 'tenant-7')
  assert.equal(slotPrefs.resolved('gem-rt-01').unschedulable, null)
  assert.equal(slotPrefs.get('gem-rt-01').slot_code, 'g-01')
  assert.equal(cancelledAutoStop?.reason, 'reauthorized')
  assert.deepEqual(clearedRestrictions, ['gem-rt-01'])
  assert.deepEqual(syncCalls, ['gemini_reauthorize'])
  assert.equal(loadedRecords.at(-1)?.loadSource, 'gemini_oauth_rt_reauthorize')
  // Never store plaintext refresh_token in lifecycle records or audit events
  assert.ok(!JSON.stringify(loadedRecords).includes('1//06RawExportSecretRefreshTokenABC'))
  assert.ok(!JSON.stringify(lifecycleEvents).includes('1//06RawExportSecretRefreshTokenABC'))
})

test('Individual quota reached parses Resets in duration, switches Gemini account, and does not record attempt error', async () => {
  const { mapCragWorkerError, parseRetryDurationMs } = await import('../../src/lib/gemini/direct-client.mjs')
  const msg =
    'Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 159h48m18s.'
  const expectedMs = (159 * 3600 + 48 * 60 + 18) * 1000
  assert.equal(parseRetryDurationMs(msg), expectedMs)

  const mapped = mapCragWorkerError(429, {
    code: 'gemini_quota_exhausted',
    upstream_status: 429,
    error: msg,
  })
  assert.equal(mapped.code, 'gemini_quota_exhausted')
  assert.equal(mapped.failoverable, true)
  assert.equal(mapped.retryAfterMs, expectedMs)

  const now = 1_700_000_000_000
  const policy = classifyGeminiFailure(mapped, { attemptUpstreamStatus: 429, model: 'gemini-3.1-pro', now })
  assert.equal(policy.action, 'continue')
  assert.equal(policy.failoverable, true)
  assert.equal(policy.exemptAttemptError, true)
  assert.equal(policy.cooldownScope, 'group:gemini')
  assert.equal(policy.schedulerErrorClass, 'quota_exhausted')
  assert.equal(policy.circuit, false)

  const report = buildGeminiFailureReport(mapped, 429, policy, { model: 'gemini-3.1-pro' })
  assert.equal(report.error_class, 'quota_exhausted')
  assert.equal(report.cooldown_scope, 'group:gemini')
  assert.equal(report.retry_after_sec, 575_298)

  const envs = [
    makeEnv('env-iq-1', { capabilities: ['streaming', 'multi_turn', 'generation_config'] }),
    makeEnv('env-iq-2', { capabilities: ['streaming', 'multi_turn', 'generation_config'] }),
  ]
  const attemptErrors = []
  const switchFailures = []
  let activeIdx = 0
  const runtime = {
    async acquireNode() {
      const env = envs[activeIdx]
      return {
        lease_id: `lease-${env.id}`,
        selected_node: {
          node_key: `gemini_env:${env.id}`,
          node_id: env.id,
          node_type: 'gemini_env',
        },
        selection_reason: 'tier_rank',
        attempt_no: 1,
      }
    },
    async switchNode(payload) {
      switchFailures.push(payload.failure)
      activeIdx = 1
      const env = envs[activeIdx]
      return {
        lease_id: `lease-${env.id}`,
        selected_node: {
          node_key: `gemini_env:${env.id}`,
          node_id: env.id,
          node_type: 'gemini_env',
        },
        selection_reason: 'failover',
        attempt_no: 2,
      }
    },
    async commitLease() {
      return { ok: true }
    },
    async releaseLease() {
      return { ok: true }
    },
    async deleteSticky() {
      return { ok: true }
    },
    async unrestNode() {
      return { ok: true }
    },
    enqueueTelemetry() {},
    invalidateGeminiEnvsCache() {},
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      if (payload.id === 'env-iq-1') {
        return sseResponse([JSON.stringify({ code: 'gemini_quota_exhausted', upstream_status: 429, error: msg })], {
          statusCode: 429,
          contentType: 'application/json',
        })
      }
      return okSse(`ok-${payload.id}`)
    },
  })
  scheduler.setLifecycleTracker({
    recordAttemptError(ev) {
      attemptErrors.push(ev)
    },
  })
  const res = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'hi',
    stickyKey: 'k:iq',
  })
  assert.equal(res.account_id, 'env-iq-2')
  assert.equal(switchFailures.length, 1)
  assert.equal(switchFailures[0].error_class, 'quota_exhausted')
  assert.equal(switchFailures[0].cooldown_scope, 'group:gemini')
  assert.equal(switchFailures[0].retry_after_sec, 575_298)
  assert.equal(attemptErrors.length, 0, 'Individual quota reached must not increment attempt errors')
})

test('3P quota group exhaustion keeps the Gemini environment schedulable and cools only group:3p', async () => {
  const now = Date.parse('2026-12-01T00:00:00Z')
  const msg = 'Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 71h59m0s.'
  const quotaAccount = {
    state: 'ok',
    usage_source: 'agy_usage',
    usage_probed_at: new Date(now - 30_000).toISOString(),
    checked_at: new Date(now - 30_000).toISOString(),
    quotas: [],
    quota_groups: [
      {
        name: 'Gemini Models',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 0.9, reset_at: new Date(now + 3_600_000).toISOString() },
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 0.6,
            reset_at: new Date(now + 5 * 86_400_000).toISOString(),
          },
        ],
      },
      {
        name: 'Claude and GPT models',
        windows: [
          { id: '3p-5h', period: '5h', remaining_fraction: 1, reset_at: '1970-01-01T00:00:00Z' },
          {
            id: '3p-weekly',
            period: 'weekly',
            remaining_fraction: 0,
            reset_at: new Date(now + 3 * 86_400_000).toISOString(),
          },
        ],
      },
    ],
  }
  const models = ['gemini-4-neon-high', 'claude-sonnet-4-6-high']
  const envs = [makeEnv('env-3p-1', { models }), makeEnv('env-3p-2', { models })]
  const telemetry = []
  const switchFailures = []
  let activeIdx = 0
  const lease = (env, attempt_no, selection_reason) => ({
    lease_id: `lease-${env.id}`,
    selected_node: { node_key: `gemini_env:${env.id}`, node_id: env.id, node_type: 'gemini_env' },
    selection_reason,
    attempt_no,
  })
  const runtime = {
    async acquireNode() {
      return lease(envs[activeIdx], 1, 'tier_rank')
    },
    async switchNode(payload) {
      switchFailures.push(payload.failure)
      activeIdx = 1
      return lease(envs[activeIdx], 2, 'failover')
    },
    async commitLease() {
      return { ok: true }
    },
    async releaseLease() {
      return { ok: true }
    },
    async deleteSticky() {
      return { ok: true }
    },
    async unrestNode() {
      return { ok: true }
    },
    enqueueTelemetry(updates) {
      telemetry.push(...updates)
    },
    invalidateGeminiEnvsCache() {},
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    initialEnvironments: envs,
    now: () => now,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      if (payload.id === 'env-3p-1') {
        return sseResponse([JSON.stringify({ code: 'gemini_quota_exhausted', upstream_status: 429, error: msg })], {
          statusCode: 429,
          contentType: 'application/json',
        })
      }
      return okSse(`ok-${payload.id}`)
    },
  })

  // Inventory: a depleted 3P weekly window never flips the environment's schedulable switch.
  scheduler.syncAccountQuotaState('env-3p-1', quotaAccount)
  const update = telemetry.findLast((u) => u.node_key === 'gemini_env:env-3p-1')
  assert.equal(update.schedulable, true)
  assert.equal(update.unschedulable_reason, null)
  assert.equal(update.model_group_quotas['3p'].exhausted, true)
  assert.equal(update.model_group_quotas.gemini.exhausted, false)
  assert.equal(update.model_group_quotas['claude-sonnet-4-6-high'].exhausted, true)
  assert.equal(update.model_group_quotas['gemini-4-neon-high'].exhausted, false)

  // Failure feedback: the same 3P depletion reported by upstream must not cool the whole environment.
  const mapped = mapCragWorkerError(429, { code: 'gemini_quota_exhausted', upstream_status: 429, error: msg })
  const claude = { attemptUpstreamStatus: 429, model: 'anti-claude-sonnet-4-6', quotaGroup: '3p', now }
  const policy = classifyGeminiFailure(mapped, claude)
  assert.equal(policy.cooldownScope, 'group:3p')
  assert.equal(policy.schedulerErrorClass, 'quota_exhausted')
  assert.equal(policy.reason, 'individual_quota_reached')
  assert.equal(policy.failoverable, true)
  assert.equal(policy.exemptAttemptError, true)
  const report = buildGeminiFailureReport(mapped, 429, policy, claude)
  assert.equal(report.cooldown_scope, 'group:3p')
  assert.equal(report.retry_after_sec, 71 * 3600 + 59 * 60)
  assert.equal(buildGeminiFailureReport(mapped, 429, null, claude).cooldown_scope, 'group:3p')
  // The group is derived from the model when the caller does not pass one.
  assert.equal(
    classifyGeminiFailure(mapped, { attemptUpstreamStatus: 429, model: 'ag-gpt-oss-120b', now }).cooldownScope,
    'group:3p',
  )
  assert.equal(
    classifyGeminiFailure(mapped, { attemptUpstreamStatus: 429, model: 'gemini-4-argon', now }).cooldownScope,
    'group:gemini-argon-wtu',
  )
  // Generic plan-limit wording is scoped the same way; only an unknown target stays account-wide.
  const weekly = { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: 'You have hit your weekly limit.' }
  assert.equal(classifyGeminiFailure(weekly, claude).cooldownScope, 'group:3p')
  assert.equal(classifyGeminiFailure(mapped, { attemptUpstreamStatus: 429, now }).cooldownScope, '*')
  assert.equal(buildGeminiFailureReport(mapped, 429, null).cooldown_scope, '*')

  // Scheduler: a Claude request that hits the 3P limit fails over and reports only group:3p to the scheduler.
  const res = await scheduler.complete({ model: 'anti-claude-sonnet-4-6-high', text: 'hi', stickyKey: 'k:3p' })
  assert.equal(res.account_id, 'env-3p-2')
  assert.equal(switchFailures.length, 1)
  assert.equal(switchFailures[0].error_class, 'quota_exhausted')
  assert.equal(switchFailures[0].cooldown_scope, 'group:3p')
})

test('Worker cooldown fast-fail marks localError, stays failoverable, and gemini.official_passthrough=false forces standardized IR conversion', async () => {
  const { mapCragWorkerError } = await import('../../src/lib/gemini/direct-client.mjs')
  const { parseInboundToGemini, buildGeminiRequest } = await import('../../src/lib/protocol/gemini-convert.mjs')
  const cdMsg =
    'account env-cd-1 is in active quota_exhausted cooldown for model gemini-4-hydrogen-medium (consecutive=1, retry_after=669s)'
  const mappedCd = mapCragWorkerError(429, {
    code: 'gemini_quota_exhausted',
    upstream_status: 429,
    failoverable: true,
    error: cdMsg,
  })
  assert.equal(mappedCd.cooldownFastFail, true)
  assert.equal(mappedCd.localError, true)
  assert.equal(mappedCd.failoverable, true)
  assert.equal(mappedCd.tripCircuit, false)

  const cdPolicy = classifyGeminiFailure(mappedCd, {
    attemptUpstreamStatus: 429,
    model: 'gemini-4-hydrogen-medium',
    now: 1_700_000_000_000,
  })
  assert.equal(cdPolicy.action, 'continue')
  assert.equal(cdPolicy.failoverable, true)
  assert.equal(cdPolicy.exemptAttemptError, true)
  assert.equal(cdPolicy.circuit, false)

  // Verify panel toggle gemini.official_passthrough=false (and google.gemini.mode='convert')
  // routes native Gemini inbound through targetBodyFor instead of raw prepareDirectNativeTurnBody passthrough.
  const rawConsecutiveUser = {
    contents: [
      { role: 'user', parts: [{ text: 'first' }] },
      { parts: [{ text: 'second omitted role' }] },
      { role: 'user', parts: [{ text: 'third' }] },
    ],
  }
  const runWithRouting = async (geminiCfg) => {
    const sentBodies = []
    let targetBodyCalls = 0
    const env = makeEnv('env-pt-1', {
      capabilities: ['streaming', 'multi_turn', 'generation_config', 'internal_gemini_wire_v1'],
      models: ['gemini-4-hydrogen-medium'],
    })
    const directClient = {
      async resolveTarget() {
        return {
          socketPath: '/tmp/fake-craggemini.sock',
          messagePath: '/internal/v1/messages',
          protocolCapabilities: { internal_wire_protocols: ['gemini'] },
          capabilities: ['internal_gemini_wire_v1'],
        }
      },
      async openDirectStream(_target, { bodyObj, wireProtocol }) {
        sentBodies.push({ bodyObj, wireProtocol })
        return { ok: true, res: okSse('ok') }
      },
      invalidate() {},
    }
    const scheduler = createGeminiScheduler({
      schedulerRuntime: makeMockGeminiRuntime(),
      directClient,
      rateLimitRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      getRoutingConfig: () => ({ gemini: geminiCfg }),
      callHost: async (op) => (op === 'list' ? { payload_state: 'installed', environments: [env] } : env),
      callHostStream: async () => okSse('ok'),
    })
    const parsed = parseInboundToGemini('gemini', rawConsecutiveUser, {
      routeModel: 'gemini-4-hydrogen-medium',
      routeStream: false,
    })
    const turn = await scheduler.stream({
      model: 'gemini-4-hydrogen-medium',
      inboundProtocol: 'gemini',
      rawInboundBody: rawConsecutiveUser,
      parsedIr: parsed,
      wantStream: false,
      targetBodyFor: (target, meta) => {
        targetBodyCalls += 1
        return buildGeminiRequest({ ...parsed, model: meta?.upstreamModel || parsed.model }, { target })
      },
      onEvent() {},
    })
    return { sentBodies, targetBodyCalls, turn }
  }

  const nativeOn = await runWithRouting({ official_passthrough: true })
  assert.equal(nativeOn.targetBodyCalls, 0, 'official_passthrough=true keeps native Gemini wire passthrough')
  assert.equal(nativeOn.sentBodies[0].bodyObj.contents.length, 3)

  const nativeOff = await runWithRouting({ official_passthrough: false })
  assert.equal(nativeOff.targetBodyCalls, 1, 'official_passthrough=false must invoke standardized IR converter')
  assert.equal(nativeOff.sentBodies[0].bodyObj.contents.length, 1, 'consecutive user turns merged into single turn')
  assert.equal(nativeOff.sentBodies[0].bodyObj.contents[0].role, 'user')
  assert.equal(
    nativeOff.turn.prompt_normalization,
    undefined,
    'IR convert path must not return unused passthrough canonicalized.report',
  )

  const modeConvert = await runWithRouting({
    official_passthrough: true,
    protocols: { 'google.gemini': { enabled: true, mode: 'convert' } },
  })
  assert.equal(modeConvert.targetBodyCalls, 1, 'google.gemini.mode=convert must invoke standardized IR converter')
  assert.equal(modeConvert.sentBodies[0].bodyObj.contents.length, 1)
  assert.equal(modeConvert.turn.prompt_normalization, undefined)
})

test('Gemini public handler never bans sessions on local switchNode quota exhaustion, worker cooldown fast-fail, or Individual quota reached; genuine 429 still bans and >8KB systemInstruction avoids gemfp collision', async () => {
  const { createHash } = await import('node:crypto')
  const { EventEmitter } = await import('node:events')
  const {
    GEMINI_429_BLOCK_MESSAGE,
    GEMINI_429_REFUSAL_REASON,
    deriveGeminiStatelessSessionId,
    isGeminiResourceExhausted429,
    isGeminiUpstream429,
  } = await import('../../src/lib/core/refusal-guard.mjs')

  // Include env-c3 as authorized-but-cooled-in-scheduler (multi-account pool topology:
  // env-c1=403, env-c2=502, env-c3=quota_exhausted in Rust scheduler) so switchNode IS invoked.
  const envs = ['env-c1', 'env-c2', 'env-c3'].map((id) =>
    makeEnv(id, {
      capabilities: ['streaming', 'multi_turn', 'generation_config'],
      models: ['gemini-4-hydrogen-medium'],
    }),
  )
  const bans = new Map()
  const devices = {
    findBan({ principal, sessionId }) {
      return (sessionId && bans.get(`${principal}:${sessionId}`)) || null
    },
    blockSession(identity, { requestId, reason, ttlMs, now = Date.now() }) {
      const row = {
        device_id: `sess:${identity.sessionId}`,
        subject_kind: 'session',
        identity_value: identity.sessionId,
        session_id: identity.sessionId,
        source_request_id: requestId,
        reason,
        first_seen_at: new Date(now).toISOString(),
        last_seen_at: new Date(now).toISOString(),
        expires_at: new Date(now + ttlMs).toISOString(),
        hit_count: 0,
      }
      bans.set(`${identity.principal}:${identity.sessionId}`, row)
      return row
    },
  }
  const guards = { list: () => [], find: () => null, match: () => null }
  const sessions = { get: () => null, find: () => null, block: () => null }
  const settingMap = {
    refusal_guard_enabled: true,
    refusal_device_block_enabled: true,
    refusal_session_block_enabled: true,
    risk_audit_policy: {
      ban_steps: [10, 10, 0],
      blocked_tools: [],
      block_system_prompt_rewrite: true,
      upstream_policy_phrases: [],
      downgrade_pool: '',
      downgrade_endpoint: '',
      downgrade_model: '',
      route_margin: 0.15,
      model_margin: 0.05,
    },
  }
  const settings = { get: (k) => settingMap[k] }

  let scenario = '403_502_switch_quota'
  let leaseSeq = 0
  let switchQuotaThrown = 0
  const attempted = []
  const attemptErrors = []
  const pickNextEnv = (excludeNodes = []) => {
    const excluded = new Set(excludeNodes || [])
    return envs.find((e) => e.id !== 'env-c3' && !excluded.has(`gemini_env:${e.id}`)) || null
  }
  const runtime = {
    async syncNodes() {},
    async acquireNode(params = {}) {
      const env = pickNextEnv(params.excludeNodes)
      if (!env) {
        throw new SchedulerApiError({
          status: 429,
          code: 'gemini_quota_exhausted',
          message: 'All authorized accounts for this model have exhausted their quota.',
        })
      }
      return {
        lease_id: `lease-${env.id}-${++leaseSeq}`,
        lease_ttl_ms: 30_000,
        selected_node: { node_key: `gemini_env:${env.id}`, node_id: env.id, node_type: 'gemini_env' },
        selection_reason: 'tier_rank',
        attempt_no: params.attemptNo || 1,
      }
    },
    async switchNode(payload = {}) {
      const env = pickNextEnv(payload.next_attempt?.excludeNodes)
      if (env) {
        return {
          lease_id: `lease-${env.id}-${++leaseSeq}`,
          lease_ttl_ms: 30_000,
          selected_node: { node_key: `gemini_env:${env.id}`, node_id: env.id, node_type: 'gemini_env' },
          selection_reason: 'failover',
          attempt_no: payload.next_attempt?.attemptNo || 2,
        }
      }
      switchQuotaThrown += 1
      throw new SchedulerApiError({
        status: 429,
        code: 'gemini_quota_exhausted',
        message: 'All authorized accounts for this model have exhausted their quota.',
      })
    },
    async releaseLease() {},
    async commitLease() {},
    async heartbeatLease() {},
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    rateLimitRetryDelayMs: 0,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      attempted.push(payload.id)
      if (scenario === '403_502_switch_quota') {
        if (payload.id === 'env-c1') {
          return sseResponse(
            [
              JSON.stringify({
                code: 'gemini_account_verification_required',
                message: 'Verify your account to continue.',
                upstream_status: 403,
              }),
            ],
            { statusCode: 403, contentType: 'application/json' },
          )
        }
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_inference_failed',
              message: 'Authentication expired. Please log back in.',
              upstream_status: 502,
            }),
          ],
          { statusCode: 502, contentType: 'application/json' },
        )
      }
      if (scenario === 'cooldown_fast_fail_then_ok' && payload.id === 'env-c1') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_quota_exhausted',
              message:
                'account env-c1 is in active quota_exhausted cooldown for model gemini-4-hydrogen-medium (consecutive=1, retry_after=669s)',
              upstream_status: 429,
              failoverable: true,
              upstream: { http_status: 429, grpc_status: 'RESOURCE_EXHAUSTED', reason: 'QUOTA_EXHAUSTED' },
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (scenario === 'all_cooldown_fast_fail') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_quota_exhausted',
              message: `account ${payload.id} is in active quota_exhausted cooldown for model gemini-4-hydrogen-medium (consecutive=1, retry_after=669s)`,
              upstream_status: 429,
              failoverable: true,
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (scenario === 'all_individual_quota') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_quota_exhausted',
              message:
                'Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 157h21m10s.',
              upstream_status: 429,
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      if (scenario === 'real_google_429') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_quota_exhausted',
              message: 'Resource has been exhausted (e.g. check quota).',
              upstream_status: 429,
              upstream_reason: 'RESOURCE_EXHAUSTED',
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        )
      }
      return okSse('OK')
    },
    getRoutingConfig: () => ({
      gemini: { failover: { max_account_switches: 3, quota_cooldown_ms: 60_000 } },
    }),
  })
  scheduler.setLifecycleTracker({
    recordAttemptError(ev) {
      attemptErrors.push(ev)
    },
  })

  const makeRes = () => ({
    statusCode: 0,
    headers: {},
    body: null,
    headersSent: false,
    writableEnded: false,
    setHeader(k, v) {
      this.headers[String(k).toLowerCase()] = v
    },
    writeHead(code, hdrs = {}) {
      this.statusCode = code
      this.headersSent = true
      for (const [k, v] of Object.entries(hdrs)) this.headers[String(k).toLowerCase()] = v
    },
    write() {},
    end() {
      this.writableEnded = true
    },
    on() {},
    once() {},
    off() {},
  })
  const respondJson = (res, statusCode, payload) => {
    res.statusCode = statusCode
    res.body = payload
    res.headersSent = true
    res.writableEnded = true
    return res
  }
  const handler = createGeminiPublicHandler({
    json: respondJson,
    readBody: async (r) => r.body,
    scheduler,
    settings,
    refusalGuards: guards,
    refusalDevices: devices,
    refusalSessions: sessions,
  })
  const makeReq = (body, apiKeyId = 'key-multi-account-bare') =>
    Object.assign(new EventEmitter(), {
      method: 'POST',
      url: '/v1beta/models/gemini-4-hydrogen-medium:generateContent',
      headers: { 'user-agent': 'Go-http-client/1.1' },
      body,
      apiKeyKind: 'managed',
      apiKeyRecord: { id: apiKeyId, group_type: 'gemini', group_id: 1 },
    })

  // 1. Failover exhaustion: 403 -> failover to env-c2 -> 502 -> switchNode sees env-c3 cooled & throws local gemini_quota_exhausted
  const simpleBody = { contents: [{ role: 'user', parts: [{ text: 'Reply with OK.' }] }] }
  const r1 = makeRes()
  await handler(makeReq(simpleBody), r1)
  assert.deepEqual(attempted, ['env-c1', 'env-c2'])
  assert.equal(switchQuotaThrown, 1, 'must exercise switchNode local gemini_quota_exhausted path')
  assert.equal(r1.statusCode, 429, 'local switchNode quota exhaustion must return 429, not 400 refusal_guard')
  assert.notEqual(r1.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
  assert.equal(bans.size, 0, 'local switchNode quota exhaustion must never record a 10m session ban')

  // Follow-up succeeds once healthy (was not falsely banned).
  scenario = 'ok'
  const r1Retry = makeRes()
  await handler(makeReq(simpleBody), r1Retry)
  assert.equal(r1Retry.statusCode, 200)

  // 2. Worker local cooldown fast-fail fails over to env-c2 and succeeds without attempt error or ban.
  attempted.length = 0
  attemptErrors.length = 0
  scenario = 'cooldown_fast_fail_then_ok'
  const r2 = makeRes()
  await handler(makeReq({ contents: [{ role: 'user', parts: [{ text: 'Cooldown failover test' }] }] }), r2)
  assert.equal(r2.statusCode, 200)
  assert.deepEqual(attempted, ['env-c1', 'env-c2'])
  assert.equal(attemptErrors.length, 0, 'worker cooldown fast-fail must not increment attempt errors')
  assert.equal(bans.size, 0)

  // 3. All accounts in local worker cooldown -> 429, zero session ban.
  attempted.length = 0
  scenario = 'all_cooldown_fast_fail'
  const r3 = makeRes()
  await handler(makeReq({ contents: [{ role: 'user', parts: [{ text: 'All cooling down' }] }] }), r3)
  assert.equal(r3.statusCode, 429)
  assert.notEqual(r3.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
  assert.equal(bans.size, 0)

  // 4. All accounts return Individual quota reached -> 429, zero session ban.
  attempted.length = 0
  scenario = 'all_individual_quota'
  const r4 = makeRes()
  await handler(makeReq({ contents: [{ role: 'user', parts: [{ text: 'All individual quota' }] }] }), r4)
  assert.equal(r4.statusCode, 429)
  assert.notEqual(r4.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
  assert.equal(bans.size, 0)

  // 5a. Genuine Google upstream 429 with default policy (refusal_gemini_429_block_enabled unset -> false):
  //     passes through 429 and records 0 session bans.
  attempted.length = 0
  scenario = 'real_google_429'
  const r5Default = makeRes()
  await handler(
    makeReq({ contents: [{ role: 'user', parts: [{ text: 'Genuine upstream 429 prompt default off' }] }] }),
    r5Default,
  )
  assert.deepEqual(attempted, ['env-c1'])
  assert.equal(r5Default.statusCode, 429)
  assert.notEqual(r5Default.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
  assert.equal(bans.size, 0)

  // 5b. Genuine Google upstream 429 with explicit opt-in (refusal_gemini_429_block_enabled=true):
  //     stops on 1 attempt and writes 10m ban.
  settingMap.refusal_gemini_429_block_enabled = true
  attempted.length = 0
  scenario = 'real_google_429'
  const r5 = makeRes()
  await handler(makeReq({ contents: [{ role: 'user', parts: [{ text: 'Genuine upstream 429 prompt' }] }] }), r5)
  assert.deepEqual(attempted, ['env-c1'])
  assert.equal(r5.statusCode, 400)
  assert.equal(r5.headers['x-should-retry'], 'false')
  assert.equal(r5.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
  assert.equal(bans.size, 1)
  assert.equal([...bans.values()][0].reason, GEMINI_429_REFUSAL_REASON)

  // Direct isGeminiUpstream429 unit matrix
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: { error: { code: 'gemini_quota_exhausted', message: 'Individual quota reached. Resets in 157h21m10s.' } },
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      cooldownFastFail: true,
      body: { error: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' } },
    }),
    false,
  )

  // 6. >8192-char shared systemInstruction must preserve c0/c1 so distinct users do not collide onto one gemfp_*.
  const sharedBigSystem = `${'alpha beta '.repeat(186)}${'x'.repeat(10_000)}`
  const userABody = {
    systemInstruction: { parts: [{ text: sharedBigSystem }] },
    contents: [
      { role: 'user', parts: [{ text: 'User A distinct first question about Rust borrow checker' }] },
      { role: 'model', parts: [{ text: 'Sure, let us look at lifetimes.' }] },
      { role: 'user', parts: [{ text: 'Turn 3 variant A1' }] },
    ],
  }
  const userATailMutated = {
    ...userABody,
    contents: [
      userABody.contents[0],
      userABody.contents[1],
      { role: 'user', parts: [{ text: 'Turn 3 completely changed' }] },
    ],
  }
  const userBBody = {
    systemInstruction: { parts: [{ text: sharedBigSystem }] },
    contents: [{ role: 'user', parts: [{ text: 'User B distinct first question about SQL indexes' }] }],
  }
  const sidA1 = deriveGeminiStatelessSessionId({ inbound: userABody, apiKeyId: 'ak-shared', model: 'gemini-4' })
  const sidA2 = deriveGeminiStatelessSessionId({ inbound: userATailMutated, apiKeyId: 'ak-shared', model: 'gemini-4' })
  const sidB = deriveGeminiStatelessSessionId({ inbound: userBBody, apiKeyId: 'ak-shared', model: 'gemini-4' })
  assert.equal(sidA1, 'gemfp_99879b7aa5a5c9ff73ec8412')
  assert.equal(sidB, 'gemfp_2599cfa48fa9b8d18e16b332')
  assert.equal(sidA1, sidA2, 'mutating turn 3 must preserve stateless gemfp_* fingerprint')
  assert.notEqual(sidA1, sidB, 'distinct users sharing >8KB systemInstruction must get distinct gemfp_* IDs')

  // Unused prefix budget redistributes back to `sys:` so distinct tenants differing after char 2048
  // with identical short openers ("hi") still get distinct `gemfp_*` IDs (byte-identical with Rust).
  const sidDiffA = deriveGeminiStatelessSessionId({
    inbound: {
      systemInstruction: { parts: [{ text: `${'shared '.repeat(400)}TENANT_A_SECRET${' pad'.repeat(2000)}` }] },
      contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
    },
    apiKeyId: 'ak-s',
    model: 'gemini-4',
  })
  const sidDiffB = deriveGeminiStatelessSessionId({
    inbound: {
      systemInstruction: { parts: [{ text: `${'shared '.repeat(400)}TENANT_B_SECRET${' pad'.repeat(2000)}` }] },
      contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
    },
    apiKeyId: 'ak-s',
    model: 'gemini-4',
  })
  assert.equal(sidDiffA, 'gemfp_da69e345391c6b199e813c74')
  assert.equal(sidDiffB, 'gemfp_a083e7511f56d18cd3fa24b6')
  assert.notEqual(sidDiffA, sidDiffB)

  // Astral emojis, dual sys keys, whitespace-only role defaulting to `user`, and trailing `\` parity with Rust.
  assert.equal(
    deriveGeminiStatelessSessionId({
      inbound: {
        systemInstruction: { parts: [{ text: `${'🚀🔥 '.repeat(700)}${'z'.repeat(9000)}` }] },
        system_instruction: { parts: [{ text: `second sys ${'a'.repeat(2000)}` }] },
        contents: [
          { role: '   ', parts: [{ text: 'user blank role 🚀' }] },
          { role: 'model', parts: [{ text: 'model reply \\' }] },
        ],
      },
      apiKeyId: 'ak-e',
      model: 'gemini-4',
    }),
    'gemfp_f96b7de4a3531923f259772b',
  )
  assert.equal(
    deriveGeminiStatelessSessionId({
      inbound: {
        systemInstruction: { parts: [{ text: `${'a'.repeat(2043)}\\${'b'.repeat(8000)}` }] },
        contents: [{ role: 'user', parts: [{ text: 'hello world' }] }],
      },
      apiKeyId: 'ak-b',
      model: 'gemini-4',
    }),
    'gemfp_151dfaaa9c89b0a23429363c',
  )

  for (const localCode of [
    'gemini_pool_overloaded',
    'gemini_no_account',
    'pool_exhausted',
    'session_queue_timeout',
    'cooldown_fast_fail',
  ]) {
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        body: { error: { code: localCode, message: 'busy' } },
      }),
      false,
      `local code ${localCode} must never be classified as Google upstream 429`,
    )
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        body: { code: localCode, error: 'busy', status: 429 },
      }),
      false,
      `RawEnvelope top-level code ${localCode} must never be classified as Google upstream 429`,
    )
  }

  // RawEnvelope string `body.error`, JSON string `body`, and `cooldown_fast_fail: true` (top-level & nested).
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: { code: 'gemini_quota_exhausted', error: 'Individual quota reached. Resets in 157h.', status: 429 },
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: {
        code: 'gemini_quota_exhausted',
        error: 'account genv-1 is in active quota_exhausted cooldown for model gemini-4',
        status: 429,
      },
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: { code: 'gemini_quota_exhausted', cooldown_fast_fail: true, error: 'cooling down', status: 429 },
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: { error: { code: 'gemini_quota_exhausted', cooldown_fast_fail: true, message: 'cooling down' } },
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: JSON.stringify({ code: 'cooldown_fast_fail', error: 'cooling down', status: 429 }),
    }),
    false,
  )
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: JSON.stringify({ code: 'gemini_quota_exhausted', cooldown_fast_fail: true, error: 'cooling down' }),
    }),
    false,
  )
  const rawEnvelopeReal429 = {
    ok: false,
    status: 429,
    upstreamStatus: 429,
    upstreamExecutions: 1,
    body: {
      code: 'gemini_quota_exhausted',
      error: 'Resource has been exhausted (e.g. check quota).',
      status: 429,
    },
  }
  assert.equal(isGeminiUpstream429(rawEnvelopeReal429), true)
  assert.equal(isGeminiResourceExhausted429(rawEnvelopeReal429), true)
  assert.equal(
    isGeminiUpstream429({
      ok: false,
      status: 429,
      upstreamStatus: 429,
      upstreamExecutions: 1,
      body: {
        error: {
          code: 429,
          status: 'RESOURCE_EXHAUSTED',
          message: 'Resource has been exhausted; quoted "cooldown_fast_fail":true and "code":"cooldown_fast_fail"',
        },
      },
    }),
    true,
  )

  // Code-only `cooldown_fast_fail` end-to-end through extractCragErrorFields -> mapCragWorkerError -> classifyGeminiFailure -> isGeminiUpstream429.
  {
    const codeOnlyPayload = { code: 'cooldown_fast_fail', error: 'cooling down', status: 429 }
    assert.equal(extractCragErrorFields(codeOnlyPayload).cooldownFastFail, true)
    const mapped = mapCragWorkerError(429, codeOnlyPayload)
    assert.equal(mapped.cooldownFastFail, true)
    assert.equal(mapped.localError, true)
    assert.equal(mapped.failoverable, true)
    assert.equal(mapped.workerCode, 'cooldown_fast_fail')
    const classified = classifyGeminiFailure(mapped, { model: 'gemini-2.5-pro' })
    assert.equal(classified.action, 'continue')
    assert.equal(classified.failoverable, true)
    assert.equal(classified.exemptAttemptError, true)
    const directCodeFailure = classifyGeminiFailure(
      { code: 'gemini_quota_exhausted', workerCode: 'cooldown_fast_fail', upstreamStatus: 429, message: 'cooling' },
      { model: 'gemini-2.5-pro' },
    )
    assert.equal(directCodeFailure.action, 'continue')
    assert.equal(directCodeFailure.failoverable, true)
    assert.equal(directCodeFailure.exemptAttemptError, true)
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        workerCode: 'cooldown_fast_fail',
        body: { error: { code: 'gemini_quota_exhausted', message: 'cooling down' } },
      }),
      false,
    )
    // Non-cooldown local 429 code preserved on `workerCode` by mapCragWorkerError must also be exempt.
    const poolMapped = mapCragWorkerError(429, { code: 'gemini_pool_overloaded', error: 'busy', status: 429 })
    assert.equal(poolMapped.workerCode, 'gemini_pool_overloaded')
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        workerCode: poolMapped.workerCode,
        body: { error: { code: poolMapped.code, message: poolMapped.message } },
      }),
      false,
    )
    // Gemini REST array error envelope, truncated >64 KiB JSON flag, and object-vs-string body parity.
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        body: JSON.stringify([{ code: 'cooldown_fast_fail', error: 'cooling down' }]),
      }),
      false,
    )
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        body: `{"cooldown_fast_fail":true,"pad":"${'a'.repeat(70_000)}`,
      }),
      false,
    )
    assert.equal(
      isGeminiUpstream429({
        ok: false,
        status: 429,
        upstreamStatus: 429,
        upstreamExecutions: 1,
        body: 'Resource has been exhausted; quoted "cooldown_fast_fail":true',
      }),
      true,
    )
    const objWithExtra = {
      error: { code: 429, message: 'Resource has been exhausted' },
      extra: 'Individual quota reached',
    }
    assert.equal(isGeminiUpstream429({ ok: false, status: 429, body: objWithExtra }), true)
    assert.equal(isGeminiUpstream429({ ok: false, status: 429, body: JSON.stringify(objWithExtra) }), true)
  }

  // 7. reacquireForSameAccountRetry pool_exhausted after HTTP 429 duplicate_request must return 429 with 0 bans.
  {
    const localBans = new Map()
    const localDevices = {
      findBan({ principal, sessionId }) {
        return (sessionId && localBans.get(`${principal}:${sessionId}`)) || null
      },
      blockSession(identity, { requestId, reason, ttlMs }) {
        const row = {
          session_id: identity.sessionId,
          reason,
          source_request_id: requestId,
          expires_at: new Date(Date.now() + ttlMs).toISOString(),
        }
        localBans.set(`${identity.principal}:${identity.sessionId}`, row)
        return row
      },
    }
    let acq = 0
    const singleEnv = [
      makeEnv('env-reacq-1', {
        capabilities: ['streaming', 'multi_turn', 'generation_config'],
        models: ['gemini-4-hydrogen-medium'],
      }),
    ]
    const reacqScheduler = createGeminiScheduler({
      schedulerRuntime: {
        async syncNodes() {},
        async acquireNode() {
          acq += 1
          if (acq === 1) {
            return {
              lease_id: 'lease-r1',
              lease_ttl_ms: 30_000,
              selected_node: { node_key: 'gemini_env:env-reacq-1', node_id: 'env-reacq-1', node_type: 'gemini_env' },
              attempt_no: 1,
            }
          }
          throw new SchedulerApiError({
            status: 429,
            code: 'pool_exhausted',
            message: 'all slots busy',
            retryAfterSec: 5,
          })
        },
        async releaseLease() {},
        async commitLease() {},
        async heartbeatLease() {},
      },
      rateLimitRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op) => (op === 'list' ? { payload_state: 'installed', environments: singleEnv } : singleEnv[0]),
      callHostStream: async () =>
        sseResponse(
          [
            JSON.stringify({
              code: 'gemini_session_conflict',
              worker_code: 'duplicate_request',
              message: 'duplicate request',
            }),
          ],
          { statusCode: 429, contentType: 'application/json' },
        ),
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 3, quota_cooldown_ms: 60_000 } } }),
    })
    const reacqHandler = createGeminiPublicHandler({
      json: respondJson,
      readBody: async (r) => r.body,
      scheduler: reacqScheduler,
      settings,
      refusalGuards: guards,
      refusalDevices: localDevices,
      refusalSessions: sessions,
    })
    const rReacq = makeRes()
    await reacqHandler(
      makeReq({ contents: [{ role: 'user', parts: [{ text: 'reacquire pool overload' }] }] }, 'ak-reacq'),
      rReacq,
    )
    assert.equal(acq, 2, 'must exercise reacquireForSameAccountRetry path')
    assert.equal(rReacq.statusCode, 429)
    assert.equal(localBans.size, 0, 'local gemini_pool_overloaded must never write a 10m session ban')
  }

  // 8. >=100KB request hitting resource_exhausted worker cooldown_fast_fail on 2 accounts must NOT trigger repeatRateLimitGuard quarantine.
  {
    const threeEnvs = ['env-q1', 'env-q2', 'env-q3'].map((id) =>
      makeEnv(id, {
        capabilities: ['streaming', 'multi_turn', 'generation_config'],
        models: ['gemini-4-hydrogen-medium'],
      }),
    )
    let qSeq = 0
    const qPick = (ex = []) => threeEnvs.find((e) => !ex.includes(`gemini_env:${e.id}`)) || null
    const qHits = []
    const qScheduler = createGeminiScheduler({
      schedulerRuntime: {
        async syncNodes() {},
        async acquireNode(p = {}) {
          const e = qPick(p.excludeNodes)
          return {
            lease_id: `ql-${++qSeq}`,
            lease_ttl_ms: 30_000,
            selected_node: { node_key: `gemini_env:${e.id}`, node_id: e.id, node_type: 'gemini_env' },
            attempt_no: 1,
          }
        },
        async switchNode(p = {}) {
          const e = qPick(p.next_attempt?.excludeNodes)
          if (!e) throw new SchedulerApiError({ status: 429, code: 'gemini_quota_exhausted', message: 'exhausted' })
          return {
            lease_id: `ql-${++qSeq}`,
            lease_ttl_ms: 30_000,
            selected_node: { node_key: `gemini_env:${e.id}`, node_id: e.id, node_type: 'gemini_env' },
            attempt_no: 2,
          }
        },
        async releaseLease() {},
        async commitLease() {},
        async heartbeatLease() {},
      },
      rateLimitRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, p) =>
        op === 'list' ? { payload_state: 'installed', environments: threeEnvs } : threeEnvs.find((e) => e.id === p.id),
      callHostStream: async (_op, p) => {
        qHits.push(p.id)
        if (p.id !== 'env-q3') {
          return sseResponse(
            [
              JSON.stringify({
                code: 'gemini_quota_exhausted',
                upstream_status: 429,
                failoverable: true,
                message: `account ${p.id} is in active resource_exhausted cooldown for model gemini-4-hydrogen-medium (consecutive=1, retry_after=120s)`,
                upstream: {
                  http_status: 429,
                  grpc_status: 'RESOURCE_EXHAUSTED',
                  reason: 'RESOURCE_EXHAUSTED',
                  retry_after_ms: 120_000,
                },
              }),
            ],
            { statusCode: 429, contentType: 'application/json' },
          )
        }
        return okSse('OK_Q3')
      },
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 3, quota_cooldown_ms: 60_000 } } }),
    })
    const qHandler = createGeminiPublicHandler({
      json: respondJson,
      readBody: async (r) => r.body,
      scheduler: qScheduler,
    })
    const bigReqBody = { contents: [{ role: 'user', parts: [{ text: 'x'.repeat(120_000) }] }] }
    const rq1 = makeRes()
    await qHandler(makeReq(bigReqBody, 'ak-q'), rq1)
    assert.equal(rq1.statusCode, 200, 'must fail over through env-q1 and env-q2 to healthy env-q3')
    assert.deepEqual(qHits, ['env-q1', 'env-q2', 'env-q3'])
  }

  const shortSid = deriveGeminiStatelessSessionId({
    inbound: {
      systemInstruction: { parts: [{ text: 'be concise' }] },
      contents: [
        { role: 'user', parts: [{ text: 'hello' }] },
        { role: 'model', parts: [{ text: 'hi' }] },
      ],
    },
    apiKeyId: 'ak-1',
    model: 'models/gemini-2.5-pro',
  })
  const expectedShort = `gemfp_${createHash('sha256')
    .update(JSON.stringify(['ak-1', 'gemini', 'sys:be concise c0:user:hello c1:model:hi']))
    .digest('hex')
    .slice(0, 24)}`
  assert.equal(shortSid, expectedShort)
})

test('Google account states: online 200, 403 VALIDATION_REQUIRED with link & auto-recovery, and 403 TOS_VIOLATION ban with appeal link', async () => {
  const slotPrefs = createGeminiSlotPrefs()
  const telemetryPushes = []
  const envOk = makeEnv('gem-ok-200', {
    account: {
      state: 'ok',
      email: 'ok200@gmail.com',
      checked_at: '2026-12-07T00:00:00Z',
      quotas: [],
      quota_groups: [],
    },
  })
  const envVerify = makeEnv('gem-verify-403', {
    account: {
      state: 'ok',
      email: 'verify@gmail.com',
      checked_at: '2026-12-07T00:00:00Z',
      quotas: [],
      quota_groups: [],
    },
  })
  const envTos = makeEnv('gem-tos-403', {
    account: { state: 'ok', email: 'tos@gmail.com', checked_at: '2026-12-07T00:00:00Z', quotas: [], quota_groups: [] },
  })
  const envs = [envVerify, envTos, envOk]
  const attemptedIds = []

  const runtime = makeMockGeminiRuntime()
  const origAcquire = runtime.acquireNode.bind(runtime)
  runtime.acquireNode = async (params) => {
    if (params?.preferredNodeKey && (params.allowedNodeKeys || []).includes(params.preferredNodeKey)) {
      return origAcquire({ ...params, allowedNodeKeys: [params.preferredNodeKey] })
    }
    return origAcquire(params)
  }
  const origPush = typeof runtime.pushTelemetryNow === 'function' ? runtime.pushTelemetryNow.bind(runtime) : null
  runtime.pushTelemetryNow = async (...args) => {
    telemetryPushes.push(args)
    return origPush ? origPush(...args) : undefined
  }
  const origEnqueue = typeof runtime.enqueueTelemetry === 'function' ? runtime.enqueueTelemetry.bind(runtime) : null
  runtime.enqueueTelemetry = (...args) => {
    if (origEnqueue) return origEnqueue(...args)
  }

  let verifyRecovered = false
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    slotPrefs,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      attemptedIds.push(payload.id)
      if (payload.id === 'gem-verify-403' && !verifyRecovered) {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_verification_required',
              upstream_status: 403,
              upstream_reason: 'VALIDATION_REQUIRED',
              validation_url: 'https://accounts.google.com/v3/signin/challenge?id=abc123',
              message: 'Verify your account in browser',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      if (payload.id === 'gem-tos-403') {
        return sseResponse(
          [
            JSON.stringify({
              code: 'gemini_account_ineligible',
              upstream_status: 403,
              upstream_reason: 'TOS_VIOLATION',
              appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
              message:
                'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)',
            }),
          ],
          { statusCode: 403, contentType: 'application/json' },
        )
      }
      return okSse('ok-200')
    },
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  const handler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.statusCode = status
      res.body = data
    },
    readBody: async (req) => req.body || {},
    proxyPool: () => ({
      snapshot: () => ({
        proxies: [
          { id: 'px-gem-ok-200', enabled: true, status: 'ok' },
          { id: 'px-gem-verify-403', enabled: true, status: 'ok' },
          { id: 'px-gem-tos-403', enabled: true, status: 'ok' },
        ],
      }),
      getProxyByIdWithAuth: () => ({ id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' }),
    }),
    geminiSlotPrefs: slotPrefs,
    geminiScheduler: scheduler,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
  })

  const fetchEnvs = async () => {
    const res = { statusCode: 0, body: null, setHeader() {} }
    await handler(
      { method: 'GET', url: '/api/panel/gemini', panelRole: 'admin', auth: { role: 'admin' } },
      res,
      '/api/panel/gemini',
    )
    assert.equal(res.statusCode, 200)
    return Object.fromEntries(res.body.data.environments.map((e) => [e.id, e]))
  }

  // 1 & 2. Normal request hits gem-verify-403 (403 VALIDATION_REQUIRED) -> fails over to gem-tos-403 (403 TOS_VIOLATION) -> succeeds on gem-ok-200
  const firstRes = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'trigger verify and tos failover',
  })
  assert.equal(firstRes.text, 'ok-200')
  assert.deepEqual(attemptedIds, ['gem-verify-403', 'gem-tos-403', 'gem-ok-200'])

  const verifyPref = slotPrefs.resolved('gem-verify-403')
  assert.equal(verifyPref.unschedulable?.reason, 'verification_required')
  assert.equal(verifyPref.unschedulable?.upstream_reason, 'VALIDATION_REQUIRED')
  assert.equal(verifyPref.unschedulable?.validation_url, 'https://accounts.google.com/v3/signin/challenge?id=abc123')

  const tosPref = slotPrefs.resolved('gem-tos-403')
  assert.equal(tosPref.unschedulable?.reason, 'account_tos_disabled')
  assert.equal(tosPref.unschedulable?.upstream_reason, 'TOS_VIOLATION')
  assert.equal(tosPref.unschedulable?.appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
  assert.ok(telemetryPushes.length >= 2, 'both verification_required and TOS ban must push immediate telemetry')

  // Next normal request MUST NOT call gem-verify-403 or gem-tos-403 (不可调用)
  attemptedIds.length = 0
  const secondRes = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'subsequent call must skip blocked accounts',
  })
  assert.equal(secondRes.text, 'ok-200')
  assert.deepEqual(attemptedIds, ['gem-ok-200'])

  // 3. Panel / AFO environmentView emits exact statuses, schedulable flags, and sanitized links
  const byId = await fetchEnvs()
  assert.equal(byId['gem-ok-200'].status, 'ready')
  assert.equal(byId['gem-ok-200'].google_account_status, 'online')
  assert.equal(byId['gem-ok-200'].schedulable, true)
  assert.equal(byId['gem-ok-200'].availability_state, 'available')
  assert.equal(byId['gem-ok-200'].validation_url ?? null, null)
  assert.equal(byId['gem-ok-200'].appeal_url ?? null, null)

  assert.equal(byId['gem-verify-403'].status, 'verification_required')
  assert.equal(byId['gem-verify-403'].google_account_status, 'verification_required')
  assert.equal(byId['gem-verify-403'].schedulable, false)
  assert.equal(byId['gem-verify-403'].availability_state, 'unavailable')
  assert.equal(byId['gem-verify-403'].validation_url, 'https://accounts.google.com/v3/signin/challenge?id=abc123')
  assert.equal(
    byId['gem-verify-403'].account?.validation_url,
    'https://accounts.google.com/v3/signin/challenge?id=abc123',
  )
  assert.equal(byId['gem-verify-403'].account?.eligibility, 'verification_required')
  assert.ok(byId['gem-verify-403'].disabled_reason)

  assert.equal(byId['gem-tos-403'].status, 'banned')
  assert.equal(byId['gem-tos-403'].google_account_status, 'banned')
  assert.equal(byId['gem-tos-403'].schedulable, false)
  assert.equal(byId['gem-tos-403'].availability_state, 'unavailable')
  assert.equal(byId['gem-tos-403'].appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
  assert.equal(byId['gem-tos-403'].account?.appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
  assert.match(byId['gem-tos-403'].disabled_reason || '', /TOS_VIOLATION|违反服务条款/)

  // 4. Untrusted validation/appeal URLs are stripped at persistence boundary
  slotPrefs.markUnschedulable('gem-evil-url', 'verification_required', 'bad link', {
    validation_url: 'https://evil.example/phish',
    appeal_url: 'https://evil.example/appeal',
  })
  assert.equal(slotPrefs.resolved('gem-evil-url').unschedulable?.validation_url ?? null, null)
  assert.equal(slotPrefs.resolved('gem-evil-url').unschedulable?.appeal_url ?? null, null)

  // 5. After verification succeeds (200 OK check/inference), verification_required auto-recovers; confirmed TOS ban NEVER auto-recovers
  verifyRecovered = true
  const recOk = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'post verify ok',
    isAdminDiagnostic: true,
    pinNodeKey: 'gemini_env:gem-verify-403',
    strictPin: true,
  })
  assert.equal(recOk.text, 'ok-200')
  assert.equal(slotPrefs.resolved('gem-verify-403').unschedulable, null)

  reconcileGeminiAccountCheck(
    'gem-tos-403',
    { id: 'gem-tos-403', auth_state: 'authorized', account: { state: 'ok', email: 'tos@gmail.com' } },
    { slotPrefs, manual: false },
  )
  assert.equal(slotPrefs.resolved('gem-tos-403').unschedulable?.reason, 'account_tos_disabled')

  const afterRec = await fetchEnvs()
  assert.equal(afterRec['gem-verify-403'].status, 'ready')
  assert.equal(afterRec['gem-verify-403'].google_account_status, 'online')
  assert.equal(afterRec['gem-verify-403'].schedulable, true)
  assert.equal(afterRec['gem-tos-403'].status, 'banned')
  assert.equal(afterRec['gem-tos-403'].schedulable, false)
})

test('updateCachedEnvironments and listEnvironments keep unavailable Google credentials unschedulable across telemetry ticks', async () => {
  const slotPrefs = createGeminiSlotPrefs()
  const envs = [
    makeEnv('gem-ok'),
    { ...makeEnv('gem-disabled'), disabled: true },
    { ...makeEnv('gem-auth-disabled'), auth_state: 'disabled' },
    { ...makeEnv('gem-stopped'), status: 'stopped' },
    { ...makeEnv('gem-reauth'), account: { state: 'reauth_required' } },
    {
      ...makeEnv('gem-client-mismatch'),
      account: { state: 'error', error_code: 'gemini_oauth_client_mismatch', http_status: 503 },
    },
    {
      ...makeEnv('gem-debounced-oauth'),
      account: { state: 'error', error_code: 'gemini_oauth_required', http_status: 401 },
    },
    {
      ...makeEnv('gem-transient-error'),
      account: { state: 'error', error_code: 'gemini_proxy_error', http_status: 502 },
    },
    { ...makeEnv('gem-verify'), account: { state: 'ok', eligibility: 'verification_required' } },
    { ...makeEnv('gem-ineligible'), account: { state: 'ok', eligibility: 'ineligible' } },
  ]
  const pushedTelemetry = []
  const mockRt = {
    invalidateGeminiEnvsCache() {},
    enqueueTelemetry(batch) {
      pushedTelemetry.push(...(batch || []))
    },
    async pushTelemetryNow(batch) {
      if (batch) pushedTelemetry.push(...batch)
    },
    async unrestNode() {},
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: mockRt,
    slotPrefs,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      return {}
    },
    callHostStream: async () => okSse('ok'),
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })

  await scheduler.warmEnvironments()
  const listed = new Map(scheduler.listEnvironments().map((e) => [e.id, e]))

  assert.equal(listed.get('gem-ok').enabled, true)
  assert.equal(listed.get('gem-ok').healthy, true)
  assert.equal(listed.get('gem-ok').schedulable, true)

  assert.equal(listed.get('gem-disabled').enabled, false)
  assert.equal(listed.get('gem-disabled').schedulable, false)
  assert.equal(listed.get('gem-auth-disabled').enabled, false)
  assert.equal(listed.get('gem-auth-disabled').schedulable, false)
  assert.equal(listed.get('gem-stopped').schedulable, false)
  assert.equal(listed.get('gem-reauth').schedulable, false)
  assert.equal(listed.get('gem-client-mismatch').schedulable, false)
  assert.equal(listed.get('gem-client-mismatch').unschedulable_reason, 'oauth_client_mismatch')
  assert.equal(listed.get('gem-debounced-oauth').schedulable, false)
  assert.equal(listed.get('gem-debounced-oauth').unschedulable_reason, 'reauth_required')
  assert.equal(listed.get('gem-transient-error').schedulable, true)
  assert.equal(listed.get('gem-verify').schedulable, false)
  assert.equal(listed.get('gem-ineligible').schedulable, false)

  // Runtime account check fault without writing slotPrefs: listEnvironments() on subsequent
  // 2s telemetry ticks MUST keep schedulable=false (must not resurrect to true).
  scheduler.syncAccountQuotaState('gem-ok', { state: 'reauth_required', eligibility: 'ineligible' })
  const afterFault = new Map(scheduler.listEnvironments().map((e) => [e.id, e]))
  assert.equal(afterFault.get('gem-ok').schedulable, false)
  assert.equal(afterFault.get('gem-ok').unschedulable_reason, 'reauth_required')

  // Clearing restriction restores schedulable=true for healthy env, while still-disabled envs stay false.
  await scheduler.clearRestriction('gem-ok')
  await scheduler.clearRestriction('gem-disabled')
  const afterClear = new Map(scheduler.listEnvironments().map((e) => [e.id, e]))
  assert.equal(afterClear.get('gem-ok').schedulable, true)
  assert.equal(afterClear.get('gem-disabled').schedulable, false)

  // Passive metadata/quota checks (`state: 'ok'`) MUST NEVER unrest permanent bans, TOS-disabled
  // accounts, or active runtime `http_502` cooldowns/sinks, while still allowing recoverable
  // `auth_error` (e.g. post-verification `VALIDATION_REQUIRED`) to recover.
  const passiveUnrestCalls = []
  let passiveLiveNodes = []
  const passiveSched = createGeminiScheduler({
    slotPrefs: createGeminiSlotPrefs(),
    schedulerRuntime: {
      ...makeMockGeminiRuntime(),
      invalidateGeminiEnvsCache() {},
      enqueueTelemetry() {},
      async pushTelemetryNow() {},
      async fetchAuthoritativeLiveSnapshot() {
        return { ok: true, snapshot: { nodes: passiveLiveNodes } }
      },
      async unrestNode(nodeKey, opts) {
        passiveUnrestCalls.push({ nodeKey, opts })
        return { ok: true }
      },
    },
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [makeEnv('gem-tos-ban'), makeEnv('gem-502-cd'), makeEnv('gem-verify-ok')],
        }
      }
      return {}
    },
    callHostStream: async () => okSse('ok'),
    getRoutingConfig: () => ({ gemini: DEFAULT_GEMINI_ROUTING }),
  })
  await passiveSched.warmEnvironments()
  passiveLiveNodes = [
    {
      node_key: 'gemini_env:gem-tos-ban',
      availability_state: 'unavailable',
      unschedulable_reason: 'account_tos_disabled',
      unavailable_reasons: ['permanent_ban'],
      permanent_unschedulable: false,
      cooldown_left_ms: 0,
    },
    {
      node_key: 'gemini_env:gem-502-cd',
      availability_state: 'available',
      permanent_unschedulable: false,
      node_cooldown_reason: 'http_502',
      cooldown_left_ms: 30_000,
      sink_seq: 42,
    },
    {
      node_key: 'gemini_env:gem-verify-ok',
      availability_state: 'unavailable',
      permanent_unschedulable: false,
      node_cooldown_reason: 'auth_error',
      cooldown_left_ms: 60_000,
    },
  ]
  passiveSched.syncAccountQuotaState('gem-tos-ban', { state: 'ok', eligibility: null, quotas: [] })
  passiveSched.syncAccountQuotaState('gem-502-cd', { state: 'ok', eligibility: null, quotas: [] })
  passiveSched.syncAccountQuotaState('gem-verify-ok', { state: 'ok', eligibility: null, quotas: [] })
  await new Promise((r) => setTimeout(r, 20))
  assert.deepEqual(
    passiveUnrestCalls.map((c) => c.nodeKey),
    ['gemini_env:gem-verify-ok'],
    `passive quota check must protect tos/502 while allowing verified auth_error recovery, got ${JSON.stringify(passiveUnrestCalls)}`,
  )
})

test('raw pre-commit local socket resets (ECONNRESET / EPIPE) classify as bridgeDisconnected for cross-account failover without penalizing accounts', async (t) => {
  const resetMapped = localSocketResetFailure(Object.assign(new Error('socket hang up'), { code: 'ECONNRESET' }))
  assert.equal(resetMapped?.status, 502)
  assert.equal(resetMapped?.code, 'gemini_inference_failed')
  assert.equal(resetMapped?.bridgeDisconnected, true)
  assert.equal(resetMapped?.localSocketReset, true)
  assert.equal(resetMapped?.localError, true)
  assert.equal(resetMapped?.workerCode, 'local_socket_reset')

  const classified = classifyGeminiFailure(resetMapped, { attemptUpstreamStatus: null, now: Date.now() })
  assert.equal(classified.scope, 'worker')
  assert.equal(classified.circuit, false)
  assert.equal(shouldTripGeminiCircuit(resetMapped, classified, { attemptUpstreamStatus: null }), false)

  // HTTP errors or worker envelopes carrying status/upstreamStatus/body must NOT be rewritten as local socket resets.
  assert.equal(
    localSocketResetFailure(Object.assign(new Error('upstream 502'), { code: 'ECONNRESET', status: 502 })),
    null,
  )
  assert.equal(
    localSocketResetFailure(Object.assign(new Error('with body'), { code: 'EPIPE', body: { error: 'bad' } })),
    null,
  )

  // 1. Multi-account pool: raw ECONNRESET mid-open before first chunk fails over cleanly to second account without unschedulable/circuit penalty.
  const envs = [makeEnv('env-sock-a'), makeEnv('env-sock-b')]
  const slotPrefs = createGeminiSlotPrefs()
  const pool = new PoolScheduler()
  pool.unitCircuit.configure({ failureThreshold: 1, openMs: 30_000 })
  for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  t.after(() => {
    for (const env of envs) pool.unitCircuit.reset(`gemini:${env.id}`)
  })
  const routing = { gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, { failover: { unschedulable_on_502: true } }) }
  const calls = []

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    slotPrefs,
    poolScheduler: pool,
    stickyRouter: makeMemoryStickyRouter(),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async (_op, payload) => {
      calls.push(payload.id)
      if (payload.id === 'env-sock-a') {
        const broken = new Readable({
          read() {
            this.destroy(Object.assign(new Error('socket hang up'), { code: 'ECONNRESET' }))
          },
        })
        broken.statusCode = 200
        broken.headers = { 'content-type': 'text/event-stream' }
        return broken
      }
      return okSse('recovered after socket reset')
    },
    getRoutingConfig: () => routing,
  })

  const result = await scheduler.complete({
    model: 'gemini-4-neon-high',
    text: 'hello after reset',
    stickyKey: 'k1:sock-reset',
  })
  assert.deepEqual(calls, ['env-sock-a', 'env-sock-b'])
  assert.equal(result.account_id, 'env-sock-b')
  for (const env of envs) {
    assert.equal(slotPrefs.resolved(env.id).unschedulable, null, `${env.id} must stay schedulable`)
    assert.equal(pool.unitCircuit.inspect(`gemini:${env.id}`).ok, true, `${env.id} circuit must stay closed`)
  }

  // 2. Single-account ephemeral turn: raw EPIPE before first chunk retries once on the same account and recovers.
  const soloEnv = [makeEnv('env-sock-solo')]
  let soloCalls = 0
  const soloSched = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    slotPrefs: createGeminiSlotPrefs(),
    poolScheduler: pool,
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: soloEnv }
      if (op === 'get') return soloEnv.find((e) => e.id === payload.id)
      return {}
    },
    callHostStream: async () => {
      soloCalls += 1
      if (soloCalls === 1) {
        const broken = new Readable({
          read() {
            this.destroy(Object.assign(new Error('write EPIPE'), { code: 'EPIPE' }))
          },
        })
        broken.statusCode = 200
        broken.headers = { 'content-type': 'text/event-stream' }
        return broken
      }
      return okSse('solo recovered')
    },
    getRoutingConfig: () => routing,
  })

  const soloRes = await soloSched.stream({
    model: 'gemini-4-neon-high',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'ephemeral ping' }] }] },
    sessionEphemeral: true,
    wantStream: false,
  })
  assert.equal(soloCalls, 2)
  assert.equal(soloRes.account_id, 'env-sock-solo')
})

test('Gemini public route marks zero-token local_tool_drain hops with X-VM2API-Local-Tool-Drain: 1 on SSE and JSON without leaking onto real turns or retries (#3251)', async () => {
  const sseStream = (frames, headers = {}) => {
    const s = Readable.from(frames.map((f) => Buffer.from(f, 'utf8')))
    s.statusCode = 200
    s.headers = { 'content-type': 'text/event-stream', ...headers }
    return s
  }
  const drainMakeRes = () => {
    const res = new EventEmitter()
    res.headers = {}
    res.statusCode = 200
    res.chunks = []
    res.writableEnded = false
    res.headersSent = false
    res.setHeader = (k, v) => {
      res.headers[k.toLowerCase()] = v
    }
    res.removeHeader = (k) => {
      delete res.headers[k.toLowerCase()]
    }
    res.getHeaders = () => ({ ...res.headers })
    res.writeHead = (status, headers = {}) => {
      res.statusCode = status
      res.headersSent = true
      for (const [k, v] of Object.entries(headers)) res.headers[k.toLowerCase()] = v
    }
    res.write = (chunk) => {
      res.headersSent = true
      res.chunks.push(typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8'))
      return true
    }
    res.end = (chunk) => {
      if (chunk) res.write(chunk)
      res.headersSent = true
      res.writableEnded = true
      res.emit('finish')
      res.emit('close')
    }
    res.bodyText = () => res.chunks.join('')
    res.jsonBody = () => JSON.parse(res.bodyText())
    return res
  }
  const drainMakeReq = ({ url, body, headers = {} }) => {
    const req = new EventEmitter()
    req.method = 'POST'
    req.url = url
    req.body = body
    req.headers = headers
    req.socket = { remoteAddress: '127.0.0.1' }
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = { id: 'key-gem-drain', user_id: 9, group_id: 1, group_type: 'gemini' }
    return req
  }
  const drainJson = (res, status, payload) => {
    res.writeHead(status, { 'Content-Type': 'application/json' })
    res.end(JSON.stringify(payload))
  }

  const logs = []
  let reqSeq = 0
  const store = {
    start: () => ({ request_id: `req-drain-${++reqSeq}`, t0: Date.now() }),
    finish: (_ctx, bag) => logs.push(bag),
  }

  const convId = 'cs_drainhdr0123456789abcdef'
  let callIndex = 0
  const envs = [
    {
      id: 'env-drain-1',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-carbon-high'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
    {
      id: 'env-drain-2',
      proxy_id: 'px-2',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-carbon-high'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeMockGeminiRuntime(),
    directClient: {
      resolveTarget: async () => ({
        protocolCapabilities: {
          internal_wire_protocols: ['raw', 'anthropic', 'gemini', 'openai-responses', 'openai-chat'],
          provider_result_v2: true,
        },
      }),
      openDirectStream: async () => {
        callIndex += 1
        if (callIndex === 1) {
          return {
            ok: true,
            res: sseStream([
              `data: ${JSON.stringify({
                candidates: [
                  {
                    index: 0,
                    content: { role: 'model', parts: [{ functionCall: { id: 'call_d_1', name: 'Read', args: {} } }] },
                    finishReason: 'STOP',
                  },
                ],
                modelVersion: 'gemini-4-carbon-high',
                usageMetadata: { promptTokenCount: 1200, candidatesTokenCount: 45, totalTokenCount: 1245 },
                craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
              })}\n\n`,
            ]),
          }
        }
        if (callIndex === 2) {
          return {
            ok: true,
            res: sseStream([
              `data: ${JSON.stringify({
                candidates: [
                  {
                    index: 0,
                    content: { role: 'model', parts: [{ functionCall: { id: 'call_d_2', name: 'Grep', args: {} } }] },
                    finishReason: 'STOP',
                  },
                ],
                modelVersion: 'gemini-4-carbon-high',
                craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true, local_tool_drain: true },
              })}\n\n`,
            ]),
          }
        }
        if (callIndex === 3) {
          return {
            ok: true,
            res: sseStream([
              `data: ${JSON.stringify({
                candidates: [
                  {
                    index: 0,
                    content: { role: 'model', parts: [{ functionCall: { id: 'call_d_3', name: 'Glob', args: {} } }] },
                    finishReason: 'STOP',
                  },
                ],
                modelVersion: 'gemini-4-carbon-high',
                craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true, local_tool_drain: true },
              })}\n\n`,
            ]),
          }
        }
        const drainCallFrame = (callId, name) =>
          `data: ${JSON.stringify({
            candidates: [
              {
                index: 0,
                content: { role: 'model', parts: [{ functionCall: { id: callId, name, args: {} } }] },
                finishReason: 'STOP',
              },
            ],
            modelVersion: 'gemini-4-carbon-high',
          })}\n\n`
        const drainProviderResult = JSON.stringify({
          conversation_id: convId,
          awaiting_tool_results: true,
          local_tool_drain: true,
        })
        if (callIndex === 4 || callIndex >= 8) {
          // Turn 4 attempt 1, and every attempt of the error-path turn: X-Kin-Provider-Result says local_tool_drain=true,
          // then the bridge disconnects before the first frame (pre-commit failure).
          const failing = new Readable({
            read() {
              this.destroy(
                Object.assign(new Error('bridge disconnected before first frame'), {
                  status: 502,
                  code: 'gemini_inference_failed',
                  bridgeDisconnected: true,
                  localError: true,
                }),
              )
            },
          })
          failing.statusCode = 200
          failing.headers = { 'content-type': 'text/event-stream', 'x-kin-provider-result': drainProviderResult }
          return { ok: true, res: failing }
        }
        if (callIndex === 6) {
          // Drain signalled only by the X-Kin-Provider-Result response header.
          return {
            ok: true,
            res: sseStream([drainCallFrame('call_d_6', 'Read')], { 'x-kin-provider-result': drainProviderResult }),
          }
        }
        if (callIndex === 7) {
          // Drain signalled only by a kin_provider_result SSE frame.
          return {
            ok: true,
            res: sseStream([
              `event: kin_provider_result\ndata: ${drainProviderResult}\n\n`,
              drainCallFrame('call_d_7', 'Grep'),
            ]),
          }
        }
        return {
          ok: true,
          res: sseStream([
            `data: ${JSON.stringify({
              candidates: [
                {
                  index: 0,
                  content: { role: 'model', parts: [{ text: 'All files inspected.' }] },
                  finishReason: 'STOP',
                },
              ],
              modelVersion: 'gemini-4-carbon-high',
              usageMetadata: { promptTokenCount: 1500, candidatesTokenCount: 30, totalTokenCount: 1530 },
              craggeminiMeta: { conversation_id: convId, awaiting_tool_results: false, local_tool_drain: false },
            })}\n\n`,
          ]),
        }
      },
      cancelDirectTurn: async () => {},
      invalidate() {},
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return { id: payload.id, proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      throw new Error('expected direct stream')
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: drainJson,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const tools = [{ functionDeclarations: [{ name: 'Read' }, { name: 'Grep' }, { name: 'Glob' }] }]

  const res1 = drainMakeRes()
  await handler(
    drainMakeReq({
      url: '/v1beta/models/gemini-4-carbon-high:streamGenerateContent?alt=sse',
      body: { tools, contents: [{ role: 'user', parts: [{ text: 'inspect repo' }] }] },
    }),
    res1,
  )
  assert.equal(res1.statusCode, 200)
  assert.equal(res1.headers['x-vm2api-local-tool-drain'], undefined)

  const res2 = drainMakeRes()
  await handler(
    drainMakeReq({
      url: '/v1beta/models/gemini-4-carbon-high:streamGenerateContent?alt=sse',
      body: {
        tools,
        contents: [
          { role: 'user', parts: [{ text: 'inspect repo' }] },
          { role: 'model', parts: [{ functionCall: { id: 'call_d_1', name: 'Read', args: {} } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_d_1', name: 'Read', response: { ok: true } } }] },
        ],
      },
    }),
    res2,
  )
  assert.equal(res2.statusCode, 200)
  assert.equal(res2.headers['x-vm2api-local-tool-drain'], '1')
  assert.match(res2.bodyText(), /"name":"Grep"/)

  const res3 = drainMakeRes()
  await handler(
    drainMakeReq({
      url: '/v1beta/models/gemini-4-carbon-high:generateContent',
      body: {
        tools,
        contents: [
          { role: 'user', parts: [{ text: 'inspect repo' }] },
          { role: 'model', parts: [{ functionCall: { id: 'call_d_1', name: 'Read', args: {} } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_d_1', name: 'Read', response: { ok: true } } }] },
          { role: 'model', parts: [{ functionCall: { id: 'call_d_2', name: 'Grep', args: {} } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_d_2', name: 'Grep', response: { ok: true } } }] },
        ],
      },
    }),
    res3,
  )
  assert.equal(res3.statusCode, 200)
  assert.equal(res3.headers['x-vm2api-local-tool-drain'], '1')
  assert.equal(res3.jsonBody()?.candidates?.[0]?.content?.parts?.[0]?.functionCall?.name, 'Glob')

  const res4 = drainMakeRes()
  await handler(
    drainMakeReq({
      url: '/v1beta/models/gemini-4-carbon-high:streamGenerateContent?alt=sse',
      body: {
        tools,
        contents: [
          { role: 'user', parts: [{ text: 'inspect repo' }] },
          { role: 'model', parts: [{ functionCall: { id: 'call_d_3', name: 'Glob', args: {} } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_d_3', name: 'Glob', response: { ok: true } } }] },
        ],
      },
    }),
    res4,
  )
  assert.equal(res4.statusCode, 200)
  assert.equal(res4.headers['x-vm2api-local-tool-drain'], undefined)
  assert.match(res4.bodyText(), /All files inspected\./)

  const continuation = (callId, name) => ({
    tools,
    contents: [
      { role: 'user', parts: [{ text: 'inspect repo' }] },
      { role: 'model', parts: [{ functionCall: { id: callId, name, args: {} } }] },
      { role: 'user', parts: [{ functionResponse: { id: callId, name, response: { ok: true } } }] },
    ],
  })
  const streamUrl = '/v1beta/models/gemini-4-carbon-high:streamGenerateContent?alt=sse'

  // Drain signalled only by the X-Kin-Provider-Result response header.
  const res5 = drainMakeRes()
  await handler(drainMakeReq({ url: streamUrl, body: continuation('call_d_3', 'Glob') }), res5)
  assert.equal(res5.statusCode, 200)
  assert.equal(res5.headers['x-vm2api-local-tool-drain'], '1')
  assert.match(res5.bodyText(), /"id":"call_d_6"/)

  // Drain signalled only by a kin_provider_result SSE frame.
  const res6 = drainMakeRes()
  await handler(drainMakeReq({ url: streamUrl, body: continuation('call_d_6', 'Read') }), res6)
  assert.equal(res6.statusCode, 200)
  assert.equal(res6.headers['x-vm2api-local-tool-drain'], '1')
  assert.match(res6.bodyText(), /"id":"call_d_7"/)

  // Every attempt fails before the first frame after the drain header was seen: the error response must not carry it.
  const res7 = drainMakeRes()
  await handler(drainMakeReq({ url: streamUrl, body: continuation('call_d_7', 'Grep') }), res7)
  assert.ok(res7.statusCode >= 500, `expected an error status, got ${res7.statusCode}`)
  assert.equal(res7.headers['x-vm2api-local-tool-drain'], undefined)
})

test('Gemini lifecycle onCredentialRefresh counts only genuine OAuth refreshes and failures', async () => {
  const nowMs = Date.parse('2026-12-06T12:00:00.000Z')
  const slotPrefs = createGeminiSlotPrefs()
  const events = []
  const lifecycleTracker = {
    onCredentialRefresh(ev) {
      events.push(ev)
    },
  }
  const proxyPool = {
    snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
    getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
  }

  const periodicEnvs = [
    {
      id: 'gem-tr-ok',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
      credential_state: {
        present: true,
        state: 'refresh_window',
        has_access: true,
        has_refresh: true,
        expires_at: nowMs + 45_000,
      },
    },
    {
      id: 'gem-tr-skip',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
      credential_state: {
        present: true,
        state: 'refresh_window',
        has_access: true,
        has_refresh: true,
        expires_at: nowMs + 45_000,
      },
    },
    {
      id: 'gem-tr-fail',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:59:00.000Z' },
      credential_state: {
        present: true,
        state: 'refresh_window',
        has_access: true,
        has_refresh: true,
        expires_at: nowMs + 45_000,
      },
    },
    {
      id: 'gem-meta-only',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:00:00.000Z' },
    },
    {
      id: 'gem-full-ref',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:00:00.000Z' },
    },
    {
      id: 'gem-full-fail',
      proxy_id: 'px-1',
      auth_method: 'oauth',
      auth_state: 'authorized',
      account: { state: 'ok', checked_at: '2026-12-06T11:00:00.000Z' },
    },
  ]

  const report = await checkGeminiAccounts({
    now: () => nowMs,
    tokenRefreshStaggerMs: 0,
    slotPrefs,
    lifecycleTracker,
    proxyPool,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: periodicEnvs }
      if (op === 'token-refresh') {
        if (payload.id === 'gem-tr-ok') {
          return { ok: true, id: payload.id, state: 'ok', refreshed: true, expires_at: nowMs + 3600_000 }
        }
        if (payload.id === 'gem-tr-skip') {
          return { ok: true, id: payload.id, state: 'ok', refreshed: false, skipped: true, reason: 'backoff' }
        }
        return { ok: false, id: payload.id, state: 'error', http_status: 502 }
      }
      if (op === 'refresh') {
        if (payload.id === 'gem-meta-only') {
          return {
            id: payload.id,
            auth_state: 'authorized',
            account: { state: 'ok', checked_at: '2026-12-06T12:00:00.000Z' },
          }
        }
        if (payload.id === 'gem-full-ref') {
          return {
            id: payload.id,
            auth_state: 'authorized',
            token_refreshed: true,
            account: { state: 'ok', checked_at: '2026-12-06T12:00:00.000Z' },
          }
        }
        return {
          id: payload.id,
          auth_state: 'authorized',
          token_refresh_failed: true,
          account: { state: 'error', http_status: 502, checked_at: '2026-12-06T12:00:00.000Z' },
        }
      }
      return {}
    },
  })

  assert.equal(report.token_refreshed, 1)
  assert.equal(report.token_refresh_errors, 1)
  assert.equal(report.checked, 3)
  assert.equal(events.length, 4)
  assert.equal(events.filter((e) => e.slotId.includes('gem-tr-ok') && e.ok === true).length, 1)
  assert.equal(events.filter((e) => e.slotId.includes('gem-tr-skip')).length, 0)
  assert.equal(events.filter((e) => e.slotId.includes('gem-tr-fail') && e.ok === false).length, 1)
  assert.equal(events.filter((e) => e.slotId.includes('gem-meta-only')).length, 0)
  assert.equal(events.filter((e) => e.slotId.includes('gem-full-ref') && e.ok === true).length, 1)
  assert.equal(events.filter((e) => e.slotId.includes('gem-full-fail') && e.ok === false).length, 1)

  // Panel POST /refresh keeps the same accounting even when ensureEnvironmentSeat re-fetches via get
  events.length = 0
  let panelMode = 'meta'
  const panelEnv = {
    id: 'gem-panel-01',
    name: 'panel-ref',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    account: { state: 'ok', email: 'panel@example.test', checked_at: '2026-12-06T12:00:00.000Z' },
  }
  const panelHandler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.statusCode = status
      res.body = data
    },
    readBody: async () => ({}),
    proxyPool: () => proxyPool,
    geminiSlotPrefs: slotPrefs,
    lifecycleTracker,
    cragSubscription: {
      ensureEnvironmentSeat: async () => ({ bound: panelMode === 'token_ok' }),
    },
    callHost: async (op) => {
      if (op === 'get') return { ...panelEnv }
      if (op === 'refresh') {
        if (panelMode === 'meta') return { ...panelEnv }
        if (panelMode === 'token_ok') return { ...panelEnv, token_refreshed: true }
        return {
          ...panelEnv,
          token_refresh_failed: true,
          account: { ...panelEnv.account, state: 'error', http_status: 502 },
        }
      }
      return {}
    },
  })
  const invokeRefresh = async () => {
    const res = { statusCode: 0, body: null, setHeader() {} }
    await panelHandler(
      {
        method: 'POST',
        url: '/api/panel/gemini/environments/gem-panel-01/refresh',
        auth: { role: 'admin', username: 'admin' },
      },
      res,
      '/api/panel/gemini/environments/gem-panel-01/refresh',
    )
    assert.equal(res.statusCode, 200)
  }

  panelMode = 'meta'
  await invokeRefresh()
  assert.equal(events.length, 0)

  panelMode = 'token_ok'
  await invokeRefresh()
  assert.equal(events.length, 1)
  assert.equal(events[0].ok, true)

  panelMode = 'token_fail'
  await invokeRefresh()
  assert.equal(events.length, 2)
  assert.equal(events[1].ok, false)
})
