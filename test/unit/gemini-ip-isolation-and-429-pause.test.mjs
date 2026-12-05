import assert from 'node:assert/strict'
import test from 'node:test'
import { Readable } from 'node:stream'
import { pickAutoGeminiProxyId } from '../../src/lib/afo/gemini-mock.mjs'
import { extractCragErrorFields } from '../../src/lib/gemini/direct-client.mjs'
import {
  TARGETED_QUOTA_PAUSE_MIN_MS,
  TARGETED_QUOTA_PAUSE_MIN_SEC,
  buildGeminiFailureReport,
  classifyGeminiFailure,
  isTargetedGeminiQuotaPauseFailure,
  resolveTargetedGeminiQuotaPauseMs,
} from '../../src/lib/gemini/error-policy.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { resetInboundRequestFeaturesForFailover } from '../../src/lib/identity/session-switch-purify.mjs'
import { deriveAccountToolIdKey, mapToolUseIdForAccount } from '../../src/lib/identity/tool-id-mapping.mjs'
import { FULL_GEMINI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'

const TARGETED_429_MSG_DIRECT =
  'Error: Google API error (429): afo: Resource has been exhausted (e.g. check quota).: RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota). {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}}'

const TARGETED_429_MSG_RETRY_WRAPPER =
  'Error: Retry failed after 1 attempts: Retry requires 1800000ms wait, exceeds retry.maxDelayMs (300000ms). Original error: Google API error (429): afo: Resource has been exhausted (e.g. check quota).: RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota). {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}}'

const TARGETED_429_MSG_PROVIDER_WAIT =
  'Error: Retry failed after 1 attempts: Provider requested 552000ms wait, exceeds retry.maxDelayMs (300000ms). Original error: Google API error (429): afo: The upstream keeps rejecting this exact request with 429. Shorten or change the conversation before retrying. {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}} retry-after-ms=552000'

test('pickAutoGeminiProxyId isolates 10 Gemini accounts onto distinct proxies and distinct egress IPs', () => {
  const proxies = []
  for (let i = 1; i <= 12; i++) {
    proxies.push({
      id: `px-${String(i).padStart(2, '0')}`,
      enabled: true,
      kind: 'socks5',
      status: 'ok',
      owner_user_id: null,
      bound_vm_ids: [],
      // Proxies 02 and 12 intentionally share an egress IP to verify IP deduplication.
      geo_ip: i === 12 ? '198.51.100.2' : `198.51.100.${i}`,
    })
  }
  const pool = { snapshot: () => ({ proxies }) }

  const usedProxyCounts = new Map()
  const assignedIds = []
  const assignedIps = new Set()

  for (let i = 0; i < 10; i++) {
    const picked = pickAutoGeminiProxyId(pool, { usedProxyCounts })
    assert.ok(picked, `allocation #${i + 1} should find a proxy`)
    assert.equal(usedProxyCounts.has(picked), false, `proxy ${picked} must not be reused`)
    const proxyObj = proxies.find((p) => p.id === picked)
    assert.equal(assignedIps.has(proxyObj.geo_ip), false, `egress IP ${proxyObj.geo_ip} must not collide`)
    assignedIds.push(picked)
    assignedIps.add(proxyObj.geo_ip)
    usedProxyCounts.set(picked, 1)
  }

  assert.equal(new Set(assignedIds).size, 10)
  assert.equal(assignedIps.size, 10)

  // With 10 used + 1 colliding-IP proxy (px-12 shares px-02's IP), one unique proxy remains (px-11),
  // after which requireUnique must return null instead of picking the colliding-IP proxy.
  const eleventh = pickAutoGeminiProxyId(pool, { usedProxyCounts, requireUnique: true })
  assert.equal(eleventh, 'px-11')
  usedProxyCounts.set(eleventh, 1)
  assert.equal(pickAutoGeminiProxyId(pool, { usedProxyCounts, requireUnique: true }), null)
})

test('targeted 429 quota exhaustion detection, Provider requested/Retry requires parsing, fixed 5m cooldown, and slotPrefs legacy auto-expiry', () => {
  assert.equal(TARGETED_QUOTA_PAUSE_MIN_SEC, 300)
  assert.equal(TARGETED_QUOTA_PAUSE_MIN_MS, 300_000)
  for (const msg of [TARGETED_429_MSG_DIRECT, TARGETED_429_MSG_RETRY_WRAPPER, TARGETED_429_MSG_PROVIDER_WAIT]) {
    const extracted = extractCragErrorFields({
      code: 'gemini_quota_exhausted',
      upstream_status: 429,
      message: msg,
    })
    if (msg === TARGETED_429_MSG_RETRY_WRAPPER) {
      assert.equal(extracted.retryAfterMs, 1_800_000)
    }
    if (msg === TARGETED_429_MSG_PROVIDER_WAIT) {
      assert.equal(extracted.retryAfterMs, 552_000)
    }

    const failure = {
      code: 'gemini_quota_exhausted',
      upstreamStatus: 429,
      message: msg,
      retryAfterMs: extracted.retryAfterMs,
    }
    assert.equal(isTargetedGeminiQuotaPauseFailure(failure, 429), true)
    assert.equal(resolveTargetedGeminiQuotaPauseMs(failure), 300_000)

    const now = 1_700_000_000_000
    const policy = classifyGeminiFailure(failure, { now, attemptUpstreamStatus: 429 })
    assert.equal(policy.reason, 'quota_exhausted_cooldown')
    assert.equal(policy.pauseScheduling, false)
    assert.equal(policy.cooldownMs, 300_000)
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.breakSessionStickiness, true)
    assert.equal(policy.resetInboundFeatures, true)
    assert.equal(policy.cooldownUntil, now + 300_000)

    const report = buildGeminiFailureReport(failure, 429, policy)
    assert.equal(report.error_class, 'quota_exhausted')
    assert.equal(report.retry_after_sec, 300)
  }

  // Longer Retry requires delay (>5m) still normalizes to fixed 5-minute cooldown without disconnecting.
  const longMsg =
    'Error: Retry failed after 1 attempts: Retry requires 3600000ms wait, exceeds retry.maxDelayMs (300000ms).'
  const longFailure = { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: longMsg }
  assert.equal(isTargetedGeminiQuotaPauseFailure(longFailure, 429), true)
  assert.equal(resolveTargetedGeminiQuotaPauseMs(longFailure), 300_000)

  // Generic bare RESOURCE_EXHAUSTED also uses fixed 5-minute cooldown and breaks stickiness, NOT targeted reason.
  const generic429 = { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: 'RESOURCE_EXHAUSTED' }
  assert.equal(isTargetedGeminiQuotaPauseFailure(generic429, 429), false)
  const genericPolicy = classifyGeminiFailure(generic429, { now: 1_700_000_000_000, attemptUpstreamStatus: 429 })
  assert.equal(genericPolicy.pauseScheduling, false)
  assert.equal(genericPolicy.reason, 'rate_limited')
  assert.equal(genericPolicy.cooldownMs, 300_000)
  assert.equal(genericPolicy.breakSessionStickiness, true)
  // Local and content-rejected errors are never treated as targeted quota pauses.
  assert.equal(
    isTargetedGeminiQuotaPauseFailure({
      code: 'gemini_quota_exhausted',
      upstreamStatus: 429,
      message: TARGETED_429_MSG_DIRECT,
      localError: true,
    }),
    false,
  )
  assert.equal(
    isTargetedGeminiQuotaPauseFailure({
      code: 'gemini_content_rejected',
      upstreamStatus: 429,
      message: TARGETED_429_MSG_DIRECT,
      contentRejected: true,
    }),
    false,
  )

  // slotPrefs persists pause_until and auto-expires when clock reaches pause_until.
  let clock = 1_700_000_000_000
  const mem = new Map()
  const settingsRepo = {
    get: (k) => mem.get(k) ?? null,
    set: (k, v) => mem.set(k, structuredClone(v)),
  }
  const slotPrefs = createGeminiSlotPrefs({ settingsRepo, now: () => clock })
  const pauseUntilIso = new Date(clock + 1_800_000).toISOString()
  slotPrefs.markUnschedulable('env-a', 'quota_exhausted_paused', 'quota paused', {
    error_code: 'gemini_quota_exhausted',
    upstream_status: 429,
    pause_until: pauseUntilIso,
  })
  assert.equal(slotPrefs.resolved('env-a').unschedulable_reason, 'quota_exhausted_paused')
  assert.equal(slotPrefs.resolved('env-a').unschedulable_pause_until, pauseUntilIso)

  clock += 1_799_000
  assert.equal(slotPrefs.resolved('env-a').unschedulable_reason, 'quota_exhausted_paused')

  clock += 1_000
  assert.equal(slotPrefs.resolved('env-a').unschedulable_reason, null)
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)
})

