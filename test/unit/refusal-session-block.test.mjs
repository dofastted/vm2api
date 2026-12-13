import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { closeCacheRuntime, initCacheRuntime } from '../../src/lib/cache/index.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { RefusalSessionBlocksRepo } from '../../src/lib/db/repos/refusal-session-blocks-repo.mjs'
import { sanitizeErrorDetailsForLog } from '../../src/lib/core/errors.mjs'
import {
  DEFAULT_COMMERCIAL_400_PRESET,
  GEMINI_429_BLOCK_MESSAGE,
  GEMINI_429_REFUSAL_REASON,
  GEMINI_429_SESSION_BLOCK_MS,
  GEMINI_429_SESSION_REASON,
  GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE,
  GEMINI_UPSTREAM_UNSUPPORTED_REASON,
  REFUSAL_SESSION_BLOCK_SETTING,
  SESSION_BLOCK_COPY_PRESETS,
  SESSION_BLOCK_COPY_SCENARIOS,
  UPSTREAM_400_CATEGORIES,
  UPSTREAM_400_SESSION_BLOCK_MS,
  UPSTREAM_400_SESSION_REASON,
  applyRefusalGuardPatch,
  classifyGeminiUpstreamUnsupported,
  classifyUpstream400,
  deriveGeminiStatelessSessionId,
  matchRefusalSession,
  refusalAuditIdentity,
  refusalGuardError,
  refusalGuardPolicy,
  refusalSessionId,
  resolveAuditSessionIdentity,
  resolveSessionBlockCopy,
  riskPrincipal,
  upstream400CategoryFromReason,
  upstream400ReasonFor,
  upstreamRiskReason,
} from '../../src/lib/core/refusal-guard.mjs'
import { callGeminiHostStream, createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import {
  commitProtocolBlock,
  evaluateProtocolIntercept,
  observeUpstreamRisk,
  recordGeminiUpstreamUnsupportedSessionBlock,
  recordUpstream400SessionBlock,
  runProtocolIntercept,
  upstreamRiskClientError,
} from '../../src/lib/protocol/intercept-gate.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { readRuntimeRefusalPolicyAsync, runUnifiedPreDispatch } from '../../src/lib/protocol/unified-pre-dispatch.mjs'

const SESSION = '2a3dcf96-1acf-47e6-b905-6ad739f8a010'

function req(text, extra = {}) {
  return {
    model: 'claude-opus-5-5',
    max_tokens: 64,
    messages: [{ role: 'user', content: text }],
    ...extra,
  }
}

async function withDb(fn) {
  const { db, close } = await openTestDatabase({ prefix: 'refusal_sess' })
  try {
    return await fn(db)
  } finally {
    await close()
  }
}

function memorySettings(initial = {}) {
  const store = new Map(Object.entries(initial))
  return {
    get: (key, fallback) => (store.has(key) ? store.get(key) : fallback),
    set: (key, value) => store.set(key, value),
  }
}

test('session id comes from the Claude Code session header', () => {
  assert.equal(refusalSessionId({ inbound: req('hi'), headers: { 'x-claude-code-session-id': SESSION } }), SESSION)
})

test('a sub-agent hop maps back to its root session', () => {
  const headers = { 'x-claude-code-session-id': SESSION, 'x-claude-code-agent-id': 'agent-7' }
  assert.equal(refusalSessionId({ inbound: req('hi'), headers }), SESSION)
})

test('no session or a too-short id yields no key', () => {
  assert.equal(refusalSessionId({ inbound: req('hi'), headers: {} }), '')
  assert.equal(refusalSessionId({ inbound: req('hi'), headers: { 'x-claude-code-session-id': 'abc' } }), '')
})

test('session block policy defaults on and is independent of the prompt guard switch', () => {
  const policy = refusalGuardPolicy(memorySettings({ refusal_guard_enabled: false }).get)
  assert.equal(policy.enabled, false)
  assert.equal(policy.session_block_enabled, true)
  const off = refusalGuardPolicy(memorySettings({ [REFUSAL_SESSION_BLOCK_SETTING]: false }).get)
  assert.equal(off.session_block_enabled, false)
})

test('panel patch toggles the session block and rejects non-booleans', () => {
  const settings = memorySettings()
  assert.equal(applyRefusalGuardPatch(settings, { session_block_enabled: false }).ok, true)
  assert.equal(settings.get(REFUSAL_SESSION_BLOCK_SETTING), false)
  assert.equal(applyRefusalGuardPatch(settings, { session_block_enabled: 'no' }).ok, false)
})

test('a blocked session is refused before any other layer, with a new prompt and the prompt guard off', async () => {
  await withDb(async (db) => {
    const sessions = new RefusalSessionBlocksRepo(db)
    sessions.block({ sessionId: SESSION, requestId: 'r1', model: 'claude-opus-5-5', preview: 'museum layout' })
    const headers = { 'x-claude-code-session-id': SESSION }
    const inbound = req('a completely different follow-up turn')
    const policy = { enabled: false, session_block_enabled: true }
    const decision = await evaluateProtocolIntercept({
      inbound,
      body: inbound,
      headers,
      policy,
      sessions,
      requestId: 'r2',
    })
    assert.equal(decision.action, 'block')
    assert.equal(decision.kind, 'session')
    assert.equal(decision.final_state, 'refusal_session')
    assert.equal(decision.error.status, 400)
    assert.equal(decision.error.body.error.details.blocked_by, 'session')
    assert.equal(decision.error.body.error.details.retryable, false)
    commitProtocolBlock(decision, { sessions, policy, requestId: 'r2' })
    assert.equal(sessions.get(SESSION).hit_count, 1)
  })
})

test('sub-agent hops of a blocked session are blocked too; other sessions pass', async () => {
  await withDb(async (db) => {
    const sessions = new RefusalSessionBlocksRepo(db)
    sessions.block({ sessionId: SESSION })
    const inbound = req('sub-agent task')
    const policy = { enabled: false, session_block_enabled: true }
    const sub = await evaluateProtocolIntercept({
      inbound,
      body: inbound,
      headers: { 'x-claude-code-session-id': SESSION, 'x-claude-code-agent-id': 'agent-1' },
      policy,
      sessions,
      requestId: 'r3',
    })
    assert.equal(sub.kind, 'session')
    const other = matchRefusalSession({
      inbound,
      headers: { 'x-claude-code-session-id': 'ffffffff-1111-4222-8333-444444444444' },
      sessions,
    })
    assert.equal(other, null)
  })
})

test('switching the session block off lets the session through', async () => {
  await withDb(async (db) => {
    const sessions = new RefusalSessionBlocksRepo(db)
    sessions.block({ sessionId: SESSION })
    const inbound = req('next turn')
    const decision = await evaluateProtocolIntercept({
      inbound,
      body: inbound,
      headers: { 'x-claude-code-session-id': SESSION },
      policy: { enabled: false, session_block_enabled: false },
      sessions,
      requestId: 'r4',
    })
    assert.notEqual(decision.kind, 'session')
  })
})

test('repo keeps the first source, counts hits, removes and clears', async () => {
  await withDb((db) => {
    const sessions = new RefusalSessionBlocksRepo(db)
    sessions.block({ sessionId: SESSION, requestId: 'first', accountId: 'acct-1' })
    sessions.block({ sessionId: SESSION, requestId: 'second', accountId: 'acct-2' })
    const row = sessions.get(SESSION)
    assert.equal(row.source_request_id, 'first')
    assert.equal(row.account_id, 'acct-1')
    sessions.hit(SESSION)
    assert.equal(sessions.get(SESSION).hit_count, 1)
    assert.equal(sessions.count(), 1)
    assert.equal(sessions.remove(SESSION), true)
    assert.equal(sessions.get(SESSION), null)
    sessions.block({ sessionId: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee' })
    assert.equal(sessions.clear(), 1)
  })
})

test('an auto-mode classifier refusal stays on that request; the conversation itself still blocks', async () => {
  const { refusalSessionBlockDecision } = await import('../../src/lib/protocol/handle-protocol.mjs')
  const classifier = { purpose: 'auto_mode_classifier', format: 'xml', stage: 'xml_s2' }
  for (const reason of ['upstream:usage_policy', 'upstream:flagged_session']) {
    assert.deepEqual(refusalSessionBlockDecision(reason, classifier), { block: false, skipped: 'auto_mode_classifier' })
    assert.deepEqual(refusalSessionBlockDecision(reason, null), { block: true })
  }
  for (const reason of ['', 'upstream:configured_policy']) {
    assert.deepEqual(refusalSessionBlockDecision(reason, classifier), { block: false })
    assert.deepEqual(refusalSessionBlockDecision(reason, null), { block: false })
  }
})

test('JEV bypass and ordinary requests both check the active session before dispatch', async () => {
  const headers = { 'x-claude-code-session-id': SESSION }
  for (const id of ['key-a', 'key-b']) {
    const sessions = new Map()
    const args = {
      req: { headers, apiKeyRecord: { id } },
      inbound: req('Check the session'),
      policy: refusalGuardPolicy(memorySettings().get),
      jev: { enabled: false, bypass_api_key_id: 'key-a' },
      sessions,
    }
    const allowed = await runUnifiedPreDispatch(args)
    assert.equal(allowed.action, 'allow')
    assert.equal(JSON.parse(allowed.intercept).by === 'jev-bypass', id === 'key-a')

    sessions.set(SESSION, { session_id: SESSION, reason: 'upstream:usage_policy' })
    const blocked = await runUnifiedPreDispatch(args)
    assert.equal(blocked.action, 'block')
    assert.equal(blocked.status, 400)
    assert.equal(blocked.error_code, 'refusal_guard')
    assert.equal(blocked.raw.kind, 'session')
  }
})

test('JEV bypass preserves the 10 minute upstream 400 ban only for the affected session', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const policy = refusalGuardPolicy(memorySettings().get)
    const now = Date.now()
    const inbound = req('Check custom_regex_sample_42')
    const headers = { 'x-claude-code-session-id': SESSION }
    const request = { apiKeyRecord: { id: 'key-a' }, headers }
    const args = {
      req: request,
      inbound,
      policy,
      devices,
      sessions,
      repo: new RefusalGuardsRepo(db),
      jev: {
        enabled: true,
        hard_regex_enabled: true,
        patterns: ['custom_regex_sample_42'],
        bypass_api_key_id: 'key-a',
      },
      now,
    }
    const first = await runUnifiedPreDispatch(args)
    assert.equal(first.action, 'allow')
    assert.equal(JSON.parse(first.intercept).by, 'jev-bypass')
    assert.equal(devices.count(), 0)

    const ban = recordUpstream400SessionBlock({
      inbound,
      headers,
      identity: refusalAuditIdentity({ inbound, headers, principal: riskPrincipal(request) }),
      result: { ok: false, status: 400, upstreamStatus: 400, body: { error: { message: 'bad schema' } } },
      policy,
      devices,
      now,
    })
    assert.equal(ban.subject_kind, 'session')
    assert.equal(ban.session_id, SESSION)
    assert.match(ban.reason, /^upstream_400:/)
    assert.equal(Date.parse(ban.expires_at), now + 10 * 60_000)

    const retry = await runUnifiedPreDispatch({ ...args, now: now + 60_000 })
    assert.equal(retry.action, 'block')
    assert.equal(retry.status, 400)
    assert.equal(retry.error.body.error.code, 'refusal_guard')
    assert.equal(retry.final_state, 'refusal_session')
    assert.equal(devices.get(ban.device_id).hit_count, 1)

    const other = await runUnifiedPreDispatch({
      ...args,
      headers: { 'x-claude-code-session-id': 'other-session-1234' },
      now: now + 60_000,
    })
    assert.equal(other.action, 'allow')
    assert.equal(JSON.parse(other.intercept).by, 'jev-bypass')
    const expired = await runUnifiedPreDispatch({ ...args, now: now + 10 * 60_000 })
    assert.equal(expired.action, 'allow')
  })
})

test('any upstream HTTP 400 blocks only that session for 10m, counts intercepted hits, isolates tenants/devices, and expires cleanly', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const start = Date.parse('2026-11-28T10:00:00.000Z')
    const headers = { 'x-claude-code-session-id': SESSION, 'x-machine-id': 'dev-400-1' }
    const inbound = req('turn causing upstream 400')
    const policyOff = { enabled: false, device_block_enabled: false, session_block_enabled: true }
    const identity = { deviceId: 'dev-400-1', sessionId: '', principal: 'user:tenant-a' }

    const logBag = {}
    const reason = observeUpstreamRisk({
      inbound,
      body: inbound,
      headers,
      identity,
      result: { status: 400, body: { error: { type: 'invalid_request_error', message: 'invalid tool_use_id' } } },
      logBag,
      requestId: 'req-400-1',
      policy: policyOff,
      devices,
      now: start,
    })
    assert.equal(reason, '')
    assert.equal(logBag.audit_upstream_400, true)
    assert.equal(logBag.error_details.punishment, 'session_10m_400')

    const stored = devices.findBan({ ...identity, sessionId: SESSION }, start)
    assert.ok(stored)
    assert.equal(stored.subject_kind, 'session')
    assert.equal(stored.reason, upstream400ReasonFor('tool_pair_broken'))
    assert.equal(stored.violations, 1)
    assert.equal(stored.hit_count, 0)
    assert.equal(stored.expires_at, new Date(start + UPSTREAM_400_SESSION_BLOCK_MS).toISOString())
    assert.equal(logBag.error_details.upstream_400_category, 'tool_pair_broken')
    assert.equal(logBag.error_details.upstream_400_action, 'session_10m')

    // Subsequent retries (including sub-agent hops) are blocked even with refusal guard / device block disabled,
    // and each intercepted attempt increments hit_count.
    const d1 = await runProtocolIntercept({
      inbound: req('client retry #1'),
      body: req('client retry #1'),
      headers,
      identity,
      policy: policyOff,
      devices,
      requestId: 'req-400-2',
      now: start + 5_000,
    })
    assert.equal(d1.action, 'block')
    assert.equal(d1.final_state, 'refusal_session')
    assert.equal(d1.error.status, 400)
    assert.equal(d1.error.body.error.code, 'refusal_guard')
    assert.equal(d1.error.body.error.details.blocked_by, 'session')
    assert.equal(d1.error.body.error.details.upstream_400_category, 'tool_pair_broken')
    assert.match(d1.error.body.error.message, /工具调用历史配对损坏/)
    assert.equal(d1.error.body.error.details.retryable, false)
    assert.equal(d1.error.body.error.details.expires_at, stored.expires_at)
    assert.equal(devices.get(stored.device_id).hit_count, 1)

    const dSub = await runProtocolIntercept({
      inbound: req('sub-agent retry #2'),
      body: req('sub-agent retry #2'),
      headers: { ...headers, 'x-claude-code-agent-id': 'agent-sub-9' },
      identity,
      policy: policyOff,
      devices,
      requestId: 'req-400-3',
      now: start + UPSTREAM_400_SESSION_BLOCK_MS - 1,
    })
    assert.equal(dSub.action, 'block')
    assert.equal(dSub.final_state, 'refusal_session')
    assert.equal(devices.get(stored.device_id).hit_count, 2)

    // Same device with a different session passes; different tenant with the same session passes.
    const otherSession = await runProtocolIntercept({
      inbound: req('fresh session'),
      body: req('fresh session'),
      headers: { 'x-claude-code-session-id': 'ffffffff-1111-4222-8333-444444444444', 'x-machine-id': 'dev-400-1' },
      identity,
      policy: policyOff,
      devices,
      requestId: 'req-other-sess',
      now: start + 10_000,
    })
    assert.equal(otherSession.action, 'pass')

    const otherTenant = await runProtocolIntercept({
      inbound: req('same session on other tenant'),
      body: req('same session on other tenant'),
      headers,
      identity: { deviceId: 'dev-400-1', sessionId: '', principal: 'user:tenant-b' },
      policy: policyOff,
      devices,
      requestId: 'req-other-tenant',
      now: start + 10_000,
    })
    assert.equal(otherTenant.action, 'pass')

    // Disabling session_block_enabled lets the session pass.
    const disabled = await runProtocolIntercept({
      inbound: req('session block off'),
      body: req('session block off'),
      headers,
      identity,
      policy: { enabled: false, device_block_enabled: false, session_block_enabled: false },
      devices,
      requestId: 'req-disabled',
      now: start + 10_000,
    })
    assert.equal(disabled.action, 'pass')

    // At exactly +10m, the temporary block expires automatically.
    const afterExpiry = await runProtocolIntercept({
      inbound: req('after 10m'),
      body: req('after 10m'),
      headers,
      identity,
      policy: policyOff,
      devices,
      requestId: 'req-after-expiry',
      now: start + UPSTREAM_400_SESSION_BLOCK_MS,
    })
    assert.equal(afterExpiry.action, 'pass')

    // Another upstream 400 after expiry re-blocks for 10m and increments violations (1 -> 2), keeping hit_count.
    const reblocked = recordUpstream400SessionBlock({
      inbound,
      body: inbound,
      headers,
      identity,
      result: { status: 400, body: { error: { message: 'another bad request' } } },
      policy: policyOff,
      devices,
      requestId: 'req-400-again',
      now: start + UPSTREAM_400_SESSION_BLOCK_MS + 1_000,
    })
    assert.equal(reblocked.violations, 2)
    assert.equal(reblocked.hit_count, 2)
    assert.equal(
      reblocked.expires_at,
      new Date(start + UPSTREAM_400_SESSION_BLOCK_MS + 1_000 + UPSTREAM_400_SESSION_BLOCK_MS).toISOString(),
    )
  })
})