test('resetInboundRequestFeaturesForFailover strips identity/cache/session keys, thought signatures, and remaps tool IDs', () => {
  const seed = deriveAccountToolIdKey('gemini:env-b:reset:deadbeef')
  const rawBody = {
    conversation_id: 'cs_old_conv',
    session_id: 'sess_old',
    prompt_cache_key: 'cache-old',
    prompt_cache_retention: '24h',
    user: 'user-123',
    safety_identifier: 'safe-123',
    cachedContent: 'cachedContents/old',
    labels: { client: 'old' },
    client_request_id: 'req-old',
    metadata: {
      user_id: 'u_abc',
      session_id: 's_abc',
      trace_id: 'tr_abc',
    },
    contents: [
      {
        role: 'model',
        parts: [
          { thought: true, text: 'secret reasoning' },
          {
            functionCall: { id: 'call_origTool0001', name: 'bash', args: { cmd: 'ls' } },
            thoughtSignature: 'sig_from_env_a',
          },
        ],
      },
      {
        role: 'user',
        parts: [
          {
            functionResponse: {
              id: 'call_origTool0001',
              name: 'bash',
              response: { ok: true },
            },
          },
        ],
      },
    ],
  }

  const reset = resetInboundRequestFeaturesForFailover('gemini', rawBody, {
    toolIdSeed: seed,
    targetAccountId: 'env-b',
  })

  for (const forbidden of [
    'conversation_id',
    'session_id',
    'prompt_cache_key',
    'prompt_cache_retention',
    'user',
    'safety_identifier',
    'cachedContent',
    'labels',
    'client_request_id',
    'metadata',
  ]) {
    assert.equal(forbidden in reset, false, `field ${forbidden} must be stripped`)
  }
  assert.equal(reset.contents[0].parts.length, 1)
  assert.equal(reset.contents[0].parts[0].thoughtSignature, undefined)
  const expectedMapped = mapToolUseIdForAccount(seed, 'call_origTool0001')
  assert.notEqual(expectedMapped, 'call_origTool0001')
  assert.equal(reset.contents[0].parts[0].functionCall.id, expectedMapped)
  assert.equal(reset.contents[1].parts[0].functionResponse.id, expectedMapped)
})