test('upstream 400 session block handles Codex prompt_cache_key, skips non-upstream/classifier cases, and never downgrades permanent bans', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const start = Date.parse('2026-11-28T11:00:00.000Z')
    const codexBody = {
      model: 'gpt-5.4',
      prompt_cache_key: 'codex-cache-session-001',
      input: [{ role: 'user', content: 'hi' }],
    }
    const policy = { enabled: false, session_block_enabled: true }
    const principalIdentity = { principal: 'user:codex' }

    // Non-upstream / skipped cases must NOT create a block.
    assert.equal(
      recordUpstream400SessionBlock({
        inbound: codexBody,
        identity: principalIdentity,
        result: { status: 400, upstreamExecutions: 0 },
        policy,
        devices,
        now: start,
      }),
      null,
    )
    assert.equal(
      recordUpstream400SessionBlock({
        inbound: codexBody,
        identity: principalIdentity,
        result: { status: 400, transportError: true },
        policy,
        devices,
        now: start,
      }),
      null,
    )
    assert.equal(
      recordUpstream400SessionBlock({
        inbound: codexBody,
        identity: principalIdentity,
        result: { status: 400, via: 'kernel-preflight' },
        policy,
        devices,
        now: start,
      }),
      null,
    )
    assert.equal(
      recordUpstream400SessionBlock({
        inbound: codexBody,
        identity: principalIdentity,
        result: { status: 400 },
        classifier: { purpose: 'auto_mode_classifier' },
        policy,
        devices,
        now: start,
      }),
      null,
    )
    assert.equal(devices.count(), 0)

    // Real upstream 400 on Codex blocks via prompt_cache_key.
    const ban = recordUpstream400SessionBlock({
      inbound: codexBody,
      identity: principalIdentity,
      result: { ok: false, status: 400, body: { error: { code: 'invalid_request_error', message: 'bad schema' } } },
      policy,
      devices,
      requestId: 'codex-400-1',
      now: start,
    })
    assert.equal(ban.subject_kind, 'session')
    assert.equal(ban.session_id, 'codex-cache-session-001')

    const blocked = await runProtocolIntercept({
      inbound: codexBody,
      body: codexBody,
      identity: principalIdentity,
      policy,
      devices,
      requestId: 'codex-400-2',
      now: start + 1_000,
    })
    assert.equal(blocked.action, 'block')
    assert.equal(blocked.final_state, 'refusal_session')
    assert.equal(devices.get(ban.device_id).hit_count, 1)

    // Permanent session ban must never be downgraded to a 10m cooldown by a subsequent 400.
    const permIdentity = { deviceId: 'dev-perm', sessionId: 'perm-session-001', principal: 'user:perm' }
    devices.recordViolation(permIdentity, {
      requestId: 'perm-1',
      reason: 'jev:usage_policy',
      steps: [10, 60, 0],
      now: start,
    })
    const before = devices.findBan(permIdentity, start)
    assert.equal(before.subject_kind, 'session')
    assert.equal(before.expires_at, null)

    const after = recordUpstream400SessionBlock({
      inbound: req('follow-up 400'),
      identity: permIdentity,
      result: { ok: false, status: 400, body: { error: { message: 'bad request' } } },
      policy,
      devices,
      requestId: 'perm-400',
      now: start + 2_000,
    })
    assert.equal(after.expires_at, null)
    assert.equal(after.reason, 'jev:usage_policy')
  })
})

function makeMockRes() {
  const res = new EventEmitter()
  res.headers = {}
  res.statusCode = 200
  res.body = null
  res.headersSent = false
  res.writableEnded = false
  res.destroyed = false
  res.closed = false
  res.setHeader = (k, v) => {
    res.headers[String(k).toLowerCase()] = v
  }
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    res.headersSent = true
    for (const [k, v] of Object.entries(headers)) res.headers[String(k).toLowerCase()] = v
  }
  res.write = () => {
    res.headersSent = true
    return true
  }
  res.end = () => {
    res.headersSent = true
    res.writableEnded = true
    res.closed = true
    res.emit('finish')
    res.emit('close')
  }
  return res
}

function respondJsonWithRetryHeader(res, status, payload) {
  res.statusCode = status
  res.body = payload
  const headers = { 'content-type': 'application/json; charset=utf-8' }
  if (payload?.error?.details?.retryable === false) headers['x-should-retry'] = 'false'
  res.writeHead(status, headers)
  res.end()
  return payload
}

test('handleProtocol blocks session for 10m only on terminal upstream 400 and not when failover retry succeeds', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const settings = memorySettings({ refusal_guard_enabled: false, refusal_device_block_enabled: false })
    const projectDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-proto-400-'))
    let upstreamRuns = 0
    let mode = 'repair_succeeds'

    try {
      const { handleProtocol } = createHandleProtocol({
        cfg: {
          paths: { project: projectDir },
          limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
          rewrite: { enabled: false },
          intercept: { rules: [] },
          distill: null,
        },
        stats: { requests: 0, errors: 0, by_route: {} },
        requestLog: { start: () => ({ request_id: `req-${upstreamRuns}`, t0: Date.now() }), finish: () => {} },
        requireAuth: () => true,
        readBody: async (r) => r.body,
        json: respondJsonWithRetryHeader,
        writeSSEHeaders: () => {},
        getRouting: () => ({}),
        settings,
        refusalDevices: devices,
        refusalSessions: sessions,
        failoverRunner: {
          async run({ onUpstreamRisk }) {
            upstreamRuns += 1
            if (mode === 'repair_succeeds') {
              const first400 = {
                ok: false,
                status: 400,
                upstreamStatus: 400,
                body: { error: { type: 'invalid_request_error', message: 'unexpected tool_use_id' } },
              }
              onUpstreamRisk?.(first400)
              const recovered = {
                ok: true,
                status: 200,
                upstreamStatus: 200,
                attemptCount: 2,
                finalState: 'verified',
                body: {
                  id: 'msg_1',
                  type: 'message',
                  role: 'assistant',
                  model: 'claude-sonnet-4-6',
                  content: [{ type: 'text', text: 'ok' }],
                  stop_reason: 'end_turn',
                  usage: { input_tokens: 1, output_tokens: 1 },
                },
              }
              onUpstreamRisk?.(recovered)
              return recovered
            }
            if (mode === 'api_refusal') {
              const refused = {
                ok: false,
                status: 403,
                upstreamStatus: 403,
                body: { error: { message: 'API Error: refusal' } },
              }
              onUpstreamRisk?.(refused)
              return refused
            }
            if (mode === 'kyc_400') {
              const kyc400 = {
                ok: false,
                status: 400,
                upstreamStatus: 400,
                attemptCount: 1,
                finalState: 'upstream_error',
                body: {
                  error: { type: 'invalid_request_error', message: 'Identity verification is required to continue.' },
                },
              }
              onUpstreamRisk?.(kyc400)
              return kyc400
            }
            if (mode === 'responses_overload_400') {
              const overload400 = {
                ok: false,
                status: 400,
                upstreamStatus: 400,
                attemptCount: 1,
                finalState: 'upstream_error',
                body: {
                  response: {
                    error: {
                      type: 'server_error',
                      code: 'server_is_overloaded',
                      message: 'The server is overloaded, please retry later',
                    },
                  },
                },
              }
              onUpstreamRisk?.(overload400)
              return overload400
            }
            const terminal400 = {
              ok: false,
              status: 400,
              upstreamStatus: 400,
              attemptCount: 1,
              finalState: 'upstream_error',
              body: { error: { type: 'invalid_request_error', message: 'invalid request payload' } },
            }
            onUpstreamRisk?.(terminal400)
            return terminal400
          },
        },
        stickyRouter: null,
        apiKeyStore: { acquire: () => ({ ok: true }), release: () => {} },
        accountQuota: { ingestHeaders: () => {} },
        groupsRepo: { rateMultiplier: () => 1 },
      })

      const makeReq = (sessionId, text = 'hello') =>
        Object.assign(new EventEmitter(), {
          method: 'POST',
          url: '/v1/messages',
          headers: { 'x-claude-code-session-id': sessionId },
          body: { model: 'claude-sonnet-4-6', max_tokens: 64, messages: [{ role: 'user', content: text }] },
          apiKeyKind: 'managed',
          apiKeyRecord: { id: 'key-proto-1', group_id: 1, group_type: 'anthropic' },
        })

      // 1. Intermediate 400 that recovers to 200 must NOT block the session.
      const resOk1 = makeMockRes()
      await handleProtocol(makeReq('session-recover-0001'), resOk1, 'anthropic.messages', '/v1/messages')
      assert.equal(resOk1.statusCode, 200)
      assert.equal(upstreamRuns, 1)
      assert.equal(devices.count(), 0)

      const resOk2 = makeMockRes()
      await handleProtocol(makeReq('session-recover-0001', 'second turn'), resOk2, 'anthropic.messages', '/v1/messages')
      assert.equal(resOk2.statusCode, 200)
      assert.equal(upstreamRuns, 2)

      // 2. Terminal upstream 400 blocks that session for 10m; subsequent turns never hit upstream and increment hit_count.
      mode = 'terminal_400'
      const resFail = makeMockRes()
      await handleProtocol(makeReq('session-terminal-0001'), resFail, 'anthropic.messages', '/v1/messages')
      assert.equal(resFail.statusCode, 400)
      assert.equal(upstreamRuns, 3)
      const ban = devices.findBan({ principal: 'key:key-proto-1', sessionId: 'session-terminal-0001' })
      assert.ok(ban)
      assert.equal(ban.reason, upstream400ReasonFor('unknown'))
      assert.equal(ban.hit_count, 0)

      const resBlocked1 = makeMockRes()
      await handleProtocol(
        makeReq('session-terminal-0001', 'retry 1'),
        resBlocked1,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(resBlocked1.statusCode, 400)
      assert.equal(resBlocked1.headers['x-should-retry'], 'false')
      assert.equal(resBlocked1.body.error.code, 'refusal_guard')
      assert.equal(resBlocked1.body.error.details.blocked_by, 'session')
      assert.equal(upstreamRuns, 3)
      assert.equal(devices.get(ban.device_id).hit_count, 1)

      const resBlocked2 = makeMockRes()
      await handleProtocol(
        makeReq('session-terminal-0001', 'retry 2'),
        resBlocked2,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(resBlocked2.statusCode, 400)
      assert.equal(upstreamRuns, 3)
      assert.equal(devices.get(ban.device_id).hit_count, 2)

      // 3. Production protocol entry: KYC 400 and OpenAI Responses nested overload 400 must NOT block caller session.
      mode = 'kyc_400'
      const resKyc1 = makeMockRes()
      await handleProtocol(makeReq('session-kyc-0001'), resKyc1, 'anthropic.messages', '/v1/messages')
      assert.equal(resKyc1.statusCode, 400)
      assert.equal(upstreamRuns, 4)
      assert.equal(devices.findBan({ principal: 'key:key-proto-1', sessionId: 'session-kyc-0001' }), null)
      const resKyc2 = makeMockRes()
      await handleProtocol(
        makeReq('session-kyc-0001', 'retry after kyc'),
        resKyc2,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(upstreamRuns, 5)

      mode = 'responses_overload_400'
      const resOv1 = makeMockRes()
      await handleProtocol(makeReq('session-overload-0001'), resOv1, 'anthropic.messages', '/v1/messages')
      assert.equal(resOv1.statusCode, 400)
      assert.equal(upstreamRuns, 6)
      assert.equal(devices.findBan({ principal: 'key:key-proto-1', sessionId: 'session-overload-0001' }), null)
      const resOv2 = makeMockRes()
      await handleProtocol(
        makeReq('session-overload-0001', 'retry after overload'),
        resOv2,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(upstreamRuns, 7)

      // Immediate error mapping must receive the independently persisted session penalty.
      mode = 'api_refusal'
      for (const sessionEnabled of [true, false]) {
        settings.set(REFUSAL_SESSION_BLOCK_SETTING, sessionEnabled)
        const sessionId = `session-refusal-${sessionEnabled}`
        const response = makeMockRes()
        await handleProtocol(makeReq(sessionId), response, 'anthropic.messages', '/v1/messages')
        assert.equal(response.statusCode, 400)
        assert.equal(!!sessions.get(sessionId), sessionEnabled)
        assert.match(response.body.error.message, sessionEnabled ? /已封锁当前会话/ : /本次请求已拒绝/)
        assert.doesNotMatch(response.body.error.message, /设备/)
      }
    } finally {
      fs.rmSync(projectDir, { recursive: true, force: true })
    }
  })
})

test('Gemini public route blocks session for 10m on upstream 400 and intercepts subsequent requests with hit_count', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    let streamCalls = 0
    const scheduler = {
      async catalog() {
        return { models: [{ id: 'gemini-4-neon', object: 'model' }], accounts: [{ id: 'env-1' }] }
      },
      async stream() {
        streamCalls += 1
        if (streamCalls === 1) {
          const err = new Error('Invalid argument from Gemini upstream')
          err.code = 'gemini_invalid_request'
          err.status = 400
          err.upstreamStatus = 400
          throw err
        }
        return {
          model: 'gemini-4-neon',
          text: 'ok',
          parts: [{ kind: 'text', text: 'ok' }],
          stopReason: 'end_turn',
          usage: { input_tokens: 1, output_tokens: 1 },
        }
      },
    }
    const handler = createGeminiPublicHandler({
      json: respondJsonWithRetryHeader,
      readBody: async (r) => r.body,
      scheduler,
      settings: memorySettings({ refusal_guard_enabled: false, refusal_device_block_enabled: false }),
      refusalDevices: devices,
      refusalSessions: sessions,
    })

    const makeGemReq = (sessionId, text = 'hello') =>
      Object.assign(new EventEmitter(), {
        method: 'POST',
        url: '/v1beta/models/gemini-4-neon:generateContent',
        headers: { 'x-session-id': sessionId },
        body: { contents: [{ role: 'user', parts: [{ text }] }] },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-gem-400', group_type: 'gemini', group_id: 1 },
      })

    const res1 = makeMockRes()
    await handler(makeGemReq('gem-session-400-01'), res1)
    assert.equal(res1.statusCode, 400)
    assert.equal(res1.headers['x-should-retry'], 'false')
    assert.match(res1.body?.error?.message, /^上游不支持.*已临时封禁至/)
    assert.equal(streamCalls, 1)
    const ban = devices.findBan({ principal: 'key:key-gem-400', sessionId: 'gem-session-400-01' })
    assert.ok(ban)
    assert.equal(ban.reason, `${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:unknown`)
    assert.equal(ban.hit_count, 0)

    const res2 = makeMockRes()
    await handler(makeGemReq('gem-session-400-01', 'retry on blocked session'), res2)
    assert.equal(res2.statusCode, 400)
    assert.equal(res2.headers['x-should-retry'], 'false')
    assert.equal(res2.body?.error?.message, res1.body?.error?.message)
    assert.equal(streamCalls, 1)
    assert.equal(devices.get(ban.device_id).hit_count, 1)

    const resOther = makeMockRes()
    await handler(makeGemReq('gem-session-400-02', 'different session'), resOther)
    assert.equal(resOther.statusCode, 200)
    assert.equal(streamCalls, 2)
  })
})

test('Gemini host HTTP 400 reports a session block only when one exists (#4031)', async (context) => {
  if (process.platform !== 'linux' || process.arch !== 'x64') {
    context.skip('Gemini host transport is linux/x64 only')
    return
  }
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const rawUpstream = 'RAW-UPSTREAM-4031 Request contains an invalid argument.'
    let hostStatus = 400
    const hostStatuses = []
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-gem-400-4031-'))
    const sockPath = path.join(dir, 'control.sock')
    const host = http.createServer((hReq, hRes) => {
      hReq.resume()
      hReq.on('end', () => {
        hRes.once('finish', () => hostStatuses.push(hRes.statusCode))
        if (hostStatus === 200) {
          hRes.writeHead(200, { 'content-type': 'text/event-stream' })
          hRes.end(
            `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }] })}\n\n`,
          )
          return
        }
        hRes.writeHead(hostStatus, { 'content-type': 'application/json', connection: 'close' })
        hRes.end(JSON.stringify({ code: 'gemini_invalid_request', message: rawUpstream, upstream_status: hostStatus }))
      })
    })
    await new Promise((resolve, reject) => {
      host.once('error', reject)
      host.listen(sockPath, resolve)
    })
    const prevSock = process.env.KIN_GEMINI_HOST_SOCKET
    process.env.KIN_GEMINI_HOST_SOCKET = sockPath
    context.after(async () => {
      if (prevSock === undefined) delete process.env.KIN_GEMINI_HOST_SOCKET
      else process.env.KIN_GEMINI_HOST_SOCKET = prevSock
      host.closeAllConnections?.()
      await new Promise((resolve) => host.close(resolve))
      fs.rmSync(dir, { recursive: true, force: true })
    })

    const model = 'gemini-4-hydrogen-low'
    const env = {
      id: 'env-4031',
      name: 'env-4031',
      proxy_id: 'px-env-4031',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming', 'multi_turn', 'generation_config'],
      models: [model],
      account: { state: 'ok', checked_at: '2026-12-12T00:00:00Z', quotas: [], quota_groups: [] },
    }
    const scheduler = createGeminiScheduler({
      schedulerRuntime: createMockSchedulerRuntime(),
      rateLimitRetryDelayMs: 0,
      sameAccountRetryDelayMs: 0,
      resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: [env] }
        if (op === 'get') return payload?.id === env.id ? env : null
        return {}
      },
      callHostStream: callGeminiHostStream,
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 0 } } }),
    })
    const settings = memorySettings({
      refusal_guard_enabled: false,
      refusal_device_block_enabled: false,
      refusal_session_block_enabled: true,
      refusal_upstream_400_block_enabled: false,
    })
    let banWrites = 0
    const blockSession = devices.blockSession.bind(devices)
    devices.blockSession = (...args) => {
      banWrites += 1
      return blockSession(...args)
    }
    const handler = createGeminiPublicHandler({
      json: respondJsonWithRetryHeader,
      readBody: async (request) => request.body,
      scheduler,
      settings,
      refusalDevices: devices,
      refusalSessions: sessions,
    })
    const googleUrl = `/v1beta/models/${model}:generateContent`
    const send = async (sid, url = googleUrl) => {
      const before = hostStatuses.length
      const res = makeMockRes()
      await handler(
        Object.assign(new EventEmitter(), {
          method: 'POST',
          url,
          headers: sid ? { 'x-session-id': sid } : {},
          body:
            url === googleUrl
              ? { contents: [{ role: 'user', parts: [{ text: 'hello 4031' }] }] }
              : { model, max_tokens: 64, messages: [{ role: 'user', content: 'hello 4031' }] },
          apiKeyKind: 'managed',
          apiKeyRecord: { id: 'key-gem-4031', group_type: 'gemini', group_id: 1 },
        }),
        res,
      )
      assert.deepEqual(hostStatuses.slice(before), [hostStatus], `${url}: one host response`)
      return res
    }
    const assertNoBlockClaim = async (sid, label, url = googleUrl) => {
      const res = await send(sid, url)
      assert.equal(banWrites, 0, label)
      assert.equal(res.statusCode, 400, label)
      const error = res.body?.error
      assert.ok(error, `${label}: error body`)
      const google = url === googleUrl
      if (google) {
        assert.equal(error.status, 'INVALID_ARGUMENT', label)
        assert.equal(error.code, 400, label)
      } else {
        assert.equal(error.type, 'invalid_request_error', label)
      }
      assert.equal(google ? error.details[0].reason : error.code, 'gemini_invalid_request', label)
      assert.match(error.message, /^上游不支持/, label)
      assert.doesNotMatch(error.message, /封|锁|新会话|稍后|停止重试/, label)
      assert.doesNotMatch(JSON.stringify(res.body), /RAW-UPSTREAM-4031/, `${label}: raw upstream text`)
      const details = google ? error.details[0].metadata : error.details
      assert.deepEqual(details, { gemini_upstream_unsupported_category: 'unknown' }, label)
      assert.equal(res.headers['x-should-retry'], undefined, label)
    }

    await assertNoBlockClaim('gem-4031-off-default', 'switch off / default copy')
    assert.equal(devices.findBan({ principal: 'key:key-gem-4031', sessionId: 'gem-4031-off-default' }), null)

    settings.set('risk_audit_policy', { commercial_400_notice_enabled: true, commercial_400_preset: 'concise' })
    await assertNoBlockClaim('gem-4031-off-concise', 'switch off / concise preset')
    await assertNoBlockClaim('gem-4031-off-concise-msg', 'switch off / concise preset / messages', '/v1/messages')

    settings.set('refusal_upstream_400_block_enabled', true)
    await assertNoBlockClaim('', 'switch on / no session')
    assert.deepEqual(hostStatuses, [400, 400, 400, 400])

    hostStatus = 200
    const followUp = await send('gem-4031-off-default')
    assert.equal(followUp.statusCode, 200)
    assert.equal(hostStatuses.length, 5)

    hostStatus = 400
    const banned = await send('gem-4031-on-session', '/v1/messages')
    assert.equal(banWrites, 1)
    assert.equal(banned.statusCode, 400)
    assert.equal(banned.body?.error?.type, 'policy_blocked')
    assert.equal(banned.body?.error?.details?.blocked_by, 'session')
    assert.match(banned.body?.error?.message, /当前会话已临时封锁/)
    assert.ok(banned.body?.error?.details?.expires_at)
    assert.equal(banned.headers['x-should-retry'], 'false')
    const ban = devices.findBan({ principal: 'key:key-gem-4031', sessionId: 'gem-4031-on-session' })
    assert.equal(ban?.reason, `${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:unknown`)
  })
})