test('Google 429 Provider requested 552000ms breaks stickiness, reroutes without disconnecting account, blocks new requests for 5m, and auto-recovers after 5m', async () => {
  let clock = 1_700_000_000_000
  const mem = new Map()
  const settingsRepo = {
    get: (k) => mem.get(k) ?? null,
    set: (k, v) => mem.set(k, structuredClone(v)),
  }
  const slotPrefs = createGeminiSlotPrefs({ settingsRepo, now: () => clock })

  const makeEnv = (id) => ({
    id,
    name: id,
    proxy_id: `px-${id}`,
    auth_method: 'oauth',
    auth_state: 'authorized',
    models_discovered: true,
    models: ['gemini-4-neon-high'],
    max_concurrency: 2,
    capabilities: [...FULL_GEMINI_CAPABILITIES],
    account: {
      email: `${id}@example.invalid`,
      quotas: [],
      quota_groups: [],
      model_catalog: [{ id: 'gemini-4-neon-high', provider: 'google', quota_group: 'gemini' }],
    },
  })
  const envs = [makeEnv('env-a'), makeEnv('env-b')]

  const telemetryPushed = []
  const switchCalls = []
  const deletedStickies = []
  const nodeCooldowns = new Map()
  const stickyBySession = new Map()
  const activeLeases = new Map()
  let leaseSeq = 0
  const noteQuotaCooldown = (nodeKey, failure) => {
    if (!nodeKey || failure?.error_class !== 'quota_exhausted') return
    const waitMs = Math.max(1, Number(failure.retry_after_sec) || 300) * 1000
    nodeCooldowns.set(nodeKey, { until: clock + waitMs, reason: 'quota_exhausted' })
  }
  const mockRuntime = {
    liveNodeState(nodeKey, ts = clock) {
      const cd = nodeCooldowns.get(nodeKey)
      if (cd && cd.until > ts) {
        return { in_cooldown: true, cooldown_reason: cd.reason, cooldown_until_ms: cd.until }
      }
      if (cd) nodeCooldowns.delete(nodeKey)
      return { in_cooldown: false, cooldown_reason: null, cooldown_until_ms: 0 }
    },
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      if (params.pinNodeKey) {
        const pinId = params.pinNodeKey.split(':').slice(1).join(':')
        const leaseId = `lease-${++leaseSeq}`
        activeLeases.set(leaseId, { nodeKey: params.pinNodeKey, sessionId: params.sessionId || null })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId,
          selected_node: { node_type: 'gemini_env', node_id: pinId, node_key: params.pinNodeKey },
          explain: { affinity: { why: 'admin_pin' } },
        }
      }
      const allowed = (Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []).filter((k) => {
        if (excluded.has(k)) return false
        return !this.liveNodeState(k, clock).in_cooldown
      })
      if (!allowed.length) {
        throw new SchedulerApiError({ status: 429, code: 'pool_exhausted', message: 'exhausted', retryAfterSec: 300 })
      }
      const pinned = params.sessionId ? stickyBySession.get(params.sessionId) : null
      const key = pinned && allowed.includes(pinned) ? pinned : allowed[0]
      const id = key.split(':').slice(1).join(':')
      const leaseId = `lease-${++leaseSeq}`
      activeLeases.set(leaseId, { nodeKey: key, sessionId: params.sessionId || null })
      return {
        lease_id: leaseId,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId,
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: pinned === key ? 'session_sticky' : 'balanced' } },
      }
    },
    async switchNode(body) {
      switchCalls.push(structuredClone(body))
      const prev = activeLeases.get(body.release_lease_id)
      activeLeases.delete(body.release_lease_id)
      if (prev) noteQuotaCooldown(prev.nodeKey, body.failure)
      return this.acquireNode(body.next_attempt || {})
    },
    enqueueTelemetry(items) {
      telemetryPushed.push(...structuredClone(items))
    },
    async deleteSticky(filter) {
      deletedStickies.push(structuredClone(filter))
      if (filter?.session_id) stickyBySession.delete(filter.session_id)
      return { deleted: 1 }
    },
    async pushTelemetryNow() {},
    async commitLease(leaseId) {
      const rec = activeLeases.get(leaseId)
      if (rec?.sessionId) stickyBySession.set(rec.sessionId, rec.nodeKey)
    },
    async releaseLease(leaseId, payload) {
      const rec = activeLeases.get(leaseId)
      activeLeases.delete(leaseId)
      if (rec && payload?.outcome !== 'ok' && payload?.outcome !== 'aborted') {
        noteQuotaCooldown(rec.nodeKey, payload)
      }
    },
  }

  const hostDispatches = []
  const targetBodyMetas = []
  let failEnvA = true
  let failEnvB = false

  const scheduler = createGeminiScheduler({
    slotPrefs,
    now: () => clock,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected host op: ${op}`)
    },
    getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 2 } } }),
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    resolveProxy: (pid) => `socks5h://192.0.2.10:${pid === 'px-env-a' ? 1080 : 1081}`,
    callHostStream: async (_op, payload) => {
      hostDispatches.push(structuredClone(payload))
      if (payload.id === 'env-a' && failEnvA) {
        return Object.assign(
          Readable.from([
            Buffer.from(
              JSON.stringify({
                code: 'gemini_quota_exhausted',
                upstream_status: 429,
                message: TARGETED_429_MSG_PROVIDER_WAIT,
              }),
              'utf8',
            ),
          ]),
          { statusCode: 429, headers: { 'content-type': 'application/json' } },
        )
      }
      if (payload.id === 'env-b' && failEnvB) {
        return Object.assign(
          Readable.from([
            Buffer.from(
              JSON.stringify({
                code: 'gemini_quota_exhausted',
                upstream_status: 429,
                message: TARGETED_429_MSG_DIRECT,
              }),
              'utf8',
            ),
          ]),
          { statusCode: 429, headers: { 'content-type': 'application/json' } },
        )
      }
      // Echo the outbound tool ID back in a functionCall so we can confirm unmapping restores original client ID.
      const outboundCallId = payload.body?.contents?.[0]?.parts?.find((p) => p?.functionCall)?.functionCall?.id
      return Object.assign(
        Readable.from([
          `data: ${JSON.stringify({
            candidates: [
              {
                content: {
                  role: 'model',
                  parts: [
                    ...(outboundCallId
                      ? [{ functionCall: { id: outboundCallId, name: 'bash', args: { ok: 1 } } }]
                      : []),
                    { text: `ok-from-${payload.id}` },
                  ],
                },
                finishReason: 'STOP',
              },
            ],
          })}\n\n`,
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    },
  })
  scheduler.setSchedulerRuntime(mockRuntime)
  await scheduler.catalog()

  const originalSessionId = '11111111-1111-4111-8111-111111111111'
  const result = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    stickyKey: 'sticky-orig-1',
    inboundConversationId: 'conv-orig-1',
    inboundHeaders: {
      'x-request-id': 'client-req-1',
      'x-session-id': 'client-sess-1',
      'x-codex-turn-metadata': 'turn-meta-1',
      'user-agent': 'claude-code/2.0',
      traceparent: '00-abcdef-1234-01',
    },
    passthroughHeaders: {
      'x-codex-turn-metadata': 'turn-meta-1',
      'x-client-tag': 'sticky-tag',
    },
    inboundIdentity: {
      sessionId: originalSessionId,
      sessionSource: 'header',
      machineId: 'machine-old-1',
      parentSessionId: 'parent-old-1',
    },
    targetBodyFor: (_target, meta) => {
      targetBodyMetas.push(structuredClone(meta))
      return {
        conversation_id: meta?.conversationId || 'cs_initial_conv',
        prompt_cache_key: 'cache-key-orig',
        safety_identifier: 'safe-orig',
        cachedContent: 'cachedContents/orig',
        labels: { source: 'inbound' },
        metadata: { user_id: 'inbound-user-1', session_id: 'inbound-sess-1' },
        contents: [
          {
            role: 'model',
            parts: [
              { thought: true, text: 'old thought' },
              {
                functionCall: { id: 'call_clientTool01', name: 'bash', args: { cmd: 'pwd' } },
                thoughtSignature: 'sig-old',
              },
            ],
          },
          {
            role: 'user',
            parts: [
              {
                functionResponse: { id: 'call_clientTool01', name: 'bash', response: { stdout: '/tmp' } },
              },
            ],
          },
        ],
      }
    },
  })

  // 1. Switched cleanly to env-b without same-account retry on env-a.
  assert.equal(result.account_id, 'env-b')
  assert.deepEqual(
    hostDispatches.map((d) => d.id),
    ['env-a', 'env-b'],
  )

  // 2. env-a is NOT force-disconnected/unscheduled in slotPrefs, listEnvironments, or telemetry.
  const prefA = slotPrefs.resolved('env-a')
  assert.equal(prefA.unschedulable_reason, null)
  assert.equal(prefA.schedulable, true)
  const listedA = scheduler.listEnvironments().find((e) => e.id === 'env-a')
  assert.equal(listedA.schedulable, true)
  assert.equal(listedA.unschedulable_reason, null)
  assert.equal(
    telemetryPushed.some((t) => t.node_key === 'gemini_env:env-a' && t.schedulable === false),
    false,
    '429 must not force-disconnect / mark account unschedulable',
  )
  const restA = scheduler.environmentRestriction('env-a', clock)
  assert.equal(restA.restriction?.reason, 'quota_exhausted')
  assert.equal(restA.restriction?.until, clock + 300_000)

  // 3. Session stickiness was explicitly deleted in Rust scheduler and switchNode got 300s cooldown + migrated session.
  assert.ok(
    deletedStickies.some(
      (d) => d.scope_kind === 'session' && d.session_id === originalSessionId && d.pool_id === '__virtual_gemini__',
    ),
    'original session sticky binding must be cleared within its pool on 429',
  )
  assert.ok(
    deletedStickies.every((d) => typeof d.pool_id === 'string' && d.pool_id.length > 0),
    'every 429 deleteSticky call must be scoped to a pool_id',
  )
  assert.equal(stickyBySession.get(originalSessionId), 'gemini_env:env-b')
  assert.equal(switchCalls.length, 1)
  assert.equal(switchCalls[0].failure.error_class, 'quota_exhausted')
  assert.equal(switchCalls[0].failure.retry_after_sec, 300)
  assert.equal(switchCalls[0].next_attempt.sessionId, originalSessionId)
  assert.equal(switchCalls[0].next_attempt.sessionIdSource, 'failover_feature_reset')
  assert.equal(switchCalls[0].next_attempt.machineId, null)
  assert.equal(switchCalls[0].next_attempt.parentSessionId, null)

  // 4. Attempt 2 on env-b reset request_id base, conversation_id, targetBodyFor meta, body features, and tool IDs.
  const [dispA, dispB] = hostDispatches
  const baseA = dispA.request_id.replace(/_a\d+.*$/, '')
  const baseB = dispB.request_id.replace(/_a\d+.*$/, '')
  assert.notEqual(baseA, baseB, 'workerRequestIdBase must rotate on 429 failover')
  assert.notEqual(dispA.conversation_id, dispB.conversation_id)
  assert.equal(dispB.session_reset, true)

  assert.equal(targetBodyMetas[0].resetFeatures, false)
  assert.equal(targetBodyMetas[1].resetFeatures, true)
  assert.ok(typeof targetBodyMetas[1].resetNonce === 'string' && targetBodyMetas[1].resetNonce.length >= 16)

  for (const key of ['prompt_cache_key', 'safety_identifier', 'cachedContent', 'labels', 'metadata']) {
    assert.equal(key in dispB.body, false, `body.${key} must be stripped on failover`)
  }
  const partsB = dispB.body.contents[0].parts
  assert.equal(partsB.length, 1)
  assert.equal(partsB[0].thoughtSignature, undefined)
  assert.notEqual(partsB[0].functionCall.id, 'call_clientTool01')
  assert.equal(dispB.body.contents[1].parts[0].functionResponse.id, partsB[0].functionCall.id)
  // Response tool call ID is unmapped back to client's original ID.
  assert.equal(result.toolCalls[0].id, 'call_clientTool01')

  // 5. Follow-up request during the 5-minute cooldown skips cooled env-a immediately.
  failEnvA = false
  const beforeSecond = hostDispatches.length
  const second = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'next request' }] }] },
  })
  assert.equal(second.account_id, 'env-b')
  assert.deepEqual(
    hostDispatches.slice(beforeSecond).map((d) => d.id),
    ['env-b'],
  )

  // 6. Admin diagnostic probe hitting targeted 429 does NOT cool down or disconnect env-b.
  failEnvB = true
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        isAdminDiagnostic: true,
        pinNodeKey: 'gemini_env:env-b',
        strictPin: true,
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'probe' }] }] },
      }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  assert.equal(slotPrefs.resolved('env-b').unschedulable_reason, null)
  assert.equal(scheduler.environmentRestriction('env-b', clock).restriction, null)

  // 7. When env-b also hits business 429 (all accounts in 5m cooldown), cooled accounts reject new requests.
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'cool env-b too' }] }] },
      }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  const dispatchesWhileAllCooled = hostDispatches.length
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'must not enter cooled accounts' }] }] },
      }),
    (err) => err.status === 429 && err.retryAfter > 0 && err.retryAfter <= 300,
  )
  assert.equal(
    hostDispatches.length,
    dispatchesWhileAllCooled,
    'accounts in 5-minute 429 cooldown must not accept new requests',
  )

  // 8. After 5 minutes (300_000ms), env-a automatically recovers without reconnect/re-enable.
  clock += 300_000
  failEnvB = false
  const recovered = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'after 5m cooldown' }] }] },
  })
  assert.equal(recovered.account_id, 'env-a')
})