test('classifyUpstream400 separates non-session exclusions from session-blocking categories across Claude, Codex, and Gemini', () => {
  const mk = (message, { code, type, extra = {} } = {}) => ({
    ok: false,
    status: 400,
    upstreamStatus: 400,
    body: { error: { ...(type ? { type } : {}), ...(code ? { code } : {}), message } },
    ...extra,
  })

  // 1. Cleaned / Excluded categories — MUST NOT block caller session.
  const skippedCases = [
    ['account_disabled', mk('This organization has been disabled.')],
    ['account_disabled', mk('OAuth authentication is currently not allowed for this organization.')],
    ['account_disabled', mk('Identity verification is required before accessing this API.')],
    ['account_disabled', mk('Workspace has been deactivated', { code: 'deactivated_workspace' })],
    [
      'account_disabled',
      {
        ok: false,
        status: 400,
        upstreamStatus: 400,
        body: { response: { error: { code: 'deactivated_workspace', message: 'Workspace has been deactivated' } } },
      },
    ],
    ['account_disabled', mk('Country, region, or territory not supported')],
    ['auth_credential', mk('OAuth token has been revoked', { code: 'token_revoked' })],
    ['auth_credential', mk('Invalid x-api-key provided', { type: 'authentication_error' })],
    ['auth_credential', mk('Refresh failed', { extra: { credential_ensure_failed: true } })],
    ['upstream_overloaded', mk('The server is overloaded, please retry later', { code: 'server_is_overloaded' })],
    ['upstream_overloaded', mk('Please slow down', { code: 'slow_down' })],
    ['upstream_overloaded', mk('The selected model is at capacity. Please try again shortly.')],
    [
      'upstream_overloaded',
      mk(
        'An error occurred while processing your request. You can retry your request, or contact us through our help center at help.openai.com if the error persists. Please include the request ID req_123.',
      ),
    ],
    [
      'upstream_overloaded',
      {
        ok: false,
        status: 400,
        upstreamStatus: 400,
        body: {
          response: {
            error: {
              type: 'server_error',
              code: 'server_is_overloaded',
              message: 'The server is overloaded, please retry later',
            },
          },
        },
      },
    ],
    ['billing_credit', mk('Your credit balance is too low to access the Anthropic API.')],
    ['billing_credit', mk('Extra usage required to access this model.')],
    ['billing_credit', mk("You've hit your limit for this billing period.")],
    ['model_unavailable', mk("The model 'claude-99-ghost' does not exist or you do not have access to it.")],
    ['model_unavailable', mk('Unknown model id', { code: 'model_not_found' })],
    ['gateway_local', mk('Kernel rejected envelope', { code: 'invalid_kernel_request' })],
    ['gateway_local', mk('License expired', { code: 'license_expired' })],
    // #2508: a stale Responses reference must not block the session, or the client's
    // recovery request (same session, full input, no previous_response_id) is rejected too.
    ['state_reference_invalid', mk("Item with id 'rs_123' not found", { code: 'item_not_found' })],
    ['state_reference_invalid', mk('previous_response_id resp_abc not found')],
    ['state_reference_invalid', mk('previous_response_id expired')],
    ['state_reference_invalid', mk('Invalid `previous_response_id`.')],
    ['state_reference_invalid', mk("Previous response with id 'resp_abc123' not found.")],
    // #3146: context overflow recovers in-place via `/compact` or history trimming in the same session.
    ['context_too_long', mk('prompt is too long: 215000 tokens > 200000 maximum')],
    ['context_too_long', mk('This model maximum context length is 128000 tokens', { code: 'context_length_exceeded' })],
    ['context_too_long', mk('The input token count exceeds the maximum number of tokens allowed 1048576.')],
  ]
  for (const [expectedCategory, result] of skippedCases) {
    const verdict = classifyUpstream400(result)
    assert.equal(verdict.category, expectedCategory, `expected ${expectedCategory} for ${JSON.stringify(result)}`)
    assert.equal(verdict.blockSession, false)
    assert.equal(verdict.group, 'skip')
    assert.equal(verdict.reason, '')
  }

  // 2. Session-poisoned / deterministic loop categories — MUST block session for 10m.
  const blockCases = [
    [
      'third_party_client',
      mk(
        'Third-party apps now draw from your extra usage, not your plan limits. Add more at claude.ai/settings/usage.',
      ),
    ],
    ['policy_refusal', mk('API Error: unable to respond to this request under our Usage Policy')],
    ['tool_pair_broken', mk('messages.4.content.0: unexpected `tool_use_id` found in `tool_result` blocks')],
    ['tool_pair_broken', mk('No tool output found for function call call_abc123')],
    ['tool_pair_broken', mk('Please ensure that function response turn comes immediately after a function call turn.')],
    ['thinking_history_broken', mk('Invalid signature in thinking block')],
    ['thinking_history_broken', mk('thinking.budget_tokens must be at least 1024', { code: 'thinking_incompatible' })],
    ['thinking_history_broken', mk('Function call is missing a thought_signature in functionCall parts')],
    ['search_or_cache_invalid', mk('A maximum of 4 blocks with cache_control may be provided.')],
    ['search_or_cache_invalid', mk('Invalid encrypted_content in search_result block')],
    ['media_invalid', mk('image dimensions exceed max allowed size for many-image requests: 2000 pixels')],
    ['media_invalid', mk('Could not process image: invalid base64 data')],
    ['message_structure_invalid', mk('messages: roles must alternate between "user" and "assistant"')],
    ['message_structure_invalid', mk('messages.2.content: text content blocks must be non-empty')],
    ['message_structure_invalid', mk('Please ensure that multiturn requests alternate between user and model.')],
    [
      'tool_schema_invalid',
      mk("Invalid schema for 'tools[0].parameters': Unsatisfiable schema", { code: 'invalid_json_schema' }),
    ],
    ['tool_schema_invalid', mk('tools.0.input_schema: extra inputs are not permitted')],
    ['tool_schema_invalid', mk('Invalid JSON payload received. Unknown name "foo" at contents[0]')],
    ['beta_or_header_invalid', mk('Unexpected value(s) `foo-2026` for the anthropic-beta header')],
    ['beta_or_header_invalid', mk('`temperature` is deprecated for this model')],
    ['unknown', mk('Some brand-new upstream 400 error wording')],
  ]
  for (const [expectedCategory, result] of blockCases) {
    const verdict = classifyUpstream400(result)
    assert.equal(verdict.category, expectedCategory, `expected ${expectedCategory} for ${JSON.stringify(result)}`)
    assert.equal(verdict.blockSession, true)
    assert.equal(verdict.group, 'session_block')
    assert.equal(verdict.reason, `upstream_400:${expectedCategory}`)
    assert.equal(upstream400CategoryFromReason(verdict.reason), expectedCategory)
    assert.ok(UPSTREAM_400_CATEGORIES[expectedCategory].label.length > 0)
  }

  // Legacy bare 'upstream_400' reason remains backward compatible.
  assert.equal(upstream400CategoryFromReason(UPSTREAM_400_SESSION_REASON), 'unknown')
})

test('recordUpstream400SessionBlock skips non-session 400s without banning and logs sanitized category/action details', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const start = Date.parse('2026-11-28T12:00:00.000Z')
    const headers = { 'x-claude-code-session-id': SESSION }
    const identity = { principal: 'user:clean' }
    const policy = { enabled: false, session_block_enabled: true }

    for (const [expectedCategory, body] of [
      ['account_disabled', { error: { message: 'This organization has been disabled.' } }],
      ['account_disabled', { error: { message: 'Identity verification is required to continue.' } }],
      ['billing_credit', { error: { message: 'Your credit balance is too low to access the Anthropic API.' } }],
      ['auth_credential', { error: { message: 'OAuth token has been revoked' } }],
      ['model_unavailable', { error: { message: "The model 'claude-unknown' does not exist." } }],
      [
        'upstream_overloaded',
        { error: { code: 'server_is_overloaded', message: 'The server is overloaded, please retry later' } },
      ],
      [
        'upstream_overloaded',
        {
          error: {
            message:
              'An error occurred while processing your request. You can retry your request at help.openai.com with request id req_9.',
          },
        },
      ],
      [
        'upstream_overloaded',
        {
          response: {
            error: {
              type: 'server_error',
              code: 'server_is_overloaded',
              message: 'The server is overloaded, please retry later',
            },
          },
        },
      ],
      [
        'context_too_long',
        {
          error: {
            type: 'invalid_request_error',
            message: 'prompt is too long: 1008693 tokens > 1000000 maximum',
          },
        },
      ],
    ]) {
      const logBag = {}
      const ban = recordUpstream400SessionBlock({
        inbound: req('hello'),
        headers,
        identity,
        result: { ok: false, status: 400, body },
        logBag,
        policy,
        devices,
        requestId: `req-skip-${expectedCategory}`,
        now: start,
      })
      assert.equal(ban, null)
      assert.equal(devices.count(), 0)
      assert.equal(logBag.risk_session_block_skipped, expectedCategory)
      assert.equal(logBag.error_details.upstream_400_category, expectedCategory)
      assert.equal(logBag.error_details.upstream_400_action, 'skipped')
      const sanitized = sanitizeErrorDetailsForLog(logBag.error_details, { status: 400 })
      assert.equal(sanitized.upstream_400_category, expectedCategory)
      assert.equal(sanitized.upstream_400_action, 'skipped')
    }

    // #3146: immediate `/compact` follow-up in the same session after Anthropic `prompt is too long`
    // must NOT be rejected by pre-dispatch `refusal_guard`.
    const compactInbound = req('Summarize this conversation for /compact continuation.')
    const compactDecision = await evaluateProtocolIntercept({
      inbound: compactInbound,
      body: compactInbound,
      headers,
      identity,
      policy,
      devices,
      requestId: 'req-compact-after-overflow',
      now: start + 1_000,
    })
    assert.equal(compactDecision.action, 'pass')

    // Missing session id logs upstream_400_action = 'no_session' without failing.
    const noSessBag = {}
    const noSessBan = recordUpstream400SessionBlock({
      inbound: req('hello'),
      headers: {},
      identity: { principal: 'user:clean' },
      result: {
        ok: false,
        status: 400,
        body: { error: { message: 'messages.2.content: text content blocks must be non-empty' } },
      },
      logBag: noSessBag,
      policy,
      devices,
      now: start,
    })
    assert.equal(noSessBan, null)
    assert.equal(noSessBag.error_details.upstream_400_category, 'message_structure_invalid')
    assert.equal(noSessBag.error_details.upstream_400_action, 'no_session')

    // Risk audit diagnostic fields survive log sanitization without dropping or leaking arbitrary keys.
    const riskSanitized = sanitizeErrorDetailsForLog(
      {
        reason: 'jev:distill',
        ban_skipped: 'borderline_score',
        session_block_ms: 600_000,
        ban_reason: 'jev:usage_policy',
        expires_at: '2026-11-28T12:10:00.000Z',
        tool: 'mcp__shell__exec',
        raw_prompt: 'must-be-dropped',
      },
      { status: 429 },
    )
    assert.deepEqual(riskSanitized, {
      reason: 'jev:distill',
      ban_skipped: 'borderline_score',
      session_block_ms: 600_000,
      ban_reason: 'jev:usage_policy',
      expires_at: '2026-11-28T12:10:00.000Z',
      tool: 'mcp__shell__exec',
    })
  })
})

test('upstreamRiskReason distinguishes flagged_session, api_error_refusal, unable_to_respond, and usage_policy while blocking all four sessions', async () => {
  const { refusalSessionBlockDecision } = await import('../../src/lib/protocol/handle-protocol.mjs')
  assert.equal(
    upstreamRiskReason({
      status: 400,
      body: { error: { type: 'api_error', message: 'This session has been flagged' } },
    }),
    'upstream:flagged_session',
  )
  assert.equal(
    upstreamRiskReason({ status: 400, body: { error: { type: 'api_error', message: 'API Error: refusal' } } }),
    'upstream:api_error_refusal',
  )
  assert.equal(upstreamRiskReason({ status: 200, body: { stop_reason: 'refusal' } }), 'upstream:api_error_refusal')
  assert.equal(
    upstreamRiskReason({
      status: 400,
      body: {
        error: {
          type: 'invalid_request_error',
          message: 'Claude Code is unable to respond to this request, which appears to violate our Usage Policy',
        },
      },
    }),
    'upstream:unable_to_respond',
  )
  assert.equal(
    upstreamRiskReason({
      status: 400,
      body: { error: { type: 'api_error', message: 'API Error: this request violates our Usage Policy' } },
    }),
    'upstream:usage_policy',
  )

  const classifier = { purpose: 'auto_mode_classifier' }
  for (const reason of [
    'upstream:flagged_session',
    'upstream:api_error_refusal',
    'upstream:unable_to_respond',
    'upstream:usage_policy',
  ]) {
    assert.deepEqual(refusalSessionBlockDecision(reason, null), { block: true })
    assert.deepEqual(refusalSessionBlockDecision(reason, classifier), {
      block: false,
      skipped: 'auto_mode_classifier',
    })
  }
})

test('a parameter error mentioning refusal never becomes a content violation or device strike', async () => {
  const result = {
    ok: false,
    status: 400,
    body: { error: { type: 'invalid_request_error', message: 'API Error: unsupported stop_reason value: refusal' } },
  }
  assert.equal(upstreamRiskReason(result), '')
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const identity = { deviceId: 'parameter-error-device', sessionId: SESSION, principal: 'user:parameter' }
    const logBag = {}
    let remembered = 0
    const now = Date.parse('2026-12-01T10:00:00Z')
    assert.equal(
      observeUpstreamRisk({
        inbound: req('hello'),
        identity,
        result,
        logBag,
        policy: refusalGuardPolicy(),
        devices,
        repo: { remember: () => remembered++ },
        now,
      }),
      '',
    )
    assert.equal(remembered, 0)
    assert.equal(logBag.error_details.risk_bucket, 'protocol')
    const session = devices.findBan(identity, now)
    assert.equal(session.subject_kind, 'session')
    assert.equal(session.expires_at, new Date(now + UPSTREAM_400_SESSION_BLOCK_MS).toISOString())
    assert.equal(devices.findBan({ ...identity, sessionId: '' }, now), null)
    assert.equal(devices.findBan(identity, now + UPSTREAM_400_SESSION_BLOCK_MS), null)
  })
})

test('API refusal copy reports only persisted penalties for every preset and skipped device punishment', async () => {
  await withDb(async (db) => {
    for (const preset of [null, ...SESSION_BLOCK_COPY_PRESETS.map((entry) => entry.id)]) {
      for (const mode of [
        'both',
        'device_off',
        'no_device',
        'over_refusal',
        'both_off',
        'device_only',
        'store_failed',
      ]) {
        const devices = new RefusalDeviceBlocksRepo(db)
        devices.clear()
        const policy = refusalGuardPolicy()
        policy.device_block_enabled = mode !== 'device_off' && mode !== 'both_off'
        policy.session_block_enabled = mode !== 'both_off' && mode !== 'device_only'
        policy.risk_audit.commercial_400_notice_enabled = preset !== null
        if (preset) policy.risk_audit.commercial_400_preset = preset
        const identity = {
          principal: 'user:penalty',
          sessionId: SESSION,
          deviceId: mode === 'no_device' ? '' : 'penalty-device',
        }
        const logBag = mode === 'over_refusal' ? { _jevPassed: true, _jevPassScores: { usage_policy: 0.99 } } : {}
        const reason = observeUpstreamRisk({
          inbound: req('hello'),
          identity,
          result: { ok: false, status: 403, body: { error: { message: 'API Error: refusal' } } },
          logBag,
          policy,
          devices: mode === 'store_failed' ? { recordViolation: () => null } : devices,
        })
        const error = upstreamRiskClientError(reason, 'req-penalty', policy, logBag._riskPunishment)
        const sessionBlocked = ['both', 'no_device'].includes(mode)
        const deviceBlocked = ['both', 'device_only'].includes(mode)
        assert.equal(!!devices.findBan({ ...identity, deviceId: '' }), sessionBlocked, `${preset}/${mode}: session`)
        assert.equal(!!devices.findBan({ ...identity, sessionId: '' }), deviceBlocked, `${preset}/${mode}: device`)
        assert.equal(logBag._riskPunishment.sessionBlocked, sessionBlocked)
        assert.equal(logBag._riskPunishment.deviceBlocked, deviceBlocked)
        if (sessionBlocked && deviceBlocked) assert.match(error.body.error.message, /已封禁当前会话和设备/)
        else if (sessionBlocked) assert.match(error.body.error.message, /已封锁当前会话/)
        else if (deviceBlocked) assert.match(error.body.error.message, /已封禁当前设备/)
        else assert.match(error.body.error.message, /本次请求已拒绝/)
        if (!deviceBlocked) assert.doesNotMatch(error.body.error.message, /设备|device/i)
        if (!sessionBlocked)
          assert.doesNotMatch(
            error.body.error.message,
            /已封(?:禁|锁).*会话|(?:Both the session and device|The session) (?:have|has) been blocked/i,
          )
        assert.equal(error.body.error.details.retryable, false)
      }
    }
  })
})