test('POST /api/panel/gemini/environments enforces fail-closed unique proxy/IP allocation and reserves across concurrent creates', async () => {
  const offlineGeo = async () => ({ ok: false, error: 'offline' })
  const pool = new ProxyPool({ geoLookup: offlineGeo, geoV6Lookup: offlineGeo })
  pool.state = {
    config: { bind_limit: 5, ipv6_enabled: false },
    proxies: [
      {
        id: 'px-u1',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.11',
        port: 1080,
        url: 'socks5://198.51.100.11:1080',
        geo_ip: '198.51.100.11',
      },
      {
        id: 'px-u2',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.12',
        port: 1080,
        url: 'socks5://198.51.100.12:1080',
        geo_ip: '198.51.100.12',
      },
      {
        // Same egress IP as px-u1 -> must be rejected by fail-closed unique allocation.
        id: 'px-u3-dup-ip',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.11',
        port: 1081,
        url: 'socks5://198.51.100.11:1081',
        geo_ip: '198.51.100.11',
      },
    ],
  }

  const hostEnvs = []
  let envSeq = 0
  const handler = createGeminiPanelHandler({
    proxyPool: () => pool,
    json: (res, code, body) => {
      res.statusCode = code
      res.body = body
      return true
    },
    readBody: async (req) => {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      return JSON.parse(Buffer.concat(chunks).toString('utf8'))
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [...hostEnvs] }
      if (op === 'create') {
        // Yield across a timer so concurrent POST /environments overlap in list -> create.
        await new Promise((r) => setTimeout(r, 25))
        const env = {
          id: `gem-env-${++envSeq}`,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_method: 'oauth',
          auth_state: 'unverified',
          models: [],
        }
        hostEnvs.push(env)
        return env
      }
      throw new Error(`unexpected op ${op}`)
    },
  })

  const postCreate = async (bodyObj) => {
    const payloadBuf = Buffer.from(JSON.stringify(bodyObj), 'utf8')
    const req = Object.assign(Readable.from([payloadBuf]), {
      method: 'POST',
      url: '/api/panel/gemini/environments',
      headers: { 'content-type': 'application/json', 'content-length': String(payloadBuf.length) },
    })
    const res = {
      statusCode: 200,
      body: null,
      setHeader() {},
    }
    await handler(req, res, '/api/panel/gemini/environments')
    return { status: res.statusCode, body: res.body }
  }
  // 1. Two concurrent creates must reserve distinct proxies across list -> create without colliding.
  const [r1, r2] = await Promise.all([
    postCreate({ name: 'acc-1', auto_allocate_proxy: true }),
    postCreate({ name: 'acc-2', auto_allocate_proxy: true }),
  ])
  assert.equal(r1.status, 200, JSON.stringify(r1))
  assert.equal(r2.status, 200, JSON.stringify(r2))
  const assigned = [r1.body.data.proxy_id, r2.body.data.proxy_id].sort()
  assert.deepEqual(assigned, ['px-u1', 'px-u2'])

  // 2. Third create sees only duplicate-IP px-u3-dup-ip left -> must fail closed with 409 gemini_no_unique_proxy.
  const r3 = await postCreate({ name: 'acc-3', auto_allocate_proxy: true })
  assert.equal(r3.status, 409)
  assert.equal(r3.body?.error?.code || r3.body?.code, 'gemini_no_unique_proxy')
})