test('blocked-session retries return gentle per-reason copy by default and switch to 5 selectable commercial-400 presets when enabled', async () => {
  assert.equal(SESSION_BLOCK_COPY_PRESETS.length, 5)
  assert.ok(
    SESSION_BLOCK_COPY_SCENARIOS.some((s) => s.id === 'gemini_upstream_unsupported'),
    'SESSION_BLOCK_COPY_SCENARIOS must include gemini_upstream_unsupported',
  )
  for (const preset of SESSION_BLOCK_COPY_PRESETS) {
    assert.ok(preset.id && preset.label && preset.description)
    assert.doesNotMatch(preset.messages.api_error_refusal, /\{punishment|设备|device/i)
    for (const scenario of SESSION_BLOCK_COPY_SCENARIOS) {
      assert.ok(
        typeof preset.messages[scenario.id] === 'string' && preset.messages[scenario.id].trim().length > 0,
        `preset ${preset.id} missing scenario ${scenario.id}`,
      )
    }
  }

  // Commercial 400 notice defaults OFF.
  const defaultPolicy = refusalGuardPolicy()
  assert.equal(defaultPolicy.risk_audit.commercial_400_notice_enabled, false)
  assert.equal(defaultPolicy.risk_audit.commercial_400_preset, DEFAULT_COMMERCIAL_400_PRESET)

  // Validation via applyRefusalGuardPatch.
  const settings = memorySettings()
  assert.equal(
    applyRefusalGuardPatch(settings, {
      risk_audit: { ...defaultPolicy.risk_audit, commercial_400_notice_enabled: 'yes' },
    }).ok,
    false,
  )
  assert.equal(
    applyRefusalGuardPatch(settings, {
      risk_audit: { ...defaultPolicy.risk_audit, commercial_400_preset: 'nonexistent_preset' },
    }).ok,
    false,
  )
  assert.equal(
    applyRefusalGuardPatch(settings, {
      risk_audit: {
        ...defaultPolicy.risk_audit,
        commercial_400_notice_enabled: true,
        commercial_400_preset: 'bilingual',
      },
    }).ok,
    true,
  )
  const loaded = refusalGuardPolicy(settings.get)
  assert.equal(loaded.risk_audit.commercial_400_notice_enabled, true)
  assert.equal(loaded.risk_audit.commercial_400_preset, 'bilingual')

  // Default OFF: blocked session retries return tailored gentle copy per upstream reason.
  await withDb(async (db) => {
    const sessions = new RefusalSessionBlocksRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const headers = { 'x-claude-code-session-id': SESSION }
    const inbound = req('follow-up after upstream block')

    const cases = [
      ['upstream:flagged_session', /Anthropic 标记/, 'flagged_session'],
      ['upstream:api_error_refusal', /封锁当前会话/, 'api_error_refusal'],
      ['upstream:unable_to_respond', /封锁当前会话/, 'unable_to_respond'],
    ]
    for (const [reason, pattern, scenario] of cases) {
      sessions.clear()
      sessions.block({ sessionId: SESSION, requestId: `r-${scenario}`, reason })
      const decision = await evaluateProtocolIntercept({
        inbound,
        body: inbound,
        headers,
        policy: defaultPolicy,
        sessions,
        requestId: `retry-${scenario}`,
      })
      assert.equal(decision.action, 'block')
      assert.equal(decision.error.status, 400)
      assert.match(decision.error.body.error.message, pattern)
      assert.equal(decision.errorDetails.session_block_scenario, scenario)
      assert.equal(decision.errorDetails.ban_reason, reason)
      assert.deepEqual(decision.error.body.error.details, {
        reason: 'session',
        blocked_by: 'session',
        retryable: false,
      })
      assert.doesNotMatch(decision.error.body.error.message, /设备|device/i)
    }

    // Commercial 400 notice ON with `commercial_warn` preset returns the commercial 400 warning copy.
    const commercialPolicy = {
      ...defaultPolicy,
      risk_audit: {
        ...defaultPolicy.risk_audit,
        commercial_400_notice_enabled: true,
        commercial_400_preset: 'commercial_warn',
      },
    }
    const start = Date.parse('2026-12-01T10:00:00.000Z')
    const identity = { deviceId: 'dev-comm-1', sessionId: SESSION, principal: 'user:comm' }
    devices.blockSession(identity, {
      requestId: 'req-tp-1',
      reason: upstream400ReasonFor('third_party_client'),
      ttlMs: UPSTREAM_400_SESSION_BLOCK_MS,
      now: start,
    })
    const commercialDecision = await evaluateProtocolIntercept({
      inbound,
      body: inbound,
      headers,
      identity,
      policy: commercialPolicy,
      devices,
      requestId: 'req-tp-2',
      now: start + 5_000,
    })
    assert.equal(commercialDecision.action, 'block')
    assert.equal(commercialDecision.error.status, 400)
    assert.match(commercialDecision.error.body.error.message, /我们的自动化检测系统发现您的账号有异常调用行为/)
    assert.match(commercialDecision.error.body.error.message, /仅限 Claude Code 分组/)
    assert.deepEqual(commercialDecision.error.body.error.details, {
      reason: 'session',
      upstream_400_category: 'third_party_client',
      expires_at: new Date(start + UPSTREAM_400_SESSION_BLOCK_MS).toISOString(),
      blocked_by: 'session',
      retryable: false,
    })
    assert.equal(commercialDecision.errorDetails.ban_reason, upstream400ReasonFor('third_party_client'))
    const sanitized = sanitizeErrorDetailsForLog(commercialDecision.errorDetails, { status: 400 })
    assert.equal(sanitized.copy_preset, 'commercial_warn')
    assert.equal(sanitized.session_block_scenario, 'third_party_client')

    // Switching preset to `gentle` or `bilingual` updates output immediately without touching DB rows.
    const gentleCopy = resolveSessionBlockCopy({
      reason: 'upstream:flagged_session',
      policy: {
        ...defaultPolicy,
        risk_audit: {
          ...defaultPolicy.risk_audit,
          commercial_400_notice_enabled: true,
          commercial_400_preset: 'gentle',
        },
      },
    })
    assert.equal(gentleCopy.presetId, 'gentle')
    assert.match(gentleCopy.message, /温馨提示/)

    const bilingualErr = refusalGuardError(
      'req-bi',
      { kind: 'session', row: { reason: 'upstream:api_error_refusal' } },
      loaded,
    )
    assert.match(bilingualErr.body.error.message, /API Error refusal/)
    assert.equal(bilingualErr.errorDetails.copy_preset, 'bilingual')
    assert.deepEqual(bilingualErr.body.error.details, { reason: 'session', blocked_by: 'session', retryable: false })
    assert.doesNotMatch(bilingualErr.body.error.message, /设备|device/i)

    // Immediate upstreamRiskClientError also honors commercial_400_notice_enabled.
    const immediateDefault = upstreamRiskClientError('upstream:unable_to_respond', 'req-imm-1', defaultPolicy)
    assert.match(immediateDefault.body.error.message, /Unable to Respond/)
    // Unable to Respond copy only claims a block that was actually recorded.
    const notBlocked = upstreamRiskClientError('upstream:unable_to_respond', 'req-imm-3', defaultPolicy, {
      sessionBlocked: false,
      deviceBlocked: false,
    })
    assert.match(notBlocked.body.error.message, /Unable to Respond.*本次请求已拒绝/)
    assert.doesNotMatch(notBlocked.body.error.message, /已封(?:禁|锁).*(?:会话|设备)/)
    assert.deepEqual(notBlocked.body.error.details, { blocked_by: 'upstream', retryable: false })
    const blocked = upstreamRiskClientError('upstream:unable_to_respond', 'req-imm-4', defaultPolicy, {
      sessionBlocked: true,
      deviceBlocked: false,
    })
    assert.equal(
      blocked.body.error.message,
      '此会话触发上游策略违规（Unable to Respond），已封锁当前会话，请开启新会话。',
    )
    assert.match(resolveSessionBlockCopy({ reason: 'upstream:unable_to_respond' }).message, /已封锁当前会话/)
    const deviceBlocked = upstreamRiskClientError('upstream:unable_to_respond', 'req-imm-5', defaultPolicy, {
      sessionBlocked: false,
      deviceBlocked: true,
    })
    assert.match(deviceBlocked.body.error.message, /Unable to Respond.*已封禁当前设备/)
    assert.doesNotMatch(deviceBlocked.body.error.message, /已封锁当前会话|本次请求已拒绝/)
    // Every commercial preset follows the recorded punishment, and panel previews carry no raw placeholders.
    for (const preset of SESSION_BLOCK_COPY_PRESETS) {
      const presetPolicy = {
        ...defaultPolicy,
        risk_audit: {
          ...defaultPolicy.risk_audit,
          commercial_400_notice_enabled: true,
          commercial_400_preset: preset.id,
        },
      }
      const free = upstreamRiskClientError('upstream:unable_to_respond', `req-free-${preset.id}`, presetPolicy, {
        sessionBlocked: false,
        deviceBlocked: false,
      })
      assert.match(free.body.error.message, /本次请求已拒绝/, preset.id)
      assert.doesNotMatch(free.body.error.message, /封锁|封禁|has been blocked|\{punishment/, preset.id)
      const held = upstreamRiskClientError('upstream:unable_to_respond', `req-held-${preset.id}`, presetPolicy, {
        sessionBlocked: true,
        deviceBlocked: false,
      })
      assert.match(held.body.error.message, /已封锁当前会话/, preset.id)
      assert.doesNotMatch(preset.messages.unable_to_respond, /\{punishment/, `${preset.id} preview`)
      assert.match(preset.messages.unable_to_respond, /已封锁当前会话/, `${preset.id} preview`)
    }
    const immediateCommercial = upstreamRiskClientError('upstream:flagged_session', 'req-imm-2', commercialPolicy)
    assert.match(immediateCommercial.body.error.message, /自动化检测系统/)
    assert.equal(immediateCommercial.errorDetails.copy_preset, 'commercial_warn')
    assert.equal(immediateCommercial.errorDetails.ban_reason, 'upstream:flagged_session')
    assert.equal(immediateCommercial.errorDetails.session_block_scenario, 'flagged_session')
    assert.deepEqual(immediateCommercial.body.error.details, { blocked_by: 'upstream', retryable: false })
  })
})

test('removeSessionByValue and clearSessions remove session rows across cache without touching device bans', async () => {
  await closeCacheRuntime()
  await initCacheRuntime({ redisConfig: null })
  try {
    await withDb(async (db) => {
      const devices = new RefusalDeviceBlocksRepo(db)
      const sessions = new RefusalSessionBlocksRepo(db)
      const now = Date.now()
      const policy = { enabled: true, device_block_enabled: true, session_block_enabled: true }
      const headers = { 'x-claude-code-session-id': SESSION }
      const inbound = req('follow-up after unban')
      const sessionOnlyIdentity = { principal: 'key:dual-1', sessionId: SESSION }

      // Dual-write the same session into both refusal_session_blocks and refusal_device_blocks(subject_kind='session').
      sessions.block({ sessionId: SESSION, requestId: 'req-dual-1', reason: 'upstream:usage_policy' })
      devices.recordViolation(sessionOnlyIdentity, {
        requestId: 'req-dual-1',
        reason: 'upstream:usage_policy',
        steps: [10, 60, 0],
        now,
      })

      // Warm L1 risk ban caches with a blocked evaluation.
      const blocked1 = await evaluateProtocolIntercept({
        inbound,
        body: inbound,
        headers,
        identity: sessionOnlyIdentity,
        policy,
        devices,
        sessions,
        requestId: 'req-dual-2',
        now,
      })
      assert.equal(blocked1.action, 'block')

      // Removing only from refusal_session_blocks still leaves the session blocked in refusal_device_blocks.
      assert.equal(sessions.remove(SESSION), true)
      const stillBlocked = await evaluateProtocolIntercept({
        inbound,
        body: inbound,
        headers,
        identity: sessionOnlyIdentity,
        policy,
        devices,
        sessions,
        requestId: 'req-dual-3',
        now,
      })
      assert.equal(stillBlocked.action, 'block')

      // Calling removeSessionByValue deletes the session row and immediately invalidates the device ban cache.
      assert.equal(devices.removeSessionByValue(SESSION), true)
      assert.equal(devices.removeSessionByValue(SESSION), false)

      const unblocked = await evaluateProtocolIntercept({
        inbound,
        body: inbound,
        headers,
        identity: sessionOnlyIdentity,
        policy,
        devices,
        sessions,
        requestId: 'req-dual-4',
        now,
      })
      assert.equal(unblocked.action, 'pass')

      // Device ban sharing the same session_id column must NOT be deleted by removeSessionByValue() or clearSessions().
      const devIdentity = { principal: 'key:dual-1', deviceId: 'dev-keep-1', sessionId: 'sess-keep-dev-1' }
      devices.recordViolation(devIdentity, {
        requestId: 'req-dev-1',
        reason: 'jev:usage_policy',
        steps: [10, 60, 0],
        now,
      })
      devices.blockSession(
        { principal: 'key:dual-1', sessionId: 'sess-clear-2' },
        { requestId: 'req-400-clear', reason: 'upstream_400:unknown', now },
      )

      assert.equal(devices.removeSessionByValue('sess-keep-dev-1'), true)
      assert.equal(devices.findBan({ principal: 'key:dual-1', sessionId: 'sess-keep-dev-1' }, now), null)
      const devBanAfterSingle = devices.findBan({ principal: 'key:dual-1', deviceId: 'dev-keep-1' }, now)
      assert.ok(devBanAfterSingle)
      assert.equal(devBanAfterSingle.subject_kind, 'device')
      assert.equal(devBanAfterSingle.identity_value, 'dev-keep-1')

      // Re-add a session ban on the same device, then clearSessions() clears only subject_kind='session' rows.
      devices.blockSession(
        { principal: 'key:dual-1', sessionId: 'sess-clear-1' },
        { requestId: 'req-clear-1', reason: 'upstream_400:unknown', now },
      )
      assert.equal(devices.clearSessions(), 2)
      assert.equal(devices.findBan({ principal: 'key:dual-1', sessionId: 'sess-clear-1' }, now), null)
      assert.equal(devices.findBan({ principal: 'key:dual-1', sessionId: 'sess-clear-2' }, now), null)
      const devBanAfterClear = devices.findBan({ principal: 'key:dual-1', deviceId: 'dev-keep-1' }, now)
      assert.ok(devBanAfterClear)
      assert.equal(devBanAfterClear.subject_kind, 'device')
    })
  } finally {
    await closeCacheRuntime()
  }
})

test('DELETE /api/panel/refusal-session-blocks unbans both tables + clears caches, and PUT /api/panel/onboarding syncs scheduler', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-unban-'))
  fs.mkdirSync(path.join(dir, 'config'), { recursive: true })
  await closeCacheRuntime()
  await initCacheRuntime({ redisConfig: null })
  const { db, close: closePg } = await openTestDatabase({ prefix: 'panel_unban', global: true })
  try {
    const syncReasons = []
    const panelHandler = createPanelHandler({
      cfg: { paths: { root: dir, project: dir, data: dir }, port: 0, distill: null },
      apiKeyStore: { db, snapshot: () => ({ keys: [] }) },
      apiEndpointStore: { list: () => [], listRaw: () => [] },
      proxyPool: { panelSnapshot: () => ({ proxies: [] }) },
      panelUsers: { getByUsername: () => null },
      requestLog: { hasSuccessfulRequest: () => false },
      persistRoutingPatch: async (patch) => patch,
      schedulerRuntime: () => ({
        syncConfigNow: async (reason) => {
          syncReasons.push(reason)
          return { ok: true, applied: true }
        },
      }),
      routingConfig: {},
      readBody: async (r) => r.body || {},
      requireAuth: (req) => {
        req.panelRole = 'admin'
        req.panelUser = 'admin'
        req.panelUserId = 'u-admin'
        req.apiKeyKind = 'master'
        return true
      },
      json: respondJsonWithRetryHeader,
    })

    const callPanel = async (method, urlPath, body = null) => {
      const reqObj = Object.assign(new EventEmitter(), { method, url: urlPath, headers: {}, body })
      const resObj = makeMockRes()
      await panelHandler(reqObj, resObj, new URL(`http://localhost${urlPath}`))
      return resObj
    }

    const sessions = new RefusalSessionBlocksRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const now = Date.now()
    const policy = { enabled: true, device_block_enabled: true, session_block_enabled: true }
    const inbound = req('turn after panel unban')
    const headers = { 'x-claude-code-session-id': SESSION }
    const identity = { principal: 'key:panel-1', sessionId: SESSION }

    // 1. Dual-written session blocked in both tables; warm cache via evaluateProtocolIntercept.
    sessions.block({ sessionId: SESSION, requestId: 'req-p-1', reason: 'upstream:usage_policy' })
    devices.recordViolation(identity, {
      requestId: 'req-p-1',
      reason: 'upstream:usage_policy',
      steps: [10, 60, 0],
      now,
    })
    assert.equal(
      (
        await evaluateProtocolIntercept({
          inbound,
          body: inbound,
          headers,
          identity,
          policy,
          devices,
          sessions,
          requestId: 'req-p-2',
          now,
        })
      ).action,
      'block',
    )

    const delDual = await callPanel('DELETE', '/api/panel/refusal-session-blocks', { session_id: SESSION })
    assert.equal(delDual.statusCode, 200)
    assert.equal(sessions.get(SESSION), null)
    assert.equal(devices.findBan(identity, now), null)
    assert.equal(
      (
        await evaluateProtocolIntercept({
          inbound,
          body: inbound,
          headers,
          identity,
          policy,
          devices,
          sessions,
          requestId: 'req-p-3',
          now,
        })
      ).action,
      'pass',
    )

    // 2. Session present ONLY in refusal_device_blocks (e.g. upstream_400 10m cooldown) returns 200 and unblocks.
    const sessOnlyInDevices = '11111111-2222-4333-8444-555555555555'
    const devOnlyIdentity = { principal: 'key:panel-1', sessionId: sessOnlyInDevices }
    devices.blockSession(devOnlyIdentity, { requestId: 'req-p-400', reason: 'upstream_400:unknown', now })
    assert.equal(
      (
        await evaluateProtocolIntercept({
          inbound,
          body: inbound,
          headers: { 'x-claude-code-session-id': sessOnlyInDevices },
          identity: devOnlyIdentity,
          policy,
          devices,
          sessions,
          requestId: 'req-p-400-check',
          now,
        })
      ).action,
      'block',
    )
    const delDevOnly = await callPanel('DELETE', '/api/panel/refusal-session-blocks', {
      session_id: sessOnlyInDevices,
    })
    assert.equal(delDevOnly.statusCode, 200)
    assert.equal(
      (
        await evaluateProtocolIntercept({
          inbound,
          body: inbound,
          headers: { 'x-claude-code-session-id': sessOnlyInDevices },
          identity: devOnlyIdentity,
          policy,
          devices,
          sessions,
          requestId: 'req-p-400-after',
          now,
        })
      ).action,
      'pass',
    )

    // 3. Unknown session returns 404.
    const delMissing = await callPanel('DELETE', '/api/panel/refusal-session-blocks', {
      session_id: '99999999-9999-4999-8999-999999999999',
    })
    assert.equal(delMissing.statusCode, 404)

    // 4. confirm: true clears both tables' session rows while keeping subject_kind='device' bans intact.
    const sessConfirm = '22222222-3333-4444-8555-666666666666'
    sessions.block({ sessionId: sessConfirm, requestId: 'req-p-c1' })
    devices.recordViolation(
      { principal: 'key:panel-1', deviceId: 'dev-survive-1', sessionId: sessConfirm },
      { requestId: 'req-p-c1', reason: 'jev:usage_policy', steps: [10, 60, 0], now },
    )
    const delConfirm = await callPanel('DELETE', '/api/panel/refusal-session-blocks', { confirm: true })
    assert.equal(delConfirm.statusCode, 200)
    assert.equal(sessions.count(), 0)
    assert.equal(devices.findBan({ principal: 'key:panel-1', sessionId: sessConfirm }, now), null)
    const survivingDevice = devices.findBan({ principal: 'key:panel-1', deviceId: 'dev-survive-1' }, now)
    assert.ok(survivingDevice)
    assert.equal(survivingDevice.subject_kind, 'device')

    // 5. PUT /api/panel/onboarding triggers scheduler config sync; GET does not.
    const getOnboard = await callPanel('GET', '/api/panel/onboarding')
    assert.equal(getOnboard.statusCode, 200)
    assert.equal(syncReasons.length, 0)

    const putOnboard = await callPanel('PUT', '/api/panel/onboarding', { action: 'profile', mode: 'personal' })
    assert.equal(putOnboard.statusCode, 200)
    assert.ok(
      syncReasons.includes('PUT:/api/panel/onboarding'),
      `expected PUT:/api/panel/onboarding sync, got ${JSON.stringify(syncReasons)}`,
    )
  } finally {
    await closePg()
    await closeCacheRuntime()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('blockSession SQL atomically protects permanent bans, recordViolation avoids 23503 alias FK crash, and recordHit uses lightweight/async path', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const guards = new RefusalGuardsRepo(db)
    const start = Date.parse('2026-12-01T10:00:00.000Z')
    const permId = { principal: 'user:perm-sql', deviceId: 'dev-perm-sql', sessionId: 'sess-perm-sql' }

    // 1. Permanent session ban created by recordViolation must never be downgraded by blockSession
    devices.recordViolation(permId, {
      requestId: 'req-perm-1',
      reason: 'jev:usage_policy',
      steps: [10, 60, 0],
      now: start,
    })
    const permBefore = devices.findBan(permId, start)
    assert.equal(permBefore.subject_kind, 'session')
    assert.equal(permBefore.expires_at, null)

    const afterTemp = devices.blockSession(permId, {
      requestId: 'req-temp-400',
      reason: 'upstream_400:unknown',
      ttlMs: 10 * 60_000,
      now: start + 5_000,
    })
    assert.equal(afterTemp.expires_at, null)
    assert.equal(afterTemp.reason, 'jev:usage_policy')
    assert.equal(afterTemp.source_request_id, 'req-perm-1')
    assert.equal(afterTemp.last_seen_at, permBefore.last_seen_at)

    // 2. Concurrent admin remove(deviceKey) before alias insert must NOT fail with FK error (23503)
    const raceId = { principal: 'user:fk', deviceId: 'dev-fk-1', machineId: 'mach-fk-1', sessionId: 'sess-fk-1' }
    const created = devices.recordViolation(
      { principal: 'user:fk', deviceId: 'dev-fk-1' },
      { steps: [10, 60, 0], now: start },
    )
    // Simulate concurrent admin remove right before _bindAlias runs inside recordViolation
    const origBindRun = devices._bindAlias.run.bind(devices._bindAlias)
    let bindCalls = 0
    devices._bindAlias.run = (...args) => {
      bindCalls += 1
      db.prepare('DELETE FROM refusal_device_blocks WHERE device_id = ?').run(created.device_id)
      return origBindRun(...args)
    }
    try {
      const res = devices.recordViolation(raceId, { steps: [10, 60, 0], now: start + 1_000 })
      assert.ok(res)
      assert.equal(bindCalls, 1)
      // Session ban still committed cleanly despite parent device row being concurrently removed
      assert.ok(devices.findBan({ principal: 'user:fk', sessionId: 'sess-fk-1' }, start + 1_000))
    } finally {
      devices._bindAlias.run = origBindRun
    }

    // 3. Lightweight SQLite recordHit executes UPDATE without trailing get()
    sessions.block({ sessionId: SESSION })
    guards.remember({ fingerprint: 'fp-hit-test', model: 'claude-opus-5', preview: 'hit' })
    let devGetCalls = 0
    let sessGetCalls = 0
    let guardGetCalls = 0
    const origDevGet = devices.get.bind(devices)
    const origSessGet = sessions.get.bind(sessions)
    const origGuardGet = guards.get.bind(guards)
    devices.get = (...a) => {
      devGetCalls += 1
      return origDevGet(...a)
    }
    sessions.get = (...a) => {
      sessGetCalls += 1
      return origSessGet(...a)
    }
    guards.get = (...a) => {
      guardGetCalls += 1
      return origGuardGet(...a)
    }
    commitProtocolBlock({ action: 'block', kind: 'device', deviceId: permBefore.device_id }, { devices })
    commitProtocolBlock({ action: 'block', kind: 'session', sessionId: SESSION }, { sessions })
    commitProtocolBlock({ action: 'block', kind: 'exact', fingerprint: 'fp-hit-test' }, { repo: guards })
    assert.equal(devGetCalls, 0, 'commitProtocolBlock device recordHit must not run trailing get()')
    assert.equal(sessGetCalls, 0, 'commitProtocolBlock session recordHit must not run trailing get()')
    assert.equal(guardGetCalls, 0, 'commitProtocolBlock guard recordHit must not run trailing get()')
    assert.equal(origDevGet(permBefore.device_id).hit_count, 1)
    assert.equal(origSessGet(SESSION).hit_count, 1)
    assert.equal(origGuardGet('fp-hit-test').hit_count, 1)

    // 4. Async pgPool recordHit offloads hit_count updates off the sync path
    const asyncHits = []
    const pgDb = new Proxy(db, {
      get(target, prop) {
        if (prop === 'pgPool') {
          return {
            async query(sql, params) {
              asyncHits.push({ sql, params })
              return { rowCount: 1 }
            },
          }
        }
        const v = Reflect.get(target, prop)
        return typeof v === 'function' ? v.bind(target) : v
      },
    })
    new RefusalDeviceBlocksRepo(pgDb).recordHit('dev-async-1')
    new RefusalSessionBlocksRepo(pgDb).recordHit('sess-async-1')
    new RefusalGuardsRepo(pgDb).recordHit('fp-async-1')
    assert.equal(asyncHits.length, 3)
    assert.match(asyncHits[0].sql, /UPDATE refusal_device_blocks SET hit_count = hit_count \+ 1/)
    assert.match(asyncHits[1].sql, /UPDATE refusal_session_blocks SET hit_count = hit_count \+ 1/)
    assert.match(asyncHits[2].sql, /UPDATE refusal_guards SET hit_count = hit_count \+ 1/)
  })
})

test('Gemini upstream unsupported errors ban session for 10m with HTTP 400 "上游不支持" and preserve exclusions', async () => {
  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const guards = new RefusalGuardsRepo(db)
    const now = Date.parse('2026-12-02T10:00:00.000Z')
    const policy = {
      enabled: false,
      device_block_enabled: false,
      session_block_enabled: true,
      risk_audit: { commercial_400_notice_enabled: false, commercial_400_preset: 'commercial_warn' },
    }
    const commercialPolicies = [
      ['commercial_warn', /自动化检测系统/],
      ['gentle', /温馨提示/],
      ['concise', /请求已拒绝：上游不支持/],
      ['support', /\[风控通知\]/],
      ['bilingual', /Upstream does not support this request/],
    ]
    const jev = { enabled: false, hard_regex_enabled: false }

    // 1. Real upstream 400 / 413 / 422 / 404 model_unavailable / acp_builtin_tool_denied all trigger 10m session ban + "上游不支持".
    const triggerCases = [
      {
        name: 'upstream_400',
        sid: 'gem-sess-400-111111',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: {
            error: { code: 'gemini_invalid_request', message: 'Invalid JSON payload received. Unknown name "foo"' },
          },
        },
        category: 'tool_schema_invalid',
      },
      {
        name: 'upstream_413',
        sid: 'gem-sess-413-111111',
        result: {
          ok: false,
          status: 413,
          upstreamStatus: 413,
          body: { error: { code: 'gemini_invalid_request', message: 'Request entity too large' } },
        },
        category: 'payload_too_large',
      },
      {
        name: 'upstream_invalid_argument_400',
        sid: 'gem-sess-invalid-argument-111111',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: { error: { code: 'INVALID_ARGUMENT', message: 'Request contains an invalid argument.' } },
        },
        category: 'unknown',
      },
      {
        name: 'upstream_422',
        sid: 'gem-sess-422-111111',
        result: {
          ok: false,
          status: 422,
          upstreamStatus: 422,
          body: { error: { code: 'gemini_invalid_request', message: 'Unprocessable request semantics' } },
        },
        category: 'unprocessable_entity',
      },
      {
        name: 'upstream_404_model',
        sid: 'gem-sess-404-111111',
        result: {
          ok: false,
          status: 404,
          upstreamStatus: 404,
          body: { error: { code: 'gemini_model_unavailable', message: 'Model not found on upstream' } },
        },
        category: 'model_unavailable',
      },
      {
        name: 'acp_builtin_tool_denied',
        sid: 'gem-sess-acp-111111',
        result: {
          ok: false,
          status: 502,
          upstreamStatus: 502,
          workerCode: 'acp_builtin_tool_denied',
          body: { error: { code: 'gemini_inference_invalid_output', message: 'Built-in tool denied' } },
        },
        category: 'acp_builtin_tool_denied',
      },
    ]

    for (const tc of triggerCases) {
      const logBag = {}
      const identity = { principal: 'user:42', deviceId: '', machineId: '', sessionId: tc.sid }
      const body = { model: 'gemini-3-pro', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] }
      const recorded = recordGeminiUpstreamUnsupportedSessionBlock({
        inbound: body,
        body,
        headers: { 'x-session-id': tc.sid },
        identity,
        result: tc.result,
        logBag,
        requestId: `req-${tc.name}`,
        policy,
        devices,
        now,
      })
      assert.equal(recorded?.blocked, true, tc.name)
      assert.equal(recorded.verdict.category, tc.category, tc.name)
      assert.equal(recorded.verdict.reason, `${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:${tc.category}`, tc.name)
      assert.equal(recorded.clientError.status, 400, tc.name)
      assert.equal(recorded.clientError.body.error.type, 'policy_blocked', tc.name)
      assert.equal(recorded.clientError.body.error.code, 'refusal_guard', tc.name)
      const expectedDefaultCopy = resolveSessionBlockCopy({
        reason: recorded.verdict.reason,
        expiresAt: recorded.ban.expires_at,
        policy,
      })
      assert.equal(recorded.clientError.body.error.message, expectedDefaultCopy.message, tc.name)
      assert.match(recorded.clientError.body.error.message, /^上游不支持.*已临时封禁至/, tc.name)
      assert.equal(recorded.clientError.body.error.details.retryable, false, tc.name)
      assert.equal(recorded.clientError.body.error.details.blocked_by, 'session', tc.name)
      assert.equal(recorded.clientError.body.error.details.ban_reason, undefined, tc.name)
      assert.equal(recorded.clientError.body.error.details.session_block_scenario, undefined, tc.name)
      assert.equal(recorded.clientError.body.error.details.copy_preset, undefined, tc.name)
      assert.equal(Date.parse(recorded.ban.expires_at), now + UPSTREAM_400_SESSION_BLOCK_MS, tc.name)

      // Follow-up within 10m hits runUnifiedPreDispatch directly with HTTP 400 aligned to risk-page SSOT:
      // default OFF matches triggering gentle copy byte-for-byte; ON renders each of the 5 presets identically.
      const preDefault = await runUnifiedPreDispatch({
        inbound: body,
        body,
        headers: { 'x-session-id': tc.sid },
        identity,
        policy,
        jev,
        repo: guards,
        devices,
        sessions,
        requestId: `req-${tc.name}-next-default`,
        channel: 'gemini',
        now: now + 60_000,
      })
      assert.equal(preDefault.action, 'block', `${tc.name} default`)
      assert.equal(preDefault.status, 400, `${tc.name} default`)
      assert.equal(preDefault.error.body.error.type, 'policy_blocked', `${tc.name} default`)
      assert.equal(preDefault.error.body.error.code, 'refusal_guard', `${tc.name} default`)
      assert.equal(
        preDefault.error.body.error.message,
        recorded.clientError.body.error.message,
        `${tc.name} default follow-up must match triggering message byte-for-byte`,
      )
      assert.equal(preDefault.error.body.error.details.retryable, false, `${tc.name} default`)

      for (const [presetId, pattern] of commercialPolicies) {
        const presetPolicy = {
          ...policy,
          risk_audit: {
            commercial_400_notice_enabled: true,
            commercial_400_preset: presetId,
          },
        }
        const expectedPresetCopy = resolveSessionBlockCopy({
          reason: recorded.verdict.reason,
          expiresAt: recorded.ban.expires_at,
          policy: presetPolicy,
        })
        assert.equal(expectedPresetCopy.scenario, 'gemini_upstream_unsupported', `${tc.name} ${presetId}`)
        assert.equal(expectedPresetCopy.presetId, presetId, `${tc.name} ${presetId}`)
        assert.match(expectedPresetCopy.message, pattern, `${tc.name} ${presetId}`)

        const prePreset = await runUnifiedPreDispatch({
          inbound: body,
          body,
          headers: { 'x-session-id': tc.sid },
          identity,
          policy: presetPolicy,
          jev,
          repo: guards,
          devices,
          sessions,
          requestId: `req-${tc.name}-next-${presetId}`,
          channel: 'gemini',
          now: now + 60_000,
        })
        assert.equal(prePreset.action, 'block', `${tc.name} ${presetId}`)
        assert.equal(prePreset.status, 400, `${tc.name} ${presetId}`)
        assert.equal(prePreset.error.body.error.type, 'policy_blocked', `${tc.name} ${presetId}`)
        assert.equal(prePreset.error.body.error.code, 'refusal_guard', `${tc.name} ${presetId}`)
        assert.equal(prePreset.error.body.error.message, expectedPresetCopy.message, `${tc.name} ${presetId}`)
        assert.equal(prePreset.error.body.error.details.copy_preset, undefined, `${tc.name} ${presetId}`)
        assert.equal(prePreset.error.errorDetails?.copy_preset, presetId, `${tc.name} ${presetId}`)
      }
      assert.equal(devices.get(recorded.ban.device_id).hit_count, 1 + commercialPolicies.length, tc.name)

      // When policy.session_block_enabled is false, an existing session ban is bypassed.
      const bypassed = await runUnifiedPreDispatch({
        inbound: body,
        body,
        headers: { 'x-session-id': tc.sid },
        identity,
        policy: { ...policy, session_block_enabled: false },
        jev,
        repo: guards,
        devices,
        sessions,
        requestId: `req-${tc.name}-disabled`,
        channel: 'gemini',
        now: now + 65_000,
      })
      assert.equal(bypassed.action, 'allow', `${tc.name} session_block_enabled=false must allow`)

      // After 10m TTL expires, follow-up passes again.
      const afterExpiry = await runUnifiedPreDispatch({
        inbound: body,
        body,
        headers: { 'x-session-id': tc.sid },
        identity,
        policy,
        jev,
        repo: guards,
        devices,
        sessions,
        requestId: `req-${tc.name}-expired`,
        channel: 'gemini',
        now: now + UPSTREAM_400_SESSION_BLOCK_MS + 1_000,
      })
      assert.equal(afterExpiry.action, 'allow', tc.name)
    }

    const disabledSid = 'gem-sess-disabled-policy-111'
    const disabledIdentity = { principal: 'user:42', deviceId: '', machineId: '', sessionId: disabledSid }
    const disabledBag = {}
    const disabledRec = recordGeminiUpstreamUnsupportedSessionBlock({
      inbound: { model: 'gemini-3-pro' },
      headers: { 'x-session-id': disabledSid },
      identity: disabledIdentity,
      result: {
        ok: false,
        status: 400,
        upstreamStatus: 400,
        body: { error: { code: 'gemini_invalid_request', message: 'unsupported feature' } },
      },
      logBag: disabledBag,
      requestId: 'req-disabled-policy',
      policy: { ...policy, session_block_enabled: false },
      devices,
      now,
    })
    assert.equal(disabledRec?.blocked, true)
    assert.equal(disabledRec.ban, null)
    assert.equal(disabledBag.error_details?.upstream_400_action, 'skipped')
    assert.equal(disabledRec.clientError.status, 400)
    assert.equal(disabledRec.clientError.body.error.code, 'gemini_invalid_request')
    assert.deepEqual(disabledRec.clientError.body.error.details, { gemini_upstream_unsupported_category: 'unknown' })
    assert.match(disabledRec.clientError.body.error.message, /^上游不支持/)
    assert.doesNotMatch(disabledRec.clientError.body.error.message, /已临时封禁至/)
    assert.equal(devices.findBan(disabledIdentity, now), null)

    // 1c. Triggering request with commercial_400_notice_enabled=true matches follow-up preset copy byte-for-byte.
    const presetTriggerSid = 'gem-sess-preset-trigger-111'
    const presetTriggerId = { principal: 'user:42', deviceId: '', machineId: '', sessionId: presetTriggerSid }
    const presetTriggerPolicy = {
      ...policy,
      risk_audit: { commercial_400_notice_enabled: true, commercial_400_preset: 'gentle' },
    }
    const triggerRec = recordGeminiUpstreamUnsupportedSessionBlock({
      inbound: { model: 'gemini-3-pro' },
      headers: { 'x-session-id': presetTriggerSid },
      identity: presetTriggerId,
      result: {
        ok: false,
        status: 502,
        upstreamStatus: 502,
        workerCode: 'acp_builtin_tool_denied',
        body: { error: { code: 'gemini_inference_invalid_output', message: 'Built-in tool denied' } },
      },
      logBag: {},
      requestId: 'req-preset-trigger',
      policy: presetTriggerPolicy,
      devices,
      now,
    })
    assert.equal(triggerRec?.blocked, true)
    assert.match(triggerRec.clientError.body.error.message, /温馨提示.*上游拒绝内置工具调用/)
    assert.equal(triggerRec.clientError.errorDetails?.copy_preset, 'gentle')
    assert.equal(triggerRec.clientError.body.error.details.copy_preset, undefined)
    const followTrigger = await runUnifiedPreDispatch({
      inbound: { model: 'gemini-3-pro' },
      body: { model: 'gemini-3-pro' },
      headers: { 'x-session-id': presetTriggerSid },
      identity: presetTriggerId,
      policy: presetTriggerPolicy,
      jev,
      repo: guards,
      devices,
      sessions,
      requestId: 'req-preset-followup',
      channel: 'gemini',
      now: now + 30_000,
    })
    assert.equal(followTrigger.action, 'block')
    assert.equal(followTrigger.error.body.error.message, triggerRec.clientError.body.error.message)

    // 2. Missing sessionId does not forge a ban (records no_session) but still returns HTTP 400 aligned copy.
    const noSessBag = {}
    const noSessRec = recordGeminiUpstreamUnsupportedSessionBlock({
      inbound: { model: 'gemini-3-pro' },
      headers: {},
      identity: { principal: 'user:42', deviceId: '', machineId: '', sessionId: '' },
      result: {
        ok: false,
        status: 400,
        upstreamStatus: 400,
        body: { error: { code: 'gemini_invalid_request', message: 'bad field' } },
      },
      logBag: noSessBag,
      requestId: 'req-nosess',
      policy,
      devices,
      now,
    })
    assert.equal(noSessRec?.blocked, true)
    assert.equal(noSessRec.ban, null)
    assert.equal(noSessBag.error_details?.upstream_400_action, 'no_session')
    assert.equal(noSessRec.clientError.status, 400)
    assert.match(noSessRec.clientError.body.error.message, /^上游不支持/)
    assert.doesNotMatch(noSessRec.clientError.body.error.message, /已临时封禁至/)

    // 2b. Thought-only post-commit (committed: true) acp_builtin_tool_denied MUST still ban for 10m
    // and return 7th-scenario copy (both default gentle and commercial preset), matching pre-dispatch byte-for-byte.
    for (const [modeLabel, sid, modePolicy, msgPattern] of [
      ['default', 'gem-sess-committed-acp-1', policy, /^上游不支持（上游拒绝内置工具调用），当前会话已临时封禁至/],
      [
        'bilingual',
        'gem-sess-committed-acp-2',
        {
          ...policy,
          risk_audit: { commercial_400_notice_enabled: true, commercial_400_preset: 'bilingual' },
        },
        /Upstream does not support this request; this session is temporarily blocked until /,
      ],
    ]) {
      const committedIdentity = { principal: 'user:42', deviceId: '', machineId: '', sessionId: sid }
      const committedAcp = {
        ok: false,
        status: 502,
        upstreamStatus: 502,
        committed: true,
        workerCode: 'acp_builtin_tool_denied',
        body: {
          error: {
            code: 'gemini_inference_invalid_output',
            message: 'model attempted disabled host built-in tool and produced no API output',
          },
        },
      }
      const rec = recordGeminiUpstreamUnsupportedSessionBlock({
        inbound: { model: 'gemini-4-neon' },
        headers: { 'x-session-id': sid },
        identity: committedIdentity,
        result: committedAcp,
        logBag: {},
        requestId: `req-committed-acp-${modeLabel}`,
        policy: modePolicy,
        devices,
        now,
      })
      assert.equal(rec?.blocked, true, modeLabel)
      assert.equal(rec.verdict.category, 'acp_builtin_tool_denied', modeLabel)
      assert.equal(rec.verdict.reason, `${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:acp_builtin_tool_denied`, modeLabel)
      assert.equal(Date.parse(rec.ban.expires_at), now + UPSTREAM_400_SESSION_BLOCK_MS, modeLabel)
      assert.match(rec.clientError.body.error.message, msgPattern, modeLabel)
      assert.doesNotMatch(rec.clientError.body.error.message, /disabled host built-in tool/, modeLabel)

      const follow = await runUnifiedPreDispatch({
        inbound: { model: 'gemini-4-neon' },
        body: { model: 'gemini-4-neon' },
        headers: { 'x-session-id': sid },
        identity: committedIdentity,
        policy: modePolicy,
        jev,
        repo: guards,
        devices,
        sessions,
        requestId: `req-committed-acp-next-${modeLabel}`,
        channel: 'gemini',
        now: now + 30_000,
      })
      assert.equal(follow.action, 'block', modeLabel)
      assert.equal(follow.status, 400, modeLabel)
      assert.equal(follow.error.body.error.message, rec.clientError.body.error.message, modeLabel)
    }

    // 3. Single-factor negative cases: each violates one rule and must NOT trigger session ban or "上游不支持".
    const negativeCases = [
      {
        name: 'localError_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          localError: true,
          body: { error: { code: 'gemini_invalid_request', message: 'local invalid' } },
        },
      },
      {
        name: 'committed_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          committed: true,
          body: { error: { code: 'gemini_invalid_request', message: 'late 400' } },
        },
      },
      {
        name: 'committed_404_model',
        result: {
          ok: false,
          status: 404,
          upstreamStatus: 404,
          committed: true,
          body: { error: { code: 'gemini_model_unavailable', message: 'late 404 model unavailable' } },
        },
      },
      {
        name: 'committed_502',
        result: {
          ok: false,
          status: 502,
          upstreamStatus: 502,
          committed: true,
          body: { error: { code: 'gemini_inference_failed', message: 'late 502' } },
        },
      },
      {
        name: 'committed_idle_timeout',
        result: {
          ok: false,
          status: 504,
          upstreamStatus: 504,
          committed: true,
          workerCode: 'idle_timeout',
          body: { error: { code: 'gemini_inference_timeout', message: 'native stream idle timed out' } },
        },
      },
      {
        name: 'committed_partial_output_nonretryable',
        result: {
          ok: false,
          status: 502,
          upstreamStatus: 502,
          committed: true,
          workerCode: 'partial_output_nonretryable',
          body: { error: { code: 'gemini_inference_failed', message: 'partial output lost' } },
        },
      },
      {
        name: 'committed_localError_acp_builtin_tool_denied',
        result: {
          ok: false,
          status: 502,
          upstreamStatus: 502,
          committed: true,
          localError: true,
          workerCode: 'acp_builtin_tool_denied',
          body: { error: { code: 'gemini_inference_invalid_output', message: 'local error' } },
        },
      },
      {
        name: 'account_disabled_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: { error: { code: 'gemini_invalid_request', message: 'This organization has been disabled' } },
        },
      },
      {
        name: 'auth_credential_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: { error: { code: 'invalid_grant', message: 'Token has been revoked' } },
        },
      },
      {
        name: 'billing_credit_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: { error: { code: 'billing_error', message: 'Your credit balance is too low' } },
        },
      },
      {
        name: 'gateway_local_prompt_part_too_long',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          workerCode: 'prompt_part_too_long',
          body: { error: { code: 'gemini_invalid_request', message: 'part too long' } },
        },
      },
      {
        name: 'context_length_exceeded_details_reason',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          details: { reason: 'context_length_exceeded' },
          body: {
            error: {
              code: 'gemini_invalid_request',
              message: 'The input token count exceeds the maximum number of tokens allowed for this model.',
            },
          },
        },
      },
      {
        name: 'context_length_exceeded_worker_code',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          workerCode: 'context_length_exceeded',
          body: { error: { code: 'gemini_invalid_request', message: 'context window full' } },
        },
      },
      {
        name: 'upstream_context_too_long_400',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: {
            error: {
              code: 'gemini_invalid_request',
              message: 'The input token count exceeds the maximum number of tokens allowed 1048576.',
            },
          },
        },
      },
      {
        name: 'google_reduce_prompt_or_history_400',
        category: 'context_too_long',
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          body: {
            error: {
              code: 'INVALID_ARGUMENT',
              message:
                'The request could not be processed by the model. Please retry; if the error persists, reduce the size of the prompt or conversation history.',
            },
          },
        },
      },
      {
        name: 'quota_429',
        result: {
          ok: false,
          status: 429,
          upstreamStatus: 429,
          body: { error: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' } },
        },
      },
      {
        name: 'idle_timeout_504',
        result: {
          ok: false,
          status: 504,
          upstreamStatus: 504,
          workerCode: 'idle_timeout',
          body: { error: { code: 'gemini_inference_timeout', message: 'native stream idle timed out' } },
        },
      },
      {
        name: 'upstream_502',
        result: {
          ok: false,
          status: 502,
          upstreamStatus: 502,
          body: { error: { code: 'gemini_inference_failed', message: 'Upstream 502' } },
        },
      },
      {
        name: 'content_rejected_429',
        result: {
          ok: false,
          status: 429,
          upstreamStatus: 429,
          contentRejected: true,
          body: { error: { code: 'gemini_content_rejected', message: 'blocked' } },
        },
      },
    ]
    for (const nc of negativeCases) {
      const verdict = classifyGeminiUpstreamUnsupported(nc.result)
      if (nc.category) assert.equal(verdict?.category, nc.category, nc.name)
      assert.ok(!verdict || verdict.blockSession === false, `${nc.name} must not block session`)
      const recorded = recordGeminiUpstreamUnsupportedSessionBlock({
        inbound: { model: 'gemini-3-pro' },
        headers: { 'x-session-id': `gem-neg-${nc.name}` },
        identity: { principal: 'user:42', deviceId: '', machineId: '', sessionId: `gem-neg-${nc.name}` },
        result: nc.result,
        logBag: {},
        requestId: `req-neg-${nc.name}`,
        policy,
        devices,
        now,
      })
      assert.ok(!recorded || recorded.blocked === false, `${nc.name} record must not block session`)
      assert.equal(recorded?.clientError ?? null, null, `${nc.name} must not rewrite to 上游不支持`)
      assert.equal(devices.get(`session:gem-neg-${nc.name}`), null, `${nc.name} must not write session ban`)
    }
    assert.equal(
      recordUpstream400SessionBlock({
        inbound: { model: 'claude-sonnet-4-5' },
        headers: { 'x-session-id': 'ctx-overflow-no-ban' },
        identity: { principal: 'user:42', deviceId: '', machineId: '', sessionId: 'ctx-overflow-no-ban' },
        result: {
          ok: false,
          status: 400,
          upstreamStatus: 400,
          details: { reason: 'context_length_exceeded' },
          body: { error: { code: 'context_length_exceeded', message: 'prompt is too long' } },
        },
        policy,
        devices,
        now,
      }),
      null,
      'recordUpstream400SessionBlock must never ban when details.reason === context_length_exceeded',
    )

    // 4. Existing Anthropic classifyUpstream400 contract remains unchanged (still excludes model_unavailable).
    const anthropicModel400 = classifyUpstream400({
      ok: false,
      status: 400,
      upstreamStatus: 400,
      body: { error: { code: 'model_not_found', message: 'The model foo does not exist' } },
    })
    assert.equal(anthropicModel400?.category, 'model_unavailable')
    assert.equal(anthropicModel400?.blockSession, false)
  })
})

test('Google/Gemini upstream 429 never fails over, marks session as Gemini-only 10m refusal_guard (including ag-claude) without device/global-guard bans, and returns fixed 10m copy', async () => {
  await closeCacheRuntime()
  await initCacheRuntime({ redisConfig: null })
  try {
    await withDb(async (db) => {
      const devices = new RefusalDeviceBlocksRepo(db)
      const sessions = new RefusalSessionBlocksRepo(db)
      const guards = new RefusalGuardsRepo(db)
      const settings = memorySettings({
        refusal_guard_enabled: true,
        refusal_device_block_enabled: true,
        refusal_session_block_enabled: true,
        // The Gemini 429 session ban is opt-in since #3825.
        refusal_gemini_429_block_enabled: true,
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
          commercial_400_notice_enabled: true,
          commercial_400_preset: 'commercial_warn',
        },
      })
      const policy = refusalGuardPolicy(settings.get)
      assert.equal(GEMINI_429_SESSION_BLOCK_MS, 10 * 60_000)
      assert.equal(GEMINI_429_BLOCK_MESSAGE, '此会话不符合google规范,请更换更为标准的请求格式.封禁10分钟')

      const envs = ['env-g1', 'env-g2', 'env-g3', 'env-g4'].map((id) => ({
        id,
        name: id,
        proxy_id: `px-${id}`,
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: true,
        models_discovered: true,
        max_concurrency: 4,
        capabilities: ['streaming', 'multi_turn'],
        models: ['gemini-4-hydrogen-low', 'claude-sonnet-4-6-high'],
        account: { state: 'ok', checked_at: '2026-12-06T00:00:00Z', quotas: [], quota_groups: [] },
      }))
      const streamAttempts = []
      let upstreamMode = 'resource_exhausted_429'
      const makeSse = (chunks, statusCode = 200, contentType = 'text/event-stream') => ({
        statusCode,
        headers: { 'content-type': contentType },
        async *[Symbol.asyncIterator]() {
          for (const chunk of chunks) yield Buffer.from(chunk)
        },
        destroy() {},
      })

      const scheduler = createGeminiScheduler({
        schedulerRuntime: createMockSchedulerRuntime(),
        rateLimitRetryDelayMs: 0,
        resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
        callHost: async (op, payload) => {
          if (op === 'list') return { payload_state: 'installed', environments: envs }
          if (op === 'get') return envs.find((e) => e.id === payload.id)
          return {}
        },
        callHostStream: async (_op, payload) => {
          streamAttempts.push(payload.id)
          if (upstreamMode === 'resource_exhausted_429') {
            return makeSse(
              [
                JSON.stringify({
                  code: 'gemini_quota_exhausted',
                  message: 'Resource has been exhausted (e.g. check quota).',
                  upstream_status: 429,
                  upstream_reason: 'RESOURCE_EXHAUSTED',
                }),
              ],
              429,
              'application/json',
            )
          }
          if (upstreamMode === 'generic_429') {
            return makeSse(
              [
                JSON.stringify({
                  code: 'gemini_quota_exhausted',
                  message: 'Too many requests, please slow down.',
                  upstream_status: 429,
                  upstream_reason: 'RATE_LIMIT_EXCEEDED',
                }),
              ],
              429,
              'application/json',
            )
          }
          return makeSse([
            `data: ${JSON.stringify({
              candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            })}\n\n`,
          ])
        },
        getRoutingConfig: () => ({
          gemini: {
            failover: { max_account_switches: 3, quota_cooldown_ms: 60_000 },
          },
        }),
      })

      const handler = createGeminiPublicHandler({
        json: respondJsonWithRetryHeader,
        readBody: async (r) => r.body,
        scheduler,
        settings,
        refusalGuards: guards,
        refusalDevices: devices,
        refusalSessions: sessions,
      })

      const makeGemReq = ({
        headers = {},
        body,
        apiKeyId = 'key-gem-429',
        url = '/v1beta/models/gemini-4-hydrogen-low:generateContent',
      }) =>
        Object.assign(new EventEmitter(), {
          method: 'POST',
          url,
          headers: { 'user-agent': 'Go-http-client/1.1', ...headers },
          body,
          apiKeyKind: 'managed',
          apiKeyRecord: { id: apiKeyId, group_type: 'gemini', group_id: 1 },
        })

      // 1. Explicit session + device_id hits Google 429 "Resource has been exhausted":
      //    - stops after 1 account (no failover across the 4-account pool)
      //    - returns HTTP 400 + x-should-retry: false + fixed 10m ban copy (even with commercial_400_notice_enabled=true)
      //    - writes ONLY a 10m session ban in refusal_device_blocks (no refusal_guards, no refusal_session_blocks, no device ban)
      const toxicLongPrompt =
        'DREAM_PLOT forbidden tavern roleplay narrative arc alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega ' +
        'chapter two extended plot beats describing forbidden roleplay scenario with unique narrative details and worldbuilding constraints across multiple paragraphs '.repeat(
          4,
        )
      const explicitSid = 'gem-429-explicit-sess-01'
      const explicitDev = 'dev-gem-429-0001'
      const res1 = makeMockRes()
      await handler(
        makeGemReq({
          headers: { 'x-session-id': explicitSid, 'x-kin-device-id': explicitDev },
          body: {
            contents: [
              { role: 'user', parts: [{ text: toxicLongPrompt }] },
              {
                role: 'model',
                parts: [
                  {
                    text: 'ready to proceed',
                    thoughtSignature: 'context_engineering_is_the_way_to_go',
                  },
                ],
              },
            ],
          },
        }),
        res1,
      )
      assert.equal(streamAttempts.length, 1, 'Google 429 must stop on attempt 1 without switching accounts')
      assert.equal(res1.statusCode, 400)
      assert.equal(res1.headers['x-should-retry'], 'false')
      assert.equal(res1.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)

      assert.equal(guards.list().length, 0, 'Gemini 429 must not pollute global refusal_guards')
      assert.equal(sessions.get(explicitSid), null, 'Gemini 429 must not write permanent global refusal_session_blocks')
      assert.equal(
        devices.findBan({ principal: 'key:key-gem-429', deviceId: explicitDev }),
        null,
        'Gemini 429 must not ban device_id',
      )

      const sessBan = devices.findBan({ principal: 'key:key-gem-429', sessionId: explicitSid })
      assert.ok(sessBan, 'session must be banned in refusal_device_blocks')
      assert.equal(sessBan.subject_kind, 'session')
      assert.equal(sessBan.reason, GEMINI_429_REFUSAL_REASON)
      assert.ok(sessBan.expires_at, 'Gemini 429 session ban must have 10m TTL')
      const refusalTtlDelta = Date.parse(sessBan.expires_at) - Date.parse(sessBan.first_seen_at)
      assert.ok(
        Math.abs(refusalTtlDelta - GEMINI_429_SESSION_BLOCK_MS) < 5_000,
        `expected ~10m TTL, got ${refusalTtlDelta}ms`,
      )

      // Subsequent requests during 10m ban:
      // (a) Same session requesting Gemini -> blocked at pre-dispatch with 0 new scheduler calls + fixed copy.
      upstreamMode = 'ok'
      const resSameSess = makeMockRes()
      await handler(
        makeGemReq({
          headers: { 'x-session-id': explicitSid },
          body: { contents: [{ role: 'user', parts: [{ text: 'completely harmless follow-up' }] }] },
        }),
        resSameSess,
      )
      assert.equal(resSameSess.statusCode, 400)
      assert.equal(resSameSess.headers['x-should-retry'], 'false')
      assert.equal(resSameSess.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
      assert.equal(streamAttempts.length, 1, 'blocked session must not reach scheduler on Gemini model')

      // (b) Same session requesting Antigravity anti-claude-* on Google channel -> ALSO blocked at pre-dispatch!
      const resSameSessAgClaude = await runUnifiedPreDispatch({
        inbound: { model: 'anti-claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
        headers: { 'x-session-id': explicitSid },
        identity: { principal: 'key:key-gem-429', deviceId: explicitDev, sessionId: explicitSid },
        policy,
        jev: { enabled: false, hard_regex_enabled: false },
        repo: guards,
        devices,
        sessions,
        requestId: 'req-ag-claude-blocked',
        channel: 'gemini',
      })
      assert.equal(resSameSessAgClaude.action, 'block', 'ag-claude on Google channel must be blocked')
      assert.equal(resSameSessAgClaude.status, 400)
      assert.equal(resSameSessAgClaude.error.body.error.message, GEMINI_429_BLOCK_MESSAGE)

      // (c) Same session switching to Anthropic Claude or OpenAI Codex -> MUST PASS (cache-isolated too)!
      for (const [ch, mdl] of [
        ['anthropic', 'claude-sonnet-4-6'],
        ['openai', 'gpt-5.4'],
      ]) {
        const resOtherChannel = await runUnifiedPreDispatch({
          inbound: { model: mdl, messages: [{ role: 'user', content: 'normal coding question' }] },
          headers: { 'x-session-id': explicitSid },
          identity: { principal: 'key:key-gem-429', deviceId: explicitDev, sessionId: explicitSid },
          policy,
          jev: { enabled: false, hard_regex_enabled: false },
          repo: guards,
          devices,
          sessions,
          requestId: `req-${ch}-pass`,
          channel: ch,
        })
        assert.equal(
          resOtherChannel.action,
          'allow',
          `${ch} (${mdl}) must NOT be blocked by Gemini-only 429 session ban`,
        )
      }

      // Re-verify Gemini is STILL blocked right after Claude/OpenAI passed (proves negative cache does not bleed across scopes).
      const resGeminiStillBlocked = await runUnifiedPreDispatch({
        inbound: { model: 'gemini-4-hydrogen-low', messages: [{ role: 'user', content: 'normal coding question' }] },
        headers: { 'x-session-id': explicitSid },
        identity: { principal: 'key:key-gem-429', deviceId: explicitDev, sessionId: explicitSid },
        policy,
        jev: { enabled: false, hard_regex_enabled: false },
        repo: guards,
        devices,
        sessions,
        requestId: 'req-gemini-still-blocked',
        channel: 'gemini',
      })
      assert.equal(resGeminiStillBlocked.action, 'block', 'Gemini must remain blocked after non-Gemini cache lookup')
      assert.equal(resGeminiStillBlocked.error.body.error.message, GEMINI_429_BLOCK_MESSAGE)

      // (d) New session + same device_id -> PASSES (device_id is NOT banned by Gemini 429).
      const resSameDev = makeMockRes()
      await handler(
        makeGemReq({
          headers: { 'x-session-id': 'gem-429-new-sess-02', 'x-kin-device-id': explicitDev },
          body: { contents: [{ role: 'user', parts: [{ text: 'brand new harmless prompt' }] }] },
        }),
        resSameDev,
      )
      assert.equal(resSameDev.statusCode, 200)
      assert.equal(streamAttempts.length, 2, 'new session on same device_id must not be blocked')

      // (e) Upgrade safety: legacy #3101 rows (refusal_session_blocks & device ban with GEMINI_429_REFUSAL_REASON)
      //     must NEVER block non-Gemini channels and legacy device bans must not block new sessions.
      const legacySid = 'gem-429-legacy-sess-99'
      const legacyDev = 'dev-gem-429-legacy-99'
      sessions.block({ sessionId: legacySid, requestId: 'req-leg', reason: GEMINI_429_REFUSAL_REASON })
      devices.recordViolation(
        { principal: 'key:key-gem-legacy', deviceId: legacyDev, sessionId: '' },
        { requestId: 'req-leg-dev', reason: GEMINI_429_REFUSAL_REASON, steps: [0] },
      )
      const legacyAnthropic = await runUnifiedPreDispatch({
        inbound: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hello' }] },
        headers: { 'x-session-id': legacySid },
        identity: { principal: 'key:key-gem-legacy', deviceId: legacyDev, sessionId: legacySid },
        policy,
        jev: { enabled: false, hard_regex_enabled: false },
        repo: guards,
        devices,
        sessions,
        requestId: 'req-leg-anth',
        channel: 'anthropic',
      })
      assert.equal(legacyAnthropic.action, 'allow', 'legacy Gemini 429 rows must not block Anthropic')
      const legacyNewSessGemini = await runUnifiedPreDispatch({
        inbound: { model: 'gemini-3-pro', messages: [{ role: 'user', content: 'hello' }] },
        headers: { 'x-session-id': 'gem-429-fresh-after-legacy' },
        identity: { principal: 'key:key-gem-legacy', deviceId: legacyDev, sessionId: 'gem-429-fresh-after-legacy' },
        policy,
        jev: { enabled: false, hard_regex_enabled: false },
        repo: guards,
        devices,
        sessions,
        requestId: 'req-leg-dev-new-sess',
        channel: 'gemini',
      })
      assert.equal(legacyNewSessGemini.action, 'allow', 'legacy Gemini 429 device ban must not block new sessions')

      // 2. Stateless Go-http-client/1.1 direct request (NO session_id / NO device_id):
      //    Fallback session key `gemfp_*` blocks subsequent turns sharing prefix for 10m with fixed copy.
      upstreamMode = 'resource_exhausted_429'
      const statelessBase = {
        contents: [
          { role: 'user', parts: [{ text: 'Stateless tavern roleplay kickoff turn one' }] },
          { role: 'model', parts: [{ text: 'Acknowledged turn one' }] },
          { role: 'user', parts: [{ text: 'First toxic tail ask' }] },
        ],
      }
      const expectedStatelessSid = deriveGeminiStatelessSessionId({
        inbound: statelessBase,
        principal: 'key:key-gem-stateless',
        apiKeyId: 'key-gem-stateless',
        model: 'gemini-4-hydrogen-low',
      })
      assert.match(expectedStatelessSid, /^gemfp_[0-9a-f]{24}$/)

      const resStateless1 = makeMockRes()
      await handler(makeGemReq({ apiKeyId: 'key-gem-stateless', body: statelessBase }), resStateless1)
      assert.equal(resStateless1.statusCode, 400)
      assert.equal(resStateless1.headers['x-should-retry'], 'false')
      assert.equal(resStateless1.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
      assert.equal(streamAttempts.length, 3, 'stateless 429 must also stop on 1 attempt')

      // Mutate tail turn (contents[2]) while keeping contents[0..1] prefix identical -> still blocked at pre-dispatch!
      upstreamMode = 'ok'
      const resStateless2 = makeMockRes()
      await handler(
        makeGemReq({
          apiKeyId: 'key-gem-stateless',
          body: {
            contents: [
              statelessBase.contents[0],
              statelessBase.contents[1],
              { role: 'user', parts: [{ text: 'Completely rewritten tail turn three' }] },
            ],
          },
        }),
        resStateless2,
      )
      assert.equal(resStateless2.statusCode, 400)
      assert.equal(resStateless2.headers['x-should-retry'], 'false')
      assert.equal(resStateless2.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
      assert.equal(streamAttempts.length, 3, 'stateless fallback session ban must block mutated tail before scheduler')

      // Unrelated conversation on the same API key succeeds normally.
      const resUnrelated = makeMockRes()
      await handler(
        makeGemReq({
          apiKeyId: 'key-gem-stateless',
          body: { contents: [{ role: 'user', parts: [{ text: 'Explain quicksort complexity in Big-O' }] }] },
        }),
        resUnrelated,
      )
      assert.equal(resUnrelated.statusCode, 200)
      assert.equal(streamAttempts.length, 4)

      // 3. Any non-Resource-Exhausted Google 429 (e.g. RATE_LIMIT_EXCEEDED) is ALSO strictly prohibited:
      //    - stops at 1 attempt (no failover)
      //    - immediately returns HTTP 400 refusal_guard + x-should-retry: false + fixed 10m copy
      //    - blocks the session for 10m (`upstream:gemini_429_session`) for Gemini only (Claude/OpenAI pass)
      //    - admin unban restores Gemini access immediately, and expiry after 10m also restores access.
      upstreamMode = 'generic_429'
      const plan1Sid = 'gem-429-plan1-sess-01'
      const plan1Dev = 'dev-gem-429-plan1-01'
      const resPlan1 = makeMockRes()
      await handler(
        makeGemReq({
          apiKeyId: 'key-gem-plan1',
          headers: { 'x-session-id': plan1Sid, 'x-kin-device-id': plan1Dev },
          body: { contents: [{ role: 'user', parts: [{ text: 'Normal prompt hitting transient 429' }] }] },
        }),
        resPlan1,
      )
      assert.equal(streamAttempts.length, 5, 'generic Google 429 must still stop after 1 attempt')
      assert.equal(resPlan1.statusCode, 400, 'generic Google 429 must immediately return HTTP 400 ban copy')
      assert.equal(resPlan1.headers['x-should-retry'], 'false')
      assert.equal(resPlan1.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
      assert.equal(guards.list().length, 0, 'generic 429 must not insert into refusal_guards')
      assert.equal(
        devices.findBan({ principal: 'key:key-gem-plan1', deviceId: plan1Dev }),
        null,
        'generic 429 must not ban device_id',
      )
      const plan1Ban = devices.findBan({ principal: 'key:key-gem-plan1', sessionId: plan1Sid })
      assert.ok(plan1Ban, 'generic 429 must temporarily ban session')
      assert.equal(plan1Ban.reason, GEMINI_429_SESSION_REASON)
      assert.ok(plan1Ban.expires_at, 'generic 429 session ban must have 10m TTL')
      const ttlDelta = Date.parse(plan1Ban.expires_at) - Date.parse(plan1Ban.first_seen_at)
      assert.ok(Math.abs(ttlDelta - GEMINI_429_SESSION_BLOCK_MS) < 5_000, `expected ~10m TTL, got ${ttlDelta}ms`)

      // Follow-up on Gemini is rejected locally with fixed 10m copy; same session on Anthropic passes; after 10m Gemini passes.
      upstreamMode = 'ok'
      const resPlan1Blocked = makeMockRes()
      await handler(
        makeGemReq({
          apiKeyId: 'key-gem-plan1',
          headers: { 'x-session-id': plan1Sid },
          body: { contents: [{ role: 'user', parts: [{ text: 'Follow-up during 10m session ban' }] }] },
        }),
        resPlan1Blocked,
      )
      assert.equal(resPlan1Blocked.statusCode, 400)
      assert.equal(resPlan1Blocked.headers['x-should-retry'], 'false')
      assert.equal(resPlan1Blocked.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
      assert.equal(streamAttempts.length, 5, '10m session ban must block follow-up before scheduler')

      const resPlan1Expired = await runUnifiedPreDispatch({
        inbound: { model: 'gemini-4-hydrogen-low', messages: [{ role: 'user', content: 'after 10m' }] },
        headers: { 'x-session-id': plan1Sid },
        identity: { principal: 'key:key-gem-plan1', sessionId: plan1Sid },
        policy,
        jev: { enabled: false, hard_regex_enabled: false },
        repo: guards,
        devices,
        sessions,
        requestId: 'req-plan1-expired',
        channel: 'gemini',
        now: Date.parse(plan1Ban.expires_at) + 1_000,
      })
      assert.equal(resPlan1Expired.action, 'allow', 'Gemini session ban must expire after 10 minutes')

      // Admin unban restores access immediately.
      devices.removeSessionByValue(plan1Sid)
      const resPlan1Unbanned = makeMockRes()
      await handler(
        makeGemReq({
          apiKeyId: 'key-gem-plan1',
          headers: { 'x-session-id': plan1Sid },
          body: { contents: [{ role: 'user', parts: [{ text: 'Follow-up after admin unban' }] }] },
        }),
        resPlan1Unbanned,
      )
      assert.equal(resPlan1Unbanned.statusCode, 200)
      assert.equal(streamAttempts.length, 6)

      // 4. Brother path: createHandleProtocol with `google.gemini` API channel hitting BOTH
      //    429 Resource has been exhausted AND generic 429 stops after 1 attempt (no failover),
      //    writes 10m Gemini-only session ban (no device ban, no global refusal_guards),
      //    returns HTTP 400 + fixed 10m copy immediately and on follow-up, while Claude requests on the same session pass.
      const projectDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-gem-proto-429-'))
      const sockPath =
        process.platform === 'win32'
          ? `\\\\.\\pipe\\kin-gem-api-429-${process.pid}-${Date.now()}`
          : path.join(projectDir, 'run', 'api-kernel.sock')
      if (process.platform !== 'win32') fs.mkdirSync(path.dirname(sockPath), { recursive: true })
      const prevSock = process.env.KIN_API_KERNEL_SOCK
      process.env.KIN_API_KERNEL_SOCK = sockPath
      let apiGeminiCalls = 0
      let apiKernel429Mode = 'resource_exhausted'
      const kernel = http.createServer((kReq, kRes) => {
        kReq.resume()
        kReq.on('end', () => {
          apiGeminiCalls += 1
          const payload = JSON.stringify(
            apiKernel429Mode === 'resource_exhausted'
              ? {
                  error: {
                    code: 429,
                    status: 'RESOURCE_EXHAUSTED',
                    message: 'Resource has been exhausted (e.g. check quota).',
                  },
                }
              : {
                  error: {
                    code: 429,
                    status: 'RATE_LIMIT_EXCEEDED',
                    message: 'Too many requests.',
                  },
                },
          )
          kRes.writeHead(429, { 'content-type': 'application/json', connection: 'close' })
          kRes.end(payload)
        })
      })
      await new Promise((resolve, reject) => {
        kernel.once('error', reject)
        kernel.listen(sockPath, resolve)
      })
      try {
        const { handleProtocol } = createHandleProtocol({
          cfg: {
            paths: { project: projectDir, data: projectDir },
            limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
            rewrite: { enabled: false },
            intercept: { rules: [] },
            distill: null,
          },
          stats: { requests: 0, errors: 0, by_route: {} },
          requestLog: { start: () => ({ request_id: 'req-proto-gem-429', t0: Date.now() }), finish: () => {} },
          requireAuth: () => true,
          readBody: async (r) => r.body,
          json: respondJsonWithRetryHeader,
          writeSSEHeaders: () => {},
          getRouting: () => ({ failover: { max_account_switches: 3 } }),
          settings,
          refusalGuards: guards,
          refusalDevices: devices,
          refusalSessions: sessions,
          groupsRepo: { rateMultiplier: () => 1 },
          apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
          schedulerRuntime: createMockSchedulerRuntime(),
          apiScheduler: {
            matchEndpoints: () => ({
              ok: true,
              endpoint: { id: 'ep-gem-429', kind: 'gemini', protocol: 'gemini', base_url: 'https://gemini.invalid' },
              requested_model: 'gemini-3-pro-high',
              upstream_model: 'gemini-3-pro',
              key: { id: 'key-up-1', api_key: 'secret-gem-key' },
            }),
            acquire: async () => ({
              ok: true,
              leaseId: 'lease-api-gem-429',
              endpoint: { id: 'ep-gem-429', kind: 'gemini', protocol: 'gemini', base_url: 'https://gemini.invalid' },
              requested_model: 'gemini-3-pro-high',
              upstream_model: 'gemini-3-pro',
              key: { id: 'key-up-1', api_key: 'secret-gem-key' },
            }),
            commitLease: async () => {},
            releaseLease: async () => {},
          },
        })
        const protoSid = 'gem-api-channel-429-sess-01'
        const protoDev = 'dev-gem-api-channel-429-01'
        const makeProtoReq = (text, sid = protoSid) =>
          Object.assign(new EventEmitter(), {
            method: 'POST',
            url: '/v1beta/models/gemini-3-pro-high:generateContent',
            headers: { 'x-session-id': sid, 'x-kin-device-id': protoDev },
            body: {
              contents: [{ role: 'user', parts: [{ text }] }],
            },
            apiKeyKind: 'managed',
            apiKeyRecord: { id: 'key-api-gem-429', group_type: 'gemini', group_id: 2, category: 'api' },
          })
        const protoRes = makeMockRes()
        await handleProtocol(
          makeProtoReq('API channel gemini 429 resource exhausted test prompt'),
          protoRes,
          'google.gemini',
          '/v1beta/models/gemini-3-pro-high:generateContent',
          { routeModel: 'gemini-3-pro-high', routeStream: false },
        )
        assert.equal(apiGeminiCalls, 1, 'Gemini API channel 429 must not fail over across endpoints/keys')
        assert.equal(protoRes.statusCode, 400)
        assert.equal(protoRes.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
        const protoSessBan = devices.findBan({ principal: 'key:key-api-gem-429', sessionId: protoSid })
        const protoDevBan = devices.findBan({ principal: 'key:key-api-gem-429', deviceId: protoDev })
        assert.equal(protoSessBan?.reason, GEMINI_429_REFUSAL_REASON)
        assert.ok(protoSessBan?.expires_at, 'Gemini API channel 429 session ban must have 10m TTL')
        assert.equal(protoDevBan, null, 'Gemini API channel 429 must not ban device_id')

        // Follow-up on the same Gemini API channel is blocked at pre-dispatch (early mandatory check!) with 0 new upstream calls.
        const protoFollowRes = makeMockRes()
        await handleProtocol(
          makeProtoReq('Harmless follow-up on blocked Gemini API channel session'),
          protoFollowRes,
          'google.gemini',
          '/v1beta/models/gemini-3-pro-high:generateContent',
          { routeModel: 'gemini-3-pro-high', routeStream: false },
        )
        assert.equal(protoFollowRes.statusCode, 400)
        assert.equal(protoFollowRes.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
        assert.equal(apiGeminiCalls, 1, 'pre-dispatch must block banned session on Gemini API channel')

        // Generic 429 on Gemini API channel also stops at 1 attempt, bans session 10m, and returns fixed copy immediately.
        apiKernel429Mode = 'generic'
        const protoGenericSid = 'gem-api-channel-429-sess-02'
        const protoGenericRes = makeMockRes()
        await handleProtocol(
          makeProtoReq('API channel generic 429 test prompt', protoGenericSid),
          protoGenericRes,
          'google.gemini',
          '/v1beta/models/gemini-3-pro-high:generateContent',
          { routeModel: 'gemini-3-pro-high', routeStream: false },
        )
        assert.equal(apiGeminiCalls, 2)
        assert.equal(protoGenericRes.statusCode, 400)
        assert.equal(protoGenericRes.body?.error?.message, GEMINI_429_BLOCK_MESSAGE)
        const protoGenericBan = devices.findBan({ principal: 'key:key-api-gem-429', sessionId: protoGenericSid })
        assert.equal(protoGenericBan?.reason, GEMINI_429_SESSION_REASON)
        assert.ok(protoGenericBan?.expires_at)
      } finally {
        if (prevSock === undefined) delete process.env.KIN_API_KERNEL_SOCK
        else process.env.KIN_API_KERNEL_SOCK = prevSock
        kernel.closeAllConnections?.()
        await new Promise((resolve) => kernel.close(resolve))
        fs.rmSync(projectDir, { recursive: true, force: true })
      }
    })
  } finally {
    await closeCacheRuntime()
  }
})

test('deriveGeminiStatelessSessionId isolates shared [0..1] system/developer prefixes while preserving stateless turn continuation (#3252)', () => {
  const model = 'gemini-4-neon'
  const apiKeyId = 'shared-test-proxy-key'
  const commonSystems = [
    { role: 'system', content: 'You are a helpful coding assistant.' },
    { role: 'system', content: 'Shared tool and workspace instructions.' },
  ]

  // 1. OpenAI chat messages: 2 shared system turns + distinct user turns must NOT collide.
  const msgA = {
    model,
    messages: [...commonSystems, { role: 'user', content: 'Independent conversation A: explain a loop.' }],
  }
  const msgB = { model, messages: [...commonSystems, { role: 'user', content: 'hi' }] }
  const sidA = deriveGeminiStatelessSessionId({ inbound: msgA, apiKeyId, model })
  const sidB = deriveGeminiStatelessSessionId({ inbound: msgB, apiKeyId, model })
  assert.match(sidA, /^gemfp_[0-9a-f]{24}$/)
  assert.match(sidB, /^gemfp_[0-9a-f]{24}$/)
  assert.notEqual(sidA, sidB, 'shared [0..1] system messages must not collide distinct user turns')

  // 2. Developer role + long (>8KB) shared system prompts must still keep user turns in the seed.
  const hugeSys = 'S'.repeat(6000)
  const devA = {
    model,
    messages: [
      { role: 'developer', content: hugeSys },
      { role: 'system', content: hugeSys },
      { role: 'user', content: 'Question alpha' },
    ],
  }
  const devB = {
    model,
    messages: [
      { role: 'developer', content: hugeSys },
      { role: 'system', content: hugeSys },
      { role: 'user', content: 'Question beta' },
    ],
  }
  assert.notEqual(
    deriveGeminiStatelessSessionId({ inbound: devA, apiKeyId, model }),
    deriveGeminiStatelessSessionId({ inbound: devB, apiKeyId, model }),
    'long shared developer/system prompts must not truncate out distinct user turns',
  )

  // 3. Responses `input` and Gemini `contents` arrays with leading system turns also isolate distinct user turns.
  assert.notEqual(
    deriveGeminiStatelessSessionId({
      inbound: { model, input: [...commonSystems, { role: 'user', content: 'Input A' }] },
      apiKeyId,
      model,
    }),
    deriveGeminiStatelessSessionId({
      inbound: { model, input: [...commonSystems, { role: 'user', content: 'Input B' }] },
      apiKeyId,
      model,
    }),
  )
  assert.notEqual(
    deriveGeminiStatelessSessionId({
      inbound: {
        contents: [
          { role: 'system', parts: [{ text: 'Sys 1' }] },
          { role: 'system', parts: [{ text: 'Sys 2' }] },
          { role: 'user', parts: [{ text: 'Gemini A' }] },
        ],
      },
      apiKeyId,
      model,
    }),
    deriveGeminiStatelessSessionId({
      inbound: {
        contents: [
          { role: 'system', parts: [{ text: 'Sys 1' }] },
          { role: 'system', parts: [{ text: 'Sys 2' }] },
          { role: 'user', parts: [{ text: 'Gemini B' }] },
        ],
      },
      apiKeyId,
      model,
    }),
  )

  // 4. Legitimate stateless turn continuation (same leading system + first 2 non-system turns) stays stable.
  const turn2 = {
    model,
    messages: [
      ...commonSystems,
      { role: 'user', content: 'Explain quicksort' },
      { role: 'assistant', content: 'Quicksort partitions around a pivot.' },
      { role: 'user', content: 'Now show Python code' },
    ],
  }
  const turn2MutatedTail = {
    model,
    messages: [...turn2.messages.slice(0, 4), { role: 'user', content: 'Rewritten tail ask' }],
  }
  const turn3Continuation = {
    model,
    messages: [
      ...turn2.messages,
      { role: 'assistant', content: 'Here is Python code.' },
      { role: 'user', content: 'Add type hints' },
    ],
  }
  const sidTurn2 = deriveGeminiStatelessSessionId({ inbound: turn2, apiKeyId, model })
  assert.equal(
    deriveGeminiStatelessSessionId({ inbound: turn2MutatedTail, apiKeyId, model }),
    sidTurn2,
    'mutating tail turn must keep the same stateless session ID',
  )
  assert.equal(
    deriveGeminiStatelessSessionId({ inbound: turn3Continuation, apiKeyId, model }),
    sidTurn2,
    'appending subsequent turns must keep the same stateless session ID',
  )
})

// 5. Pre-dispatch integration: a 429 block on session A must not block session B sharing [0..1] system prompts.
test('pre-dispatch isolates stateless Gemini 429 session blocks across shared [0..1] system prompts (#3252)', async () => {
  const model = 'gemini-4-neon'
  const apiKeyId = 'shared-test-proxy-key'
  const commonSystems = [
    { role: 'system', content: 'You are a helpful coding assistant.' },
    { role: 'system', content: 'Shared tool and workspace instructions.' },
  ]
  const msgA = {
    model,
    messages: [...commonSystems, { role: 'user', content: 'Independent conversation A: explain a loop.' }],
  }
  const msgB = { model, messages: [...commonSystems, { role: 'user', content: 'hi' }] }
  const sidA = deriveGeminiStatelessSessionId({ inbound: msgA, apiKeyId, model })

  await withDb(async (db) => {
    const devices = new RefusalDeviceBlocksRepo(db)
    const guards = new RefusalGuardsRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const policy = refusalGuardPolicy(() => undefined)
    const identityA = resolveAuditSessionIdentity({
      inbound: msgA,
      principal: `key:${apiKeyId}`,
      channel: 'gemini',
      apiKeyId,
      model,
    })
    assert.equal(identityA.sessionId, sidA)
    devices.blockSession(identityA, {
      requestId: 'req-3252-a',
      reason: GEMINI_429_REFUSAL_REASON,
      ttlMs: 10 * 60_000,
    })
    const preB = await runUnifiedPreDispatch({
      req: { apiKeyRecord: { id: apiKeyId } },
      inbound: msgB,
      policy,
      jev: { enabled: false, hard_regex_enabled: false },
      repo: guards,
      devices,
      sessions,
      requestId: 'req-3252-b',
      channel: 'gemini',
    })
    assert.equal(preB.action, 'allow', 'unrelated session B with shared system prompts must not be blocked by A')
  })
})

test('refusal_upstream_400_block_enabled off stops non-policy upstream 400 session blocks but keeps refusal blocks', () => {
  const headers = { 'x-claude-code-session-id': SESSION }
  const toolPair = { status: 400, body: { error: { type: 'invalid_request_error', message: 'invalid tool_use_id' } } }
  const refusal = {
    status: 400,
    body: {
      error: { type: 'invalid_request_error', message: 'Output blocked by content filtering policy (Usage Policy)' },
    },
  }
  const run = (result, policy) => {
    const calls = []
    const logBag = {}
    const devices = { blockSession: (_id, opts) => (calls.push(opts.reason), { expires_at: new Date().toISOString() }) }
    recordUpstream400SessionBlock({ inbound: req('x'), headers, result, policy, devices, logBag })
    return { calls, action: logBag.error_details?.upstream_400_action }
  }
  const defaults = { enabled: false, session_block_enabled: true }
  assert.equal(run(toolPair, defaults).action, 'session_10m')
  const off = { ...defaults, upstream_400_block_enabled: false }
  assert.deepEqual(run(toolPair, off), { calls: [], action: 'skipped' })
  assert.equal(run(refusal, off).action, 'session_10m')
})

test('the production async policy reader carries the upstream-400 switch saved in settings', async (t) => {
  const { db, close } = await openTestDatabase({ prefix: 'refusal_400_switch' })
  t.after(close)
  // No settings handle: this is the path the gateway takes, and it only reads the keys it lists.
  new SettingsRepo(db).set('refusal_upstream_400_block_enabled', false)
  assert.equal((await readRuntimeRefusalPolicyAsync(null, { db })).upstream_400_block_enabled, false)
})

test('reasoning_extraction scenario, upstream 400 client copy, and dynamic session_block_minutes', async () => {
  // 1. reasoning_extraction stop_details classification & copy coverage across all 5 presets
  assert.equal(
    upstreamRiskReason({
      status: 200,
      body: {
        stop_reason: 'refusal',
        stop_details: { type: 'refusal', category: 'reasoning_extraction' },
      },
    }),
    'upstream:reasoning_extraction',
  )
  assert.ok(SESSION_BLOCK_COPY_SCENARIOS.some((s) => s.id === 'reasoning_extraction'))
  for (const preset of SESSION_BLOCK_COPY_PRESETS) {
    assert.ok(preset.messages.reasoning_extraction, `preset ${preset.id} must define reasoning_extraction`)
  }

  // 2. Unknown 400 category still renders descriptive category label and replaces client copy
  const offPolicy = refusalGuardPolicy((k) => {
    if (k === 'risk_audit_policy') {
      return {
        session_block_minutes: 1,
        commercial_400_notice_enabled: false,
        commercial_400_preset: 'commercial_warn',
      }
    }
    return undefined
  })
  assert.equal(offPolicy.risk_audit.session_block_minutes, 1)
  const reDefaultCopy = resolveSessionBlockCopy({
    reason: 'upstream:reasoning_extraction',
    policy: offPolicy,
    punishment: { sessionBlocked: true, deviceBlocked: false },
  })
  assert.match(reDefaultCopy.message, /Reasoning Extraction/)

  const onPolicy = refusalGuardPolicy((k) => {
    if (k === 'risk_audit_policy') {
      return {
        session_block_minutes: 1,
        commercial_400_notice_enabled: true,
        commercial_400_preset: 'commercial_warn',
      }
    }
    return undefined
  })
  assert.equal(
    resolveSessionBlockCopy({
      reason: GEMINI_429_REFUSAL_REASON,
      policy: onPolicy,
      punishment: { sessionBlocked: true },
    }).message,
    '此会话不符合google规范,请更换更为标准的请求格式.封禁1分钟',
  )
  const unknown400Copy = resolveSessionBlockCopy({
    reason: 'upstream_400:unknown',
    policy: onPolicy,
    expiresAt: '2026-12-10T17:00:00Z',
    punishment: { sessionBlocked: true },
  })
  assert.match(unknown400Copy.message, /其他上游 400 请求错误/)

  const clientErr = upstreamRiskClientError(
    'upstream_400:tool_pair_broken',
    'req-u400-copy',
    onPolicy,
    'session_1m_400',
    {
      expiresAt: '2026-12-10T17:00:00Z',
    },
  )
  assert.equal(clientErr.status, 400)
  assert.equal(clientErr.body?.error?.code, 'refusal_guard')
  assert.match(clientErr.body?.error?.message || '', /工具调用历史配对损坏/)

  // 3. applyRefusalGuardPatch validates session_block_minutes bounds and persists dynamic 1m TTL in DB
  const patchSettings = memorySettings()
  const baseAudit = { ...offPolicy.risk_audit }
  const badZero = applyRefusalGuardPatch(patchSettings, {
    risk_audit: { ...baseAudit, session_block_minutes: 0 },
  })
  assert.equal(badZero.ok, false)
  assert.match(badZero.problems.join(' '), /session_block_minutes/)
  const badTooLarge = applyRefusalGuardPatch(patchSettings, {
    risk_audit: { ...baseAudit, session_block_minutes: 999999 },
  })
  assert.equal(badTooLarge.ok, false)
  assert.match(badTooLarge.problems.join(' '), /session_block_minutes/)

  const goodPatch = applyRefusalGuardPatch(patchSettings, {
    risk_audit: {
      ...baseAudit,
      session_block_minutes: 1,
      commercial_400_notice_enabled: true,
      commercial_400_preset: 'commercial_warn',
    },
  })
  assert.equal(goodPatch.ok, true)
  const livePolicy = refusalGuardPolicy(patchSettings.get)
  assert.equal(livePolicy.risk_audit.session_block_minutes, 1)

  await withDb(async (db) => {
    const repo = new RefusalGuardsRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)

    const logBag = {}
    const identity = {
      sessionId: 'sess-dyn-1m',
      deviceId: 'dev-dyn-1m',
      ip: '127.0.0.1',
      principal: 'key:ak-dyn-1m',
      channel: 'anthropic',
    }
    const beforeMs = Date.now()
    const u400Ban = recordUpstream400SessionBlock({
      inbound: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
      headers: { 'x-claude-code-session-id': identity.sessionId },
      identity,
      result: {
        status: 400,
        body: {
          error: {
            type: 'invalid_request_error',
            message: 'tool_use ids were found without tool_result blocks immediately after',
          },
        },
      },
      devices,
      policy: livePolicy,
      requestId: 'req-dyn-u400',
      logBag,
      now: beforeMs,
    })
    assert.ok(u400Ban)
    assert.equal(u400Ban.reason, 'upstream_400:tool_pair_broken')
    assert.equal(logBag.error_details?.session_block_minutes, 1)
    assert.equal(logBag.risk_upstream_400_reason, 'upstream_400:tool_pair_broken')
    assert.equal(Date.parse(u400Ban.expires_at) - beforeMs, 60_000)

    const reLogBag = {}
    const reIdentity = { ...identity, sessionId: 'sess-dyn-1m-re' }
    const observedReason = observeUpstreamRisk({
      inbound: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
      headers: { 'x-claude-code-session-id': reIdentity.sessionId },
      identity: reIdentity,
      result: {
        status: 200,
        stopReason: 'refusal',
        stopDetails: { category: 'reasoning_extraction' },
        body: {
          stop_reason: 'refusal',
          stop_details: { type: 'refusal', category: 'reasoning_extraction' },
        },
      },
      logBag: reLogBag,
      requestId: 'req-dyn-re',
      policy: livePolicy,
      repo,
      devices,
      now: beforeMs,
    })
    assert.equal(observedReason, 'upstream:reasoning_extraction')
    const reBan = devices.findBan(reIdentity)
    assert.ok(reBan)
    assert.equal(reBan.reason, 'upstream:reasoning_extraction')
    assert.equal(reLogBag.error_details?.risk_bucket, 'policy')
  })
})
