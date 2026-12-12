import test from 'node:test'
import assert from 'node:assert/strict'
import { FailoverRunner as RawFailoverRunner, opaque429Tracker } from '../../src/lib/pool/failover-runner.mjs'
import { BARE_429_COOLDOWN_MS } from '../../src/lib/pool/upstream-error-policy.mjs'
import { createDailySessionGate, shouldGateSchedulerLease } from '../../src/lib/pool/daily-session-gate.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { StickyRouter } from '../../src/lib/pool/sticky-router.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { resolveOutboundSessionId } from '../../src/lib/identity/identity-rewrite.mjs'
import { prepareCragPrintBody } from '../../src/lib/protocol/crag-print-prompt.mjs'

function makeMockFailoverRuntime({ scheduler, config = {} } = {}) {
  let leaseSeq = 0
  const leases = new Map()
  const sessionLocks = new Map()

  const acquireSessionLock = async (sessionKey, timeoutMs, signal) => {
    if (!sessionKey) return () => {}
    if (signal?.aborted) throw Object.assign(new Error('aborted'), { name: 'AbortError' })
    let state = sessionLocks.get(sessionKey)
    if (!state) {
      state = { held: false, waiters: [] }
      sessionLocks.set(sessionKey, state)
    }
    const release = () => {
      const next = state.waiters.shift()
      if (next) {
        next.grant()
      } else {
        state.held = false
        if (sessionLocks.get(sessionKey) === state) sessionLocks.delete(sessionKey)
      }
    }
    if (!state.held) {
      state.held = true
      return release
    }
    await new Promise((resolve, reject) => {
      let settled = false
      const waiter = {
        grant() {
          if (settled) return
          settled = true
          clearTimeout(timer)
          signal?.removeEventListener?.('abort', onAbort)
          resolve()
        },
      }
      const removeWaiter = () => {
        const idx = state.waiters.indexOf(waiter)
        if (idx >= 0) state.waiters.splice(idx, 1)
      }
      const onAbort = () => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        removeWaiter()
        reject(Object.assign(new Error('aborted'), { name: 'AbortError' }))
      }
      const timer = setTimeout(
        () => {
          if (settled) return
          settled = true
          signal?.removeEventListener?.('abort', onAbort)
          removeWaiter()
          reject(
            new SchedulerApiError({
              status: 529,
              code: 'pool_overloaded',
              message: '号池负载过高，稍后再试',
              retryAfterSec: 1,
              explain: { reason: 'session_queue_timeout' },
            }),
          )
        },
        Math.max(1, Number(timeoutMs) || 900_000),
      )
      signal?.addEventListener?.('abort', onAbort, { once: true })
      state.waiters.push(waiter)
    })
    return release
  }

  const buildExcludedSet = (excludeNodes = []) => {
    const excluded = new Set()
    for (const key of excludeNodes || []) {
      const raw = String(key || '')
      excluded.add(raw)
      const id = raw.includes(':') ? raw.split(':').slice(1).join(':') : raw
      excluded.add(id)
      const match = (scheduler?.candidates || []).find((c) => c.vmId === id || c.accountId === id)
      if (match) {
        if (match.vmId) excluded.add(match.vmId)
        if (match.accountId) excluded.add(match.accountId)
      }
    }
    return excluded
  }

  const selectCandidate = async (params) => {
    if (!scheduler || typeof scheduler.selectAndReserve !== 'function') {
      throw new SchedulerApiError({
        status: 503,
        code: 'account_pool_exhausted',
        message: 'No eligible Claude accounts remain',
      })
    }
    const excluded = buildExcludedSet(params.excludeNodes)
    const pinVmId = params.pinNodeKey ? String(params.pinNodeKey).split(':').slice(1).join(':') : null
    let selected
    try {
      selected = await scheduler.selectAndReserve({
        excluded,
        model: params.model,
        pinVmId,
        skipSessionSlot: params.isEphemeralProbe === true,
        allowWait: params.noQueue !== true,
      })
    } catch (err) {
      if (err?.code === 'pool_wait_queue_full') {
        throw new SchedulerApiError({
          status: 529,
          code: 'pool_overloaded',
          message: '号池负载过高，稍后再试',
          retryAfterSec: 1,
          explain: { reason: 'pool_wait_queue_full' },
        })
      }
      throw err
    }
    if (!selected || !selected.ok) {
      const reason = selected?.reason || 'no_eligible_accounts'
      const retryMs = Number(selected?.retry_after_ms ?? selected?.soonest_available_ms)
      const retryAfterSec = Number.isFinite(retryMs) && retryMs > 0 ? Math.max(1, Math.ceil(retryMs / 1000)) : undefined
      if (reason === 'fable_requires_max') {
        throw new SchedulerApiError({
          status: 429,
          code: 'fable_requires_max',
          message: 'Fable requires a Max account',
          retryAfterSec: retryAfterSec ?? 1,
        })
      }
      if (reason === 'pool_rate_limited') {
        throw new SchedulerApiError({
          status: 429,
          code: 'pool_rate_limited',
          message: 'All accounts are rate limited',
          retryAfterSec: retryAfterSec ?? 1,
        })
      }
      if (reason === 'all_accounts_busy' || reason === 'pool_queue_timeout' || reason === 'pool_overload_cooldown') {
        throw new SchedulerApiError({
          status: 529,
          code: 'pool_overloaded',
          message: '号池负载过高，稍后再试',
          retryAfterSec: retryAfterSec ?? 1,
          explain: { reason, ...selected },
        })
      }
      throw new SchedulerApiError({
        status: 503,
        code: reason === 'pool_resting' ? 'pool_unavailable' : 'account_pool_exhausted',
        message: 'No eligible Claude accounts remain',
        retryAfterSec,
        explain: {
          reason,
          wait_ms: selected?.waitMs ?? 0,
          sticky_cleared: Boolean(selected?.sticky_cleared),
          ...selected,
        },
      })
    }
    return selected
  }

  return {
    candidateForLease(leaseId) {
      return leases.get(leaseId)?.candidate || null
    },
    async acquireNode(params, { signal } = {}) {
      const lockKey = params.isEphemeralProbe || params.skipSessionGate ? '' : String(params.sessionId || '')
      const releaseLock = await acquireSessionLock(lockKey, config.session_queue_timeout_ms, signal)
      try {
        const selected = await selectCandidate(params)
        const leaseId = `mock-lease-${++leaseSeq}`
        leases.set(leaseId, { candidate: selected, releaseLock })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId || '__default_claude__',
          selected_node: {
            node_type: 'claude_vm',
            node_id: selected.vmId,
            node_key: `claude_vm:${selected.vmId}`,
          },
          explain: { affinity: { why: selected.selectionReason || 'balanced' } },
        }
      } catch (err) {
        releaseLock()
        throw err
      }
    },
    async switchNode(body, { signal } = {}) {
      const prev = leases.get(body.release_lease_id)
      leases.delete(body.release_lease_id)
      const releaseLock = prev?.releaseLock || (() => {})
      try {
        prev?.candidate?.release?.()
      } catch {}
      if (signal?.aborted) {
        releaseLock()
        throw Object.assign(new Error('aborted'), { name: 'AbortError' })
      }
      try {
        const selected = await selectCandidate(body.next_attempt || {})
        const leaseId = `mock-lease-${++leaseSeq}`
        leases.set(leaseId, { candidate: selected, releaseLock })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: body.next_attempt?.originPoolId || '__default_claude__',
          selected_node: {
            node_type: 'claude_vm',
            node_id: selected.vmId,
            node_key: `claude_vm:${selected.vmId}`,
          },
          explain: { affinity: { why: selected.selectionReason || 'balanced' } },
        }
      } catch (err) {
        releaseLock()
        throw err
      }
    },
    async commitLease() {},
    async releaseLease(leaseId) {
      const rec = leases.get(leaseId)
      if (!rec) return
      leases.delete(leaseId)
      try {
        rec.candidate?.release?.()
      } catch {}
      rec.releaseLock()
    },
  }
}

class FailoverRunner extends RawFailoverRunner {
  constructor(opts = {}) {
    const scheduler = opts.scheduler || null
    const runtime =
      opts.schedulerRuntime ||
      makeMockFailoverRuntime({
        scheduler,
        config: opts.config || {},
      })
    if (scheduler && typeof scheduler.resolveCandidateForNode !== 'function') {
      scheduler.resolveCandidateForNode = (_node, meta) => {
        const cand = runtime.candidateForLease(meta?.leaseId)
        if (!cand) return null
        return {
          ...cand,
          nodeKey: cand.nodeKey || `claude_vm:${cand.vmId}`,
          leaseId: meta?.leaseId || null,
        }
      }
    }
    super({ ...opts, schedulerRuntime: runtime })
  }
}

class Scheduler {
  constructor(candidates) {
    this.candidates = candidates
    this.cooldowns = []
    this.successes = []
    this.releasedAccounts = []
    this.releasedStickies = []
    this.selectCalls = 0
  }

  async selectAndReserve({ excluded, avoid = null, allowWait = true }) {
    this.selectCalls++
    const open = this.candidates.filter((item) => !excluded.has(item.accountId) && !excluded.has(item.vmId))
    const preferred = avoid ? open.filter((item) => !avoid.has(item.accountId) && !avoid.has(item.vmId)) : open
    const candidate = preferred[0] || (allowWait ? open[0] : null)
    if (!candidate) return { ok: false, reason: 'no_eligible_accounts' }
    return { ...candidate, ok: true, release() {} }
  }

  markCooldown(candidate, update) {
    this.cooldowns.push({ candidate, update })
  }

  markSuccess(candidate) {
    this.successes.push(candidate)
  }

  releaseAccountSessions(value) {
    this.releasedAccounts.push(value)
  }

  releaseSticky(candidate, vmId, sessionKeys = []) {
    this.releasedStickies.push({ candidate, vmId, sessionKeys })
  }
}

class Attempts {
  items = []
  begin(item) {
    this.items.push({ ...item, state: 'started' })
  }
  complete(requestId, attemptNo, result) {
    const item = this.items.find((entry) => entry.requestId === requestId && entry.attemptNo === attemptNo)
    Object.assign(item, result, { state: 'completed' })
  }
}

function candidate(number) {
  return {
    vmId: `vm-0${number}`,
    accountId: `account-${number}`,
    selectionReason: number === 1 ? 'sticky' : 'balanced',
    waitMs: 0,
  }
}

function success(text = 'ok') {
  return {
    ok: true,
    status: 200,
    terminalState: 'verified',
    body: {
      type: 'message',
      id: 'msg_1',
      role: 'assistant',
      content: [{ type: 'text', text }],
      stop_reason: 'end_turn',
      usage: { input_tokens: 1, output_tokens: 1 },
    },
  }
}

test('slot OAuth load failure skips the bad VM without retrying or parking its account', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const visited = []
  const result = await runner.run({
    requestId: 'slot-oauth-unavailable',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: ({ candidate: selected }) => {
      visited.push(selected.vmId)
      return selected.vmId === 'vm-01'
        ? {
            ok: false,
            status: 503,
            upstreamExecutions: 0,
            terminalState: 'rejected',
            body: { type: 'error', error: { type: 'worker_error', code: 'slot_oauth_unavailable' } },
          }
        : success()
    },
  })
  assert.deepEqual(visited, ['vm-01', 'vm-02'])
  assert.equal(result.ok, true)
  assert.equal(result.attemptCount, 1)
  assert.deepEqual(scheduler.cooldowns, [])
  assert.deepEqual(scheduler.releasedAccounts, [])
})

test('a CRAG quota change after selection skips that VM without a cooldown or upstream replay', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const visited = []
  const result = await runner.run({
    requestId: 'crag-seat-downgrade',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: ({ candidate: selected }) => {
      visited.push(selected.vmId)
      return selected.vmId === 'vm-01'
        ? {
            ok: false,
            status: 403,
            terminalState: 'rejected',
            upstreamExecutions: 0,
            body: { type: 'error', error: { type: 'permission_error', code: 'license_crag_host_over_quota' } },
          }
        : success()
    },
  })
  assert.deepEqual(visited, ['vm-01', 'vm-02'])
  assert.equal(result.ok, true)
  assert.equal(result.attemptCount, 1)
  assert.deepEqual(scheduler.cooldowns, [])
})

test('a transient CRAG usage check after selection moves to another VM without a cooldown', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const visited = []
  const result = await runner.run({
    requestId: 'crag-usage-unverified',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: ({ candidate: selected }) => {
      visited.push(selected.vmId)
      return selected.vmId === 'vm-01'
        ? {
            ok: false,
            status: 403,
            terminalState: 'rejected',
            upstreamExecutions: 0,
            committed: false,
            body: {
              type: 'error',
              error: { type: 'permission_error', code: 'license_crag_host_usage_unverified' },
            },
          }
        : success()
    },
  })
  assert.deepEqual(visited, ['vm-01', 'vm-02'])
  assert.equal(result.ok, true)
  assert.deepEqual(scheduler.cooldowns, [])
})

test('failed attempt logging returns the permit without dispatch or failover', async () => {
  let releases = 0
  const scheduler = new Scheduler([])
  scheduler.selectAndReserve = async () => ({ ...candidate(1), ok: true, release: () => releases++ })
  const attemptsRepo = {
    begin: () => {
      throw new Error('attempt log unavailable')
    },
  }
  const runner = new FailoverRunner({ scheduler, attemptsRepo })
  await assert.rejects(
    runner.run({
      requestId: 'logging-failed',
      model: 'claude-sonnet-test',
      canonicalBody: { model: 'claude-sonnet-test' },
      callAttempt: () => assert.fail('must not dispatch'),
    }),
    /attempt log unavailable/,
  )
  assert.equal(releases, 1)
  assert.deepEqual(scheduler.cooldowns, [])
})

test('abort during request preparation never dispatches and returns the permit', async () => {
  let releases = 0
  const controller = new AbortController()
  const scheduler = new Scheduler([])
  scheduler.selectAndReserve = async () => ({ ...candidate(1), ok: true, release: () => releases++ })
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'prepare-aborted',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    signal: controller.signal,
    applyAttempt: async (body) => {
      controller.abort()
      return body
    },
    callAttempt: () => assert.fail('must not dispatch'),
  })
  assert.equal(result.status, 499)
  assert.equal(result.attemptCount, 0)
  assert.equal(releases, 1)
})

test('unsupported classifier runtime stops without counting execution or cooling accounts', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  let calls = 0
  const result = await runner.run({
    requestId: 'classifier-runtime',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6' },
    callAttempt: async () => {
      calls++
      return {
        ok: false,
        status: 400,
        upstreamExecutions: 0,
        terminalState: 'rejected',
        body: {
          error: {
            type: 'invalid_request_error',
            code: 'classifier_runtime_unsupported',
            message: 'unsupported runtime',
          },
        },
      }
    },
  })
  assert.equal(calls, 1)
  assert.equal(result.attemptCount, 0)
  assert.equal(result.body.error.code, 'classifier_runtime_unsupported')
  assert.deepEqual(scheduler.cooldowns, [])
  assert.equal(scheduler.selectCalls, 1)
})

test('invalid panel cache layout stops before execution without rotating or cooling accounts', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const attempts = new Attempts()
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts })
  const result = await runner.run({
    requestId: 'invalid-cache-layout',
    model: 'claude-opus-5-5',
    canonicalBody: { model: 'claude-opus-5-5' },
    applyAttempt: () => {
      const error = new Error('Cache TTL must place 1h before 5m.')
      error.status = 400
      error.body = { error: { type: 'invalid_request_error', code: 'invalid_cache_control', message: error.message } }
      throw error
    },
    callAttempt: () => assert.fail('invalid cache layout must not execute'),
  })
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'invalid_cache_control')
  assert.equal(result.attemptCount, 0)
  assert.equal(scheduler.selectCalls, 1)
  assert.deepEqual(scheduler.cooldowns, [])
  assert.equal(attempts.items[0].errorScope, 'request')
})

test('oversized CRAG zero replace stops before execution without cooling accounts', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const attempts = new Attempts()
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts })
  const result = await runner.run({
    requestId: 'crag-replace-too-large',
    model: 'claude-opus-5-5',
    canonicalBody: { model: 'claude-opus-5-5' },
    applyAttempt: () => {
      const error = new Error('prompt too large for original CLI replace mode')
      error.status = 400
      error.body = { error: { type: 'invalid_request_error', code: 'crag_prompt_too_large', message: error.message } }
      throw error
    },
    callAttempt: () => assert.fail('oversized replace must not execute'),
  })
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'crag_prompt_too_large')
  assert.equal(result.attemptCount, 0)
  assert.equal(scheduler.selectCalls, 1)
  assert.deepEqual(scheduler.cooldowns, [])
  assert.equal(attempts.items[0].errorScope, 'request')
})

test('unsupported CRAG provider tool reports its field without execution or account rotation', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const attempts = new Attempts()
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts })
  const model = 'claude-sonnet-5-5'
  const result = await runner.run({
    requestId: 'unsupported-provider-tool',
    model,
    canonicalBody: { model, tools: [{ type: 'web_search_20250305', name: 'web_search' }] },
    applyAttempt: (body) => prepareCragPrintBody(body, { capabilities: ['generation_controls_v3'] }),
    callAttempt: () => assert.fail('unsupported provider tool must not execute'),
  })
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'invalid_kernel_request')
  assert.equal(result.body.error.param, 'tools[0].type')
  assert.equal(result.attemptCount, 0)
  assert.equal(scheduler.selectCalls, 1)
  assert.deepEqual(scheduler.cooldowns, [])
  assert.equal(attempts.items[0].errorScope, 'request')
})

test('account1 quota exhausted rotates to account2 and commits final sticky', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const attempts = new Attempts()
  const runner = new FailoverRunner({
    scheduler,
    attemptsRepo: attempts,
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-1',
    canonicalBody: { model: 'claude-opus-test', metadata: { user_id: 'caller' } },
    model: 'claude-opus-test',
    stickyKey: 'conversation-1',
    applyAttempt: (body, selected) => {
      body.metadata.user_id = selected.accountId
      return body
    },
    callAttempt: ({ candidate: selected, body }) => {
      seen.push({ accountId: selected.accountId, userId: body.metadata.user_id })
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 429,
          terminalState: 'rejected',
          body: { error: { type: 'rate_limit_error', message: '5h exhausted' } },
          headers: { 'anthropic-ratelimit-unified-5h-status': 'rejected' },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.equal(result.attemptCount, 2)
  assert.deepEqual(seen, [
    { accountId: 'account-1', userId: 'account-1' },
    { accountId: 'account-2', userId: 'account-2' },
  ])
  assert.equal(scheduler.cooldowns.length, 1)
  assert.equal(scheduler.cooldowns[0].candidate.accountId, 'account-1')
  assert.deepEqual(scheduler.releasedAccounts, [{ accountId: 'account-1', vmId: 'vm-01' }])
  assert.equal(attempts.items.length, 2)
  assert.equal(attempts.items[1].terminalState, 'verified')
})

async function createTestStickyRouter(t, prefix) {
  const testDb = await openTestDatabase({ prefix })
  const sticky = new StickyRouter({
    db: testDb.db,
    pgPool: testDb.pgPool,
    config: { sticky: { enabled: true } },
  })
  t.after(async () => {
    await sticky.flushPendingWrites()
    await testDb.close()
  })
  return sticky
}

test('slot_busy spill serves the turn elsewhere but keeps the session pinned', async (t) => {
  const sticky = await createTestStickyRouter(t, 'failover_slot_busy')
  const callerSession = 'slot-busy-caller'
  const stickyKey = sticky.canonicalSessionKey(callerSession)
  sticky.bind(stickyKey, { accountId: 'account-1', vmId: 'vm-01', sessionId: 'stored-home' }, { countHit: false })
  const selections = [1, 2].map((n) => ({
    ok: true,
    accountId: `account-${n}`,
    vmId: `vm-0${n}`,
    seatKey: `seat:sess:${callerSession}`,
    release() {},
  }))
  let index = 0
  const scheduler = {
    async selectAndReserve() {
      return selections[Math.min(index++, selections.length - 1)]
    },
    markSuccess() {},
    markCooldown() {},
    releaseAccountSessions() {
      assert.fail('capacity spill must not unbind')
    },
  }
  const runner = new FailoverRunner({ scheduler, stickyRouter: sticky, config: { same_account_retry_delay_ms: 0 } })
  let clock = 1_000
  const result = await runner.run({
    requestId: 'req-spill',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey,
    seatKey: `seat:sess:${callerSession}`,
    applyAttempt: (body, selected, extra) => ({
      body,
      meta: {
        sessionId: resolveOutboundSessionId(callerSession, {
          vmId: selected.vmId,
          epoch: extra.outboundEpoch || `${clock++}:${selected.vmId}`,
        }),
      },
    }),
    callAttempt: ({ candidate: selected }) =>
      selected.accountId === 'account-1'
        ? {
            ok: false,
            status: 503,
            terminalState: 'rejected',
            body: { error: { type: 'api_error', code: 'slot_busy', message: 'no free slot' } },
          }
        : success(),
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual((({ accountId, vmId, sessionId }) => ({ accountId, vmId, sessionId }))(sticky.resolve(stickyKey)), {
    accountId: 'account-1',
    vmId: 'vm-01',
    sessionId: 'stored-home',
  })
})

test('a late device-affinity hop does not overwrite a newer cross-account session pin', async (t) => {
  const sticky = await createTestStickyRouter(t, 'failover_device_move')
  const callerSession = 'device-move-race'
  const stickyKey = sticky.canonicalSessionKey(callerSession)
  sticky.bind(stickyKey, { accountId: 'account-1', vmId: 'vm-01', sessionId: 'old-outbound' }, { countHit: false })
  const scheduler = new Scheduler([
    { ...candidate(2), selectionReason: 'device-affinity', seatKey: `seat:sess:${callerSession}` },
  ])
  const runner = new FailoverRunner({ scheduler, stickyRouter: sticky })
  const result = await runner.run({
    requestId: 'req-device-move-race',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey,
    seatKey: `seat:sess:${callerSession}`,
    applyAttempt: (body) => ({ body, meta: { sessionId: 'moved-outbound' } }),
    callAttempt: () => {
      sticky.bind(
        stickyKey,
        { accountId: 'account-3', vmId: 'vm-03', sessionId: 'newer-outbound' },
        { allowMove: true, replaceSession: true },
      )
      return success()
    },
  })
  assert.equal(result.ok, true)
  const bound = sticky.resolve(stickyKey)
  assert.equal(bound.accountId, 'account-3')
  assert.equal(bound.vmId, 'vm-03')
  assert.equal(bound.sessionId, 'newer-outbound')
})

test('#A20: a late completion never writes back a pin another request released', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const pins = new Map([['conversation-1', { accountId: 'account-1', vmId: 'vm-01', generation: 3 }]])
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: {
      resolve: (key) => pins.get(key) || null,
      bind: (key, value) => pins.set(key, { ...value, generation: (pins.get(key)?.generation || 0) + 1 }),
    },
  })
  const result = await runner.run({
    requestId: 'req-late',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'conversation-1',
    callAttempt: () => {
      // While this hop streams, a quota exclusion elsewhere releases the pin.
      pins.delete('conversation-1')
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-1')
  assert.equal(pins.has('conversation-1'), false)
})

test('verified hop forwards session and parent identity to Rust scheduler runtime', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const acquireCalls = []
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const schedulerRuntime = {
    ...baseRt,
    async acquireNode(params, opts) {
      acquireCalls.push(params)
      return baseRt.acquireNode(params, opts)
    },
  }
  const runner = new FailoverRunner({ scheduler, schedulerRuntime })
  const result = await runner.run({
    requestId: 'req-family',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'child-sess',
    inboundIdentity: {
      sessionId: 'child-sess',
      parentSessionId: 'root-sess',
      sessionSource: 'subagent',
    },
    rootSessionId: 'root-sess',
    deviceKey: 'dev:aabbcc',
    callAttempt: () => success(),
  })
  assert.equal(result.ok, true)
  assert.equal(acquireCalls.length, 1)
  assert.equal(acquireCalls[0].sessionId, 'child-sess')
  assert.equal(acquireCalls[0].parentSessionId, 'root-sess')
  assert.equal(acquireCalls[0].machineId, 'dev:aabbcc')
})

test('probe hop passes isEphemeralProbe and machineId without writing legacy Node session pins', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const acquireCalls = []
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const schedulerRuntime = {
    ...baseRt,
    async acquireNode(params, opts) {
      acquireCalls.push(params)
      return baseRt.acquireNode(params, opts)
    },
  }
  const sessionBindings = []
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime,
    stickyRouter: {
      bind: (key, value, opts) => sessionBindings.push({ key, value, opts }),
    },
  })
  const result = await runner.run({
    requestId: 'req-probe-seatless',
    canonicalBody: { model: 'claude-haiku-test' },
    model: 'claude-haiku-test',
    stickyKey: null,
    stickyKeys: [],
    stickyDeviceId: 'device-1',
    deviceKey: 'dev2:device-1',
    skipSessionSeat: true,
    callAttempt: () => success(),
  })
  assert.equal(result.ok, true)
  assert.equal(acquireCalls.length, 1)
  assert.equal(acquireCalls[0].isEphemeralProbe, true)
  assert.equal(acquireCalls[0].machineId, 'device-1')
  assert.deepEqual(sessionBindings, [])
})

test('request-scoped entitlement error does not walk the pool', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-2',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: () => ({
      ok: false,
      status: 429,
      terminalState: 'rejected',
      body: { error: { message: 'Usage credits are required for fast mode' } },
    }),
  })
  assert.equal(result.ok, false)
  assert.equal(result.attemptCount, 1)
  assert.equal(scheduler.selectCalls, 1)
  assert.equal(scheduler.cooldowns.length, 0)
})

test('bare 429s apply bounded short cooldown without releasing sessions and reach a healthy third account', async () => {
  for (const model of ['claude-sonnet-test', 'claude-fable-test']) {
    const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
    const runner = new FailoverRunner({ scheduler })
    const seen = []
    const result = await runner.run({
      requestId: `req-bare-third-${model}`,
      model,
      callAttempt: ({ candidate: selected }) => {
        seen.push(selected.accountId)
        if (selected.accountId === 'account-3') return success('third-ok')
        return {
          ok: false,
          status: 429,
          terminalState: 'rejected',
          body: { error: { type: 'rate_limit_error', message: 'Error' } },
        }
      },
    })
    assert.equal(result.ok, true, model)
    assert.equal(result.status, 200, model)
    assert.deepEqual(seen, ['account-1', 'account-2', 'account-3'], model)
    assert.equal(scheduler.selectCalls, 3, model)
    assert.equal(scheduler.cooldowns.length, 2, model)
    for (const c of scheduler.cooldowns) {
      assert.equal(c.update.reason, 'rate_limited_unknown', model)
      assert.ok(c.update.until > Date.now() && c.update.until <= Date.now() + BARE_429_COOLDOWN_MS + 1000, model)
    }
    assert.deepEqual(scheduler.releasedAccounts, [], 'soft cooldown must not release sessions')
  }

  // When all 5 accounts answer bare 429, default max_account_switches=3 derives account_cap=4 (1+3).
  const allScheduler = new Scheduler([candidate(1), candidate(2), candidate(3), candidate(4), candidate(5)])
  const allSeen = []
  const stopped = await new FailoverRunner({ scheduler: allScheduler }).run({
    requestId: 'req-bare-all5',
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      allSeen.push(selected.accountId)
      return {
        ok: false,
        status: 429,
        terminalState: 'rejected',
        body: { error: { type: 'rate_limit_error', message: 'Error' } },
      }
    },
  })
  assert.equal(stopped.status, 429)
  assert.equal(stopped.account_cap, 4)
  assert.deepEqual(allSeen, ['account-1', 'account-2', 'account-3', 'account-4'])
  assert.equal(allScheduler.selectCalls, 4)
})

/**
 * An opaque CRAG 429 is a bare 429 whose provider-side observation carries no
 * rate-limit headers at all. #1139 made a single one stop the request without
 * cooling anything down, because one such response proves nothing. These cases
 * pin that first-hit behaviour and the escalation that follows repetition.
 */
function opaque429() {
  return {
    ok: false,
    status: 429,
    terminalState: 'rejected',
    headers: {},
    body: { error: { type: 'rate_limit_error', message: 'Error' } },
    providerResult: {
      schema_version: 2,
      source: 'provider_http',
      http_status: 429,
      error: { type: 'rate_limit_error', message: 'Error' },
      response_headers: {},
    },
  }
}

test('#4 a single opaque CRAG 429 still stops without cooling anything down', async () => {
  opaque429Tracker.reset()
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-opaque-single',
    model: 'claude-sonnet-test',
    callAttempt: opaque429,
  })
  assert.equal(result.status, 429)
  assert.equal(result.policy.reason, 'crag_opaque_429')
  assert.equal(result.attemptCount, 1, 'must not walk the pool on the first hit')
  assert.deepEqual(scheduler.cooldowns, [])
  assert.deepEqual(scheduler.releasedAccounts, [])
})

test('#4 repeated opaque CRAG 429s cool the model down and move to another slot', async () => {
  opaque429Tracker.reset()
  const model = 'claude-sonnet-test'

  // Hits below the threshold keep the #1139 behaviour verbatim.
  for (const hit of [1, 2]) {
    const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
    const runner = new FailoverRunner({ scheduler })
    const hitResult = await runner.run({ requestId: `req-opaque-${hit}`, model, callAttempt: opaque429 })
    assert.equal(hitResult.policy.reason, 'crag_opaque_429', `hit ${hit}`)
    assert.deepEqual(scheduler.cooldowns, [], `hit ${hit} must not cool anything`)
    assert.equal(opaque429Tracker.streak('account-1', model), hit)
  }

  // The third one escalates to a model-level cooldown and hops off the slot.
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({ requestId: 'req-opaque-3', model, callAttempt: opaque429 })
  const cooled = scheduler.cooldowns.find((entry) => entry.update.reason === 'crag_opaque_429_model_cooldown')
  assert.ok(cooled, 'the streak must produce a model cooldown')
  assert.equal(cooled.candidate.accountId, 'account-1')
  assert.equal(cooled.update.model, model, 'cooldown must be scoped to the model, not the whole account')
  assert.ok(cooled.update.until > Date.now(), 'cooldown must be in the future')
  assert.ok(result.attemptCount >= 2, 'escalation must try another slot')
  // Model scope must not drag the account's other conversations off the slot.
  assert.deepEqual(scheduler.releasedAccounts, [])
})

test('#4 the opaque 429 streak is per (account, model) and clears on success', async () => {
  opaque429Tracker.reset()
  const runner = (scheduler) => new FailoverRunner({ scheduler })

  // Two hits on one model leave a sibling model untouched.
  for (const hit of [1, 2]) {
    const scheduler = new Scheduler([candidate(1), candidate(2)])
    await runner(scheduler).run({
      requestId: `req-opaque-sonnet-${hit}`,
      model: 'claude-sonnet-test',
      callAttempt: opaque429,
    })
  }
  assert.equal(opaque429Tracker.streak('account-1', 'claude-sonnet-test'), 2)
  assert.equal(opaque429Tracker.streak('account-1', 'claude-opus-test'), 0, 'must not bleed across models')
  assert.equal(opaque429Tracker.streak('account-2', 'claude-sonnet-test'), 0, 'must not bleed across accounts')

  // A verified success resets the streak, so the next hit starts from one.
  const okScheduler = new Scheduler([candidate(1), candidate(2)])
  await runner(okScheduler).run({
    requestId: 'req-opaque-recover',
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(opaque429Tracker.streak('account-1', 'claude-sonnet-test'), 0)

  const afterScheduler = new Scheduler([candidate(1), candidate(2)])
  const after = await runner(afterScheduler).run({
    requestId: 'req-opaque-after',
    model: 'claude-sonnet-test',
    callAttempt: opaque429,
  })
  assert.equal(after.policy.reason, 'crag_opaque_429', 'a cleared streak must not escalate on the next hit')
  assert.deepEqual(afterScheduler.cooldowns, [])
})

test('max_accounts_per_request caps distinct attempted accounts even on 0-execution slot_busy misses', async () => {
  const s1 = new Scheduler([candidate(1), candidate(2), candidate(3), candidate(4)])
  const seen1 = []
  const res1 = await new FailoverRunner({ scheduler: s1, config: { max_accounts_per_request: 1 } }).run({
    requestId: 'req-account-cap-1',
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen1.push(selected.accountId)
      return { ok: false, status: 503, upstreamExecutions: 0, body: { error: { code: 'slot_busy' } } }
    },
  })
  assert.deepEqual(seen1, ['account-1'])
  assert.equal(res1.account_cap, 1)
  assert.equal(s1.selectCalls, 1)

  // Default max_accounts_per_request=3 with max_account_switches=3 must stop at 3 distinct accounts (never 1+3=4).
  const s3 = new Scheduler([candidate(1), candidate(2), candidate(3), candidate(4)])
  const seen3 = []
  const res3 = await new FailoverRunner({
    scheduler: s3,
    config: { max_accounts_per_request: 3, max_account_switches: 3 },
  }).run({
    requestId: 'req-account-cap-3-slot-busy',
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen3.push(selected.accountId)
      return { ok: false, status: 503, upstreamExecutions: 0, body: { error: { code: 'slot_busy' } } }
    },
  })
  assert.deepEqual(seen3, ['account-1', 'account-2', 'account-3'])
  assert.equal(res3.account_cap, 3)
  assert.equal(s3.selectCalls, 3)
})

test('committed realtime stream failure never switches accounts', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-3',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stream: true,
    callAttempt: ({ onCommit }) => {
      onCommit()
      return {
        ok: false,
        status: 200,
        committed: true,
        terminalState: 'incomplete',
        body: { error: { message: 'stream closed' } },
      }
    },
  })
  assert.equal(result.finalState, 'incomplete')
  assert.equal(result.attemptCount, 1)
  assert.equal(scheduler.selectCalls, 1)
})

test('unconfirmed cluster delivery stops account failover even before any client output', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'cluster-unconfirmed',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stream: true,
    callAttempt: () => ({
      ok: false,
      status: 0,
      transportError: true,
      committed: false,
      clusterDeliveryUnconfirmed: true,
      terminalState: 'transport_error',
      body: { error: { code: 'worker_timeout', message: 'slot worker timeout' } },
    }),
  })
  assert.equal(result.policy.reason, 'cluster_delivery_unconfirmed')
  assert.equal(result.attemptCount, 1)
  assert.equal(scheduler.selectCalls, 1)
  assert.equal(scheduler.cooldowns.length, 0)
})

test('cloudflare 403 does not trigger SOCKS disconnect', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const failures = []
  const runner = new FailoverRunner({
    scheduler,
    onProxyFailure: (vmId, reason) => failures.push({ vmId, reason }),
  })
  const result = await runner.run({
    requestId: 'req-cf',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 403,
          terminalState: 'rejected',
          body: { error: { message: '<html>cloudflare</html>' } },
        }
      }
      return success()
    },
  })
  assert.equal(failures.length, 0)
})

test('proxy transport error notifies onProxyFailure then rotates', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const failures = []
  const runner = new FailoverRunner({
    scheduler,
    onProxyFailure: (vmId, reason) => failures.push({ vmId, reason }),
  })
  const result = await runner.run({
    requestId: 'req-proxy',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 0,
          transportError: true,
          terminalState: 'transport_error',
          body: { error: { code: 'worker_transport_error', message: 'SOCKS proxy dial failed' } },
        }
      }
      return success()
    },
  })
  assert.ok(failures.length >= 1)
  assert.equal(failures[0].vmId, 'vm-01')
  assert.equal(failures[0].reason, 'proxy_transport_failure')
})

function badGateway(message = 'net/http: timeout awaiting response headers') {
  return {
    ok: false,
    status: 502,
    terminalState: 'error',
    body: {
      type: 'error',
      error: {
        type: 'api_error',
        code: 'upstream_transport_error',
        message,
      },
    },
  }
}

test('signature error is repaired once on the same account when enabled', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { signature_repair: true } })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-4',
    canonicalBody: {
      model: 'claude-opus-test',
      thinking: { type: 'enabled' },
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'x' },
            { type: 'text', text: 'keep' },
          ],
        },
      ],
    },
    model: 'claude-opus-test',
    callAttempt: ({ body }) => {
      calls++
      if (calls === 1) {
        return {
          ok: false,
          status: 400,
          terminalState: 'rejected',
          body: { error: { message: 'thinking.signature: Field required' } },
        }
      }
      assert.equal(body.thinking, undefined)
      assert.deepEqual(body.messages[0].content, [
        { type: 'text', text: 'x' },
        { type: 'text', text: 'keep' },
      ])
      return success('repaired')
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.attemptCount, 2)
  assert.equal(calls, 2)
})

test('search history repair still runs when the rejected hop outlived the deadline', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { total_retry_deadline_ms: 20 } })
  const bodies = []
  const result = await runner.run({
    requestId: 'req-search-slow-400',
    canonicalBody: {
      model: 'claude-opus-test',
      messages: [
        { role: 'user', content: 'find it' },
        {
          role: 'assistant',
          content: [
            { type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search', input: { query: 'mac mini' } },
            {
              type: 'web_search_tool_result',
              tool_use_id: 'srvtoolu_1',
              content: [{ type: 'web_search_result', title: 'T', url: 'https://a.example', encrypted_content: 'AAAA' }],
            },
            { type: 'text', text: 'found' },
          ],
        },
        { role: 'user', content: 'go on' },
      ],
    },
    model: 'claude-opus-test',
    callAttempt: async ({ body }) => {
      bodies.push(body)
      if (bodies.length === 1) {
        await new Promise((resolve) => setTimeout(resolve, 40))
        return {
          ok: false,
          status: 400,
          terminalState: 'rejected',
          body: {
            type: 'error',
            error: {
              type: 'invalid_request_error',
              message: 'messages.1.content.0: Invalid `encrypted_content` in `search_result` block',
            },
          },
        }
      }
      return success('repaired')
    },
  })
  assert.equal(result.ok, true)
  assert.equal(bodies.length, 2)
  assert.equal(JSON.stringify(bodies[1]).includes('encrypted_content'), false)
})

function searchHistoryBody() {
  return {
    model: 'claude-opus-test',
    messages: [
      { role: 'user', content: 'find it' },
      {
        role: 'assistant',
        content: [
          { type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search', input: { query: 'release notes' } },
          {
            type: 'web_search_tool_result',
            tool_use_id: 'srvtoolu_1',
            content: [
              { type: 'web_search_result', title: 'Release', url: 'https://a.example', encrypted_content: 'old' },
            ],
          },
        ],
      },
      { role: 'user', content: 'summarize' },
    ],
  }
}

function rejectedSearch() {
  return {
    ok: false,
    status: 400,
    terminalState: 'rejected',
    body: { error: { message: 'Invalid `encrypted_content` in `search_result` block' } },
  }
}

test('confirmed search repair is reused for unchanged history on the next turn', async () => {
  const runner = new FailoverRunner({ scheduler: new Scheduler([candidate(1)]) })
  const history = searchHistoryBody()
  let executions = 0
  const execute = ({ body }) => {
    executions++
    if (JSON.stringify(body).includes('encrypted_content')) {
      return rejectedSearch()
    }
    return success('release summary')
  }
  const args = { model: history.model, stickyKey: 'search-conversation', callAttempt: execute }
  const first = await runner.run({ ...args, requestId: 'search-first', canonicalBody: history })
  assert.equal(first.status, 200)
  assert.equal(first.attemptCount, 2)
  const beforeSecond = executions
  const second = await runner.run({
    ...args,
    requestId: 'search-next',
    canonicalBody: {
      ...history,
      messages: [
        ...history.messages,
        { role: 'assistant', content: 'release summary' },
        { role: 'user', content: 'explain the changes' },
      ],
    },
  })
  assert.equal(second.status, 200)
  assert.equal(executions - beforeSecond, 1, 'known rejected history must not make another failing upstream call')
  assert.equal(second.attemptCount, 1)
  assert.equal(history.messages[1].content[1].content[0].encrypted_content, 'old')
})

for (const changed of ['session', 'account', 'vm', 'model', 'credential', 'history', 'tools', 'new search']) {
  test(`confirmed search repair does not rewrite a different ${changed}`, async () => {
    const scheduler = new Scheduler([{ ...candidate(1), vm: { claude: { _token_version: 1 } } }])
    const runner = new FailoverRunner({ scheduler })
    const history = searchHistoryBody()
    const args = { model: history.model, stickyKey: 'search-conversation', canonicalBody: history }
    const first = await runner.run({
      ...args,
      requestId: 'learn-search',
      callAttempt: ({ body }) => (JSON.stringify(body).includes('encrypted_content') ? rejectedSearch() : success()),
    })
    assert.equal(first.status, 200)
    assert.equal(first.attemptCount, 2)
    switch (changed) {
      case 'session':
        args.stickyKey = 'other-conversation'
        break
      case 'account':
        scheduler.candidates[0].accountId = 'other-account'
        break
      case 'vm':
        scheduler.candidates[0].vmId = 'other-vm'
        break
      case 'model':
        args.model = history.model = 'claude-sonnet-test'
        break
      case 'credential':
        scheduler.candidates[0].vm.claude._token_version = 2
        break
      case 'history':
        history.messages[1].content[1].content[0].encrypted_content = 'new-ciphertext'
        break
      case 'tools':
        history.tools = [{ name: 'extra', input_schema: { type: 'object' } }]
        break
      case 'new search':
        history.messages.push(
          { ...structuredClone(history.messages[1]), content: [{ type: 'search_result', encrypted_content: 'new' }] },
          { role: 'user', content: 'continue' },
        )
        break
    }
    const result = await runner.run({
      ...args,
      requestId: 'fresh-search-contract',
      callAttempt: ({ body }) => {
        assert.deepEqual(body, history, 'a new execution context or search history must get its original opaque data')
        return success('original history accepted')
      },
    })
    assert.equal(result.status, 200)
    assert.equal(result.attemptCount, 1)
  })
}

test('failed search repair is not learned for the next turn', async () => {
  const runner = new FailoverRunner({ scheduler: new Scheduler([candidate(1)]) })
  const history = searchHistoryBody()
  const args = { model: history.model, stickyKey: 'failed-search', canonicalBody: history }
  const rejected = await runner.run({ ...args, requestId: 'failed-repair', callAttempt: rejectedSearch })
  assert.equal(rejected.status, 400)
  assert.equal(rejected.attemptCount, 2)
  const accepted = await runner.run({
    ...args,
    requestId: 'next-after-failed-repair',
    callAttempt: ({ body }) => {
      assert.deepEqual(body, history)
      return success('original accepted')
    },
  })
  assert.equal(accepted.status, 200)
  assert.equal(accepted.attemptCount, 1)
})

test('a confirmed search repair does not hide a later rejection or retry the same transformed body', async () => {
  const runner = new FailoverRunner({ scheduler: new Scheduler([candidate(1)]) })
  const history = searchHistoryBody()
  const args = { model: history.model, stickyKey: 'changed-upstream', canonicalBody: history }
  const learned = await runner.run({
    ...args,
    requestId: 'learned-search',
    callAttempt: ({ body }) => (JSON.stringify(body).includes('encrypted_content') ? rejectedSearch() : success()),
  })
  assert.equal(learned.attemptCount, 2)
  const rejected = await runner.run({ ...args, requestId: 'search-rejected-again', callAttempt: rejectedSearch })
  assert.equal(rejected.status, 400)
  assert.equal(rejected.attemptCount, 1)
  const next = await runner.run({
    ...args,
    requestId: 'after-stale-search-repair',
    callAttempt: ({ body }) => {
      assert.deepEqual(body, history, 'a failed learned repair must be discarded')
      return success('original accepted')
    },
  })
  assert.equal(next.status, 200)
})

test('signature 400 is not repaired when signature_repair is off', async () => {
  const scheduler = new Scheduler([{ ...candidate(1), vm: { family: 'codex', platform: 'openai' } }])
  const runner = new FailoverRunner({ scheduler })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-sig-off',
    canonicalBody: {
      model: 'claude-opus-test',
      thinking: { type: 'enabled' },
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'x' },
            { type: 'text', text: 'keep' },
          ],
        },
      ],
    },
    model: 'claude-opus-test',
    callAttempt: () => {
      calls++
      return {
        ok: false,
        status: 400,
        terminalState: 'rejected',
        body: { error: { message: 'thinking.signature: Field required' } },
      }
    },
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 400)
  assert.equal(calls, 1)
})

test('cli-hop signature 400 is not repaired when signature_repair is off', async () => {
  const scheduler = new Scheduler([
    {
      ...candidate(1),
      vm: { inference_engine: 'rust' },
    },
  ])
  const runner = new FailoverRunner({ scheduler })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-cli-hop-sig',
    canonicalBody: {
      model: 'claude-opus-test',
      thinking: { type: 'enabled' },
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'x' },
            { type: 'text', text: 'keep' },
          ],
        },
      ],
    },
    model: 'claude-opus-test',
    callAttempt: () => {
      calls++
      return {
        ok: false,
        status: 400,
        terminalState: 'rejected',
        body: { error: { message: 'Invalid `signature` in `thinking` block' } },
      }
    },
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 400)
  assert.equal(calls, 1)
})

test('thinking-only hop moves to the next slot and returns the later text', async () => {
  const scheduler = new Scheduler([candidate(1)])
  let n = 0
  const select = scheduler.selectAndReserve.bind(scheduler)
  scheduler.selectAndReserve = async (args) => {
    const selected = await select(args)
    if (selected?.ok) selected.slotIndex = n++
    return selected
  }
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
  })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-thinking-only',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: () => {
      calls += 1
      if (calls === 1) {
        return {
          ok: true,
          status: 200,
          committed: false,
          terminalState: 'verified',
          body: {
            type: 'message',
            role: 'assistant',
            content: [{ type: 'thinking', thinking: 'draft', signature: 'sig' }],
            stop_reason: null,
          },
        }
      }
      return success('full answer')
    },
  })
  assert.equal(calls, 2)
  assert.equal(result.ok, true)
  assert.equal(result.finalState, 'verified')
  assert.equal(result.body.content[0].text, 'full answer')
  assert.equal(result.body.stop_reason, 'end_turn')
})

test('a replayable incomplete hop tries a free VM before repeating the same one', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const parked = []
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
    rateLimitService: {
      handleUpstreamError: () => null,
      tempUnschedule: (item) => parked.push(item),
    },
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-incomplete-affinity',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'session-affinity',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      if (selected.vmId === 'vm-02') return success('recovered')
      return {
        ok: false,
        status: 200,
        committed: false,
        terminalState: 'incomplete',
        body: { type: 'message', role: 'assistant', content: [], stop_reason: null },
      }
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.vmId, 'vm-02')
  assert.equal(result.attemptCount, 2)
  assert.deepEqual(seen, ['vm-01', 'vm-02'])
  assert.deepEqual(parked, [])
})

test('pinned incomplete hop still stops on the pinned VM', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler, config: { same_account_retry_delay_ms: 0 } })
  const result = await runner.run({
    requestId: 'req-incomplete-pin',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    pinVmId: 'vm-01',
    callAttempt: () => ({
      ok: false,
      status: 200,
      committed: false,
      terminalState: 'incomplete',
      body: { type: 'message', role: 'assistant', content: [], stop_reason: null },
    }),
  })
  assert.equal(result.status, 502)
  assert.equal(result.body.error.code, 'incomplete_response')
  assert.equal(result.vmId, 'vm-01')
})

test('aborted signal stops before another account is tried', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler, config: { same_account_retry_delay_ms: 0 } })
  const seen = []
  const signal = AbortSignal.abort()
  const result = await runner.run({
    requestId: 'req-cancel',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    signal,
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      return success('should not run')
    },
  })
  assert.equal(result.body.error.code, 'client_cancelled')
  assert.equal(result.status, 499)
  assert.deepEqual(seen, [])
  assert.equal(scheduler.cooldowns.length, 0)
})

for (const { name, stream, toolUse } of [
  { name: 'message_stop', stream: true },
  { name: 'tool_use message_stop', stream: true, toolUse: true },
  { name: 'non-stream assistant message', stream: false },
]) {
  test(`late client abort preserves completed ${name} and settles once`, async () => {
    const scheduler = new Scheduler([candidate(1)])
    const attempts = new Attempts()
    const runtime = makeMockFailoverRuntime({ scheduler })
    const releases = []
    const commits = []
    const settlements = []
    const completions = []
    const releaseLease = runtime.releaseLease.bind(runtime)
    runtime.releaseLease = async (leaseId, payload) => {
      releases.push({ leaseId, ...payload })
      await releaseLease(leaseId, payload)
    }
    runtime.commitLease = async (leaseId) => commits.push(leaseId)
    const complete = attempts.complete.bind(attempts)
    attempts.complete = (...args) => {
      completions.push(args)
      complete(...args)
    }
    const controller = new AbortController()
    const upstream = success()
    if (stream) upstream.sawMessageStop = true
    if (toolUse) {
      upstream.body.stop_reason = 'tool_use'
      upstream.body.content = [{ type: 'tool_use', id: 'tool_1', name: 'Read', input: { path: 'example.txt' } }]
    }
    const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts, schedulerRuntime: runtime })
    const result = await runner.run({
      requestId: `late-abort-${name}`,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      stream,
      signal: controller.signal,
      onAttempt: ({ result }) => settlements.push(result.body.usage),
      callAttempt: ({ onCommit }) => {
        onCommit()
        controller.abort()
        return upstream
      },
    })
    assert.equal(result.status, 200)
    assert.equal(result.ok, true)
    assert.equal(result.finalState, 'verified')
    assert.deepEqual(result.body, upstream.body)
    assert.equal(result.attemptCount, 1)
    assert.equal(attempts.items.length, 1)
    assert.equal(attempts.items[0].terminalState, 'verified')
    assert.deepEqual(attempts.items[0].usage, upstream.body.usage)
    assert.equal(completions.length, 1)
    assert.deepEqual(settlements, [upstream.body.usage])
    assert.deepEqual(commits, ['mock-lease-1'])
    assert.deepEqual(releases, [{ leaseId: 'mock-lease-1', outcome: 'ok', http_status: 200, tokens_used: 2 }])
    assert.equal(scheduler.successes.length, 1)
    assert.equal(scheduler.selectCalls, 1)
  })
}

for (const { name, upstream } of [
  {
    name: 'unfinished assistant message',
    upstream: {
      ...success(),
      terminalState: 'incomplete',
      body: { ...success().body, stop_reason: null },
    },
  },
  { name: 'explicit clientCancelled', upstream: { ...success(), sawMessageStop: true, clientCancelled: true } },
  {
    name: 'explicit cancelled terminalState',
    upstream: { ...success(), sawMessageStop: true, terminalState: 'cancelled' },
  },
  {
    name: 'upstream rejection returned after abort',
    upstream: {
      ok: false,
      status: 400,
      terminalState: 'rejected',
      body: { type: 'error', error: { type: 'invalid_request_error', message: 'Invalid request' } },
    },
  },
  { name: 'failed result with message_stop', upstream: { ...success(), ok: false, sawMessageStop: true } },
]) {
  test(`late client abort still cancels ${name}`, async () => {
    const scheduler = new Scheduler([candidate(1)])
    const attempts = new Attempts()
    const runtime = makeMockFailoverRuntime({ scheduler })
    const releases = []
    const releaseLease = runtime.releaseLease.bind(runtime)
    runtime.releaseLease = async (leaseId, payload) => {
      releases.push(payload)
      await releaseLease(leaseId, payload)
    }
    let settlements = 0
    const controller = new AbortController()
    const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts, schedulerRuntime: runtime })
    const result = await runner.run({
      requestId: `late-abort-${name}`,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      stream: true,
      signal: controller.signal,
      onAttempt: () => settlements++,
      callAttempt: ({ onCommit }) => {
        onCommit()
        controller.abort()
        return upstream
      },
    })
    assert.equal(result.status, 499)
    assert.equal(result.finalState, 'cancelled')
    assert.equal(result.body.error.code, 'client_cancelled')
    assert.equal(attempts.items.length, 1)
    assert.equal(attempts.items[0].terminalState, 'cancelled')
    assert.deepEqual(releases, [{ outcome: 'aborted' }])
    assert.equal(settlements, 0)
    assert.equal(scheduler.selectCalls, 1)
  })
}

test('late client abort after observing an upstream rejection preserves that error', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const attempts = new Attempts()
  const controller = new AbortController()
  const upstream = {
    ok: false,
    status: 400,
    terminalState: 'rejected',
    body: { type: 'error', error: { type: 'invalid_request_error', message: 'Invalid request' } },
  }
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts })
  const result = await runner.run({
    requestId: 'late-abort-observed-rejection',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    stream: true,
    signal: controller.signal,
    callAttempt: () => upstream,
    onAttempt: () => controller.abort(),
  })
  assert.equal(result.status, 400)
  assert.equal(result.finalState, 'rejected')
  assert.deepEqual(result.body, upstream.body)
  assert.equal(attempts.items.length, 1)
  assert.equal(attempts.items[0].terminalState, 'rejected')
})

test('streamed plan limit writes the hard block and rotates to another account', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const blocks = []
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
    rateLimitService: {
      handleUpstreamError: ({ accountId, policy }) => {
        if (policy.reason !== 'account_quota_exhausted') return null
        blocks.push({ accountId, reason: policy.reason })
        return { kind: 'rate_limited', until: 9_999_999_999_999 }
      },
      tempUnschedule: () => {},
    },
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-plan-limit',
    canonicalBody: { model: 'claude-haiku-test' },
    model: 'claude-haiku-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      if (selected.accountId === 'account-2') return success('other account')
      return {
        ok: false,
        status: 429,
        committed: false,
        terminalState: 'rejected',
        body: { type: 'error', error: { type: 'api_error', message: "You've hit your limit · resets 11am (UTC)" } },
      }
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(seen, ['account-1', 'account-2'])
  assert.deepEqual(blocks, [{ accountId: 'account-1', reason: 'account_quota_exhausted' }])
  const cooled = scheduler.cooldowns.find((item) => item.candidate.accountId === 'account-1')
  assert.equal(cooled.update.until, 9_999_999_999_999)
})

test('fast 502 retries the same account once without cooldown', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-502-same',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      return badGateway()
    },
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 502)
  assert.equal(result.body.error.code, 'upstream_transport_error')
  assert.equal(result.via, 'rust-scheduler')
  assert.notEqual(result.body.error.code, 'server_overloaded')
  assert.deepEqual(seen, ['account-1', 'account-1'])
  assert.equal(scheduler.cooldowns.length, 0)
})

test('a retryable 502 moves to a free account before retrying the same one', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-502-rotate',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      if (selected.accountId === 'account-1') return badGateway()
      return success('recovered')
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(seen, ['account-1', 'account-2'])
  assert.equal(scheduler.cooldowns.length, 0)
})

test('slow 502 does not stack another same-account hop', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({
    scheduler,
    config: {
      same_account_retry_delay_ms: 0,
      same_account_retry_max_hop_ms: 0,
    },
  })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-502-slow',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => {
      calls++
      return badGateway()
    },
  })
  assert.equal(result.status, 502)
  assert.equal(calls, 1)
  assert.equal(scheduler.cooldowns.length, 0)
  assert.equal(result.body.error.code, 'upstream_transport_error')
})

test('pin 401 without refresh does not forever-park the slot', async () => {
  const scheduler = new Scheduler([{ ...candidate(1), hasRefresh: false }])
  const failures = []
  const runner = new FailoverRunner({
    scheduler,
    onCredentialFailure: (payload) => failures.push(payload),
  })
  const result = await runner.run({
    requestId: 'req-pin-401',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    pinVmId: 'vm-01',
    callAttempt: () => ({
      ok: false,
      status: 401,
      terminalState: 'rejected',
      body: { error: { message: 'invalid or expired credentials' } },
    }),
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 401)
  assert.equal(scheduler.cooldowns.length, 0)
  assert.equal(failures.length, 0)
})

test('seatless side-call credential death never releases the main session binding', async () => {
  const scheduler = new Scheduler([{ ...candidate(1), hasRefresh: false }, candidate(2)])
  const runner = new FailoverRunner({ scheduler, stickyRouter: {} })
  const result = await runner.run({
    requestId: 'req-sidecall-cred',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    skipSessionSeat: true,
    stickyKey: 'sess:main-session',
    stickyKeys: ['sess:main-session'],
    // Production shape: handle-protocol nulls familyKey for side-call hops
    // (they may spill onto a node the conversation never pinned), so a
    // credential death there must take the account-sessions branch and never
    // touch the main conversation's sticky binding (#2541).
    familyKey: null,
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'OAuth access token has been revoked' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  // The spilled side-call's failure disables the account it landed on but
  // must not evict the main conversation's live sticky binding (#2541).
  assert.equal(scheduler.cooldowns[0].update.reason, 'oauth_no_refresh')
  assert.equal(scheduler.releasedStickies.length, 0)
  assert.ok(scheduler.releasedAccounts.length >= 1)
})

test('a seatless hop with familyKey still cannot leak the conversation keys (bindKeys guard)', async () => {
  const scheduler = new Scheduler([{ ...candidate(1), hasRefresh: false }, candidate(2)])
  const runner = new FailoverRunner({ scheduler, stickyRouter: {} })
  const result = await runner.run({
    requestId: 'req-sidecall-keys',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    skipSessionSeat: true,
    stickyKey: 'sess:main-session',
    stickyKeys: ['sess:main-session'],
    // Defense in depth: even if a future change reintroduces familyKey for
    // seatless hops, bindKeys must stay empty so forgetCredential's
    // releaseSticky branch receives no conversation keys (#2541).
    familyKey: 'family2:main-session',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'invalid or expired credentials' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(scheduler.cooldowns[0].update.reason, 'oauth_no_refresh')
  // forgetCredential took the releaseSticky branch (familyKey present) but with
  // an EMPTY key list: the conversation binding survives.
  assert.equal(scheduler.releasedStickies.length, 1)
  assert.deepEqual(scheduler.releasedStickies[0].sessionKeys, [])
})

test('401 without refresh disables that slot then hops', async () => {
  const scheduler = new Scheduler([{ ...candidate(1), hasRefresh: false }, candidate(2)])
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: {},
  })
  const result = await runner.run({
    requestId: 'req-401-no-rt',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'invalid or expired credentials' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.equal(scheduler.cooldowns[0].update.reason, 'oauth_no_refresh')
  assert.equal(scheduler.cooldowns[0].update.status, 'disabled')
  assert.ok(scheduler.releasedAccounts.length >= 1)
  assert.equal(scheduler.releasedAccounts[0].accountId, 'account-1')
})

test('second 401 on the same generation disables the slot then hops', async () => {
  const first = {
    ...candidate(1),
    vm: { claude: { has_refresh: true, oauth_401_generation: 4, expires_at: 99 } },
    workerStatus: { credential: { has_refresh: true, generation: 4 } },
  }
  const scheduler = new Scheduler([first, candidate(2)])
  const failures = []
  const runner = new FailoverRunner({
    scheduler,
    onCredentialFailure: (payload) => failures.push(payload),
  })
  const result = await runner.run({
    requestId: 'req-401-escalate',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'OAuth access token has been revoked' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.equal(scheduler.cooldowns[0].update.reason, 'oauth_revoked')
  assert.equal(scheduler.cooldowns[0].update.status, 'disabled')
  assert.equal(failures[0].policy.reason, 'oauth_revoked')
})

test('401 unbinds the dead account then continues on the next slot', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: {},
  })
  const result = await runner.run({
    requestId: 'req-401',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'conversation-dead',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'invalid or expired credentials' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.ok(scheduler.releasedAccounts.length >= 1)
  assert.equal(scheduler.releasedAccounts[0].accountId, 'account-1')
})

test('first 401 with refresh revokes the slot once then hops', async () => {
  const scheduler = new Scheduler([
    { ...candidate(1), vm: { claude: { has_refresh: true } }, workerStatus: { credential: { has_refresh: true } } },
    candidate(2),
  ])
  const failures = []
  const runner = new FailoverRunner({
    scheduler,
    onCredentialFailure: (payload) => failures.push(payload),
  })
  const seen = []
  const result = await runner.run({
    requestId: 'req-401-once',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 401,
          terminalState: 'rejected',
          body: { error: { message: 'OAuth access token has been revoked.' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(seen, ['account-1', 'account-2'])
  assert.equal(scheduler.cooldowns[0].update.reason, 'oauth_revoked')
  assert.equal(scheduler.cooldowns[0].update.status, 'disabled')
  assert.equal(failures[0].policy.reason, 'oauth_revoked')
})

test('applyAttempt failure releases its reservation and fails over', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const select = scheduler.selectAndReserve.bind(scheduler)
  let releases = 0
  scheduler.selectAndReserve = async (opts) => {
    const selected = await select(opts)
    if (!selected.ok) return selected
    return { ...selected, release: () => releases++ }
  }
  const attempts = new Attempts()
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts, config: { same_account_retry_delay_ms: 0 } })
  const prepared = []
  const result = await runner.run({
    requestId: 'req-prepare-failure',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    applyAttempt: (body, selected) => {
      prepared.push(selected.accountId)
      if (selected.accountId === 'account-1') throw new Error('persona preparation failed')
      return body
    },
    callAttempt: () => success(),
  })

  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(prepared, ['account-1', 'account-2'])
  assert.equal(releases, 2)
  assert.equal(attempts.items.length, 2)
  assert.ok(attempts.items.every((item) => item.state === 'completed'))
})

test('empty pool without a prior hop stays account_pool_exhausted', async () => {
  const scheduler = new Scheduler([])
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-empty',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 503)
  assert.equal(result.body.error.code, 'account_pool_exhausted')
  assert.equal(result.body.error.message, 'No eligible Claude accounts remain')
  assert.equal(result.body.error.explain, undefined)
  assert.equal(result.body.error.details, undefined)
  assert.equal(result.explain.reason, 'no_eligible_accounts')
  assert.equal(result.explain.wait_ms, 0)
  assert.equal(result.explain.sticky_cleared, false)
})

test('fable without an eligible Max account returns a dedicated HTTP 429', async () => {
  const scheduler = {
    async selectAndReserve() {
      return { ok: false, reason: 'fable_requires_max', waitMs: 0, eligible: 0, available: 0 }
    },
    markCooldown() {},
    markSuccess() {},
  }
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-fable-no-max',
    canonicalBody: { model: 'claude-fable-5' },
    model: 'claude-fable-5',
    callAttempt: () => success(),
  })
  assert.equal(result.status, 429)
  assert.equal(result.body.error.type, 'rate_limit_error')
  assert.equal(result.body.error.code, 'fable_requires_max')
  assert.match(result.body.error.message, /Max account/i)
})

test('pool exhaustion details include the scheduler snapshot', async () => {
  const scheduler = {
    async selectAndReserve() {
      return {
        ok: false,
        reason: 'all_accounts_busy',
        waitMs: 12,
        soonest_available_ms: 10_064_000,
        wait_reasons: ['account_cooldown'],
        eligible: 2,
        available: 0,
        sticky_cleared: true,
      }
    },
    markCooldown() {},
    markSuccess() {},
  }
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-busy-snap',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(result.status, 529)
  assert.equal(result.body.error.type, 'overloaded_error')
  assert.equal(result.body.error.code, 'pool_overloaded')
  assert.equal(result.body.error.message, '号池负载过高，稍后再试')
  assert.equal(result.retryAfterSec, 10_064)
  assert.equal(result.attemptCount, 0)
  assert.equal(result.body.error.explain, undefined)
  assert.equal(result.body.error.details, undefined)
  assert.equal(result.explain.reason, 'all_accounts_busy')
  assert.equal(result.explain.soonest_available_ms, 10_064_000)
  assert.equal(result.explain.sticky_cleared, true)
  assert.equal(result.explain.eligible, 2)
  assert.deepEqual(result.explain.wait_reasons, ['account_cooldown'])
})

test('a seat queue timeout is a 529 overloaded_error with the planner retry-after', async () => {
  const scheduler = {
    async selectAndReserve() {
      return { ok: false, reason: 'pool_queue_timeout', waitMs: 3000, retry_after_ms: 2_500, eligible: 2 }
    },
    markCooldown() {},
    markSuccess() {},
  }
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-queue-timeout',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(result.status, 529)
  assert.equal(result.body.error.type, 'overloaded_error')
  assert.equal(result.body.error.code, 'pool_overloaded')
  assert.equal(result.body.error.explain, undefined)
  assert.equal(result.body.error.details, undefined)
  assert.equal(result.explain.reason, 'pool_queue_timeout')
  assert.equal(result.retryAfterSec, 3)
})

test('every account in an upstream cooldown: 529 cooldown is capacity, 429 cooldown is a 429', async () => {
  const cases = [
    ['pool_overload_cooldown', 529, 'overloaded_error', 'pool_overloaded'],
    ['pool_rate_limited', 429, 'rate_limit_error', 'pool_rate_limited'],
  ]
  for (const [reason, status, type, code] of cases) {
    const scheduler = {
      async selectAndReserve() {
        return { ok: false, reason, retry_after_ms: 41_200, eligible: 0 }
      },
      markCooldown() {},
      markSuccess() {},
    }
    const result = await new FailoverRunner({ scheduler }).run({
      requestId: `req-${reason}`,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      callAttempt: () => success(),
    })
    assert.equal(result.status, status, reason)
    assert.equal(result.body.error.type, type, reason)
    assert.equal(result.body.error.code, code, reason)
    assert.equal(result.retryAfterSec, 42, reason)
  }
})

test('a full pool queue answers 529 immediately with retry-after >= 1s', async () => {
  const scheduler = {
    async selectAndReserve() {
      throw Object.assign(new Error('Claude pool queue is full'), { code: 'pool_wait_queue_full', retryAfterMs: null })
    },
    markCooldown() {},
    markSuccess() {},
  }
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-queue-full',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(result.status, 529)
  assert.equal(result.body.error.type, 'overloaded_error')
  assert.equal(result.body.error.explain, undefined)
  assert.equal(result.body.error.details, undefined)
  assert.equal(result.explain.reason, 'pool_wait_queue_full')
  assert.equal(result.retryAfterSec, 1)
})

test('one VM gets at most three executions for a request, hidden retries included', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const seen = []
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
  })
  const result = await runner.run({
    requestId: 'req-incomplete-cap',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      return {
        ok: false,
        status: 200,
        committed: false,
        terminalState: 'incomplete',
        rust_transport_retried: seen.length === 1,
        body: {
          type: 'message',
          role: 'assistant',
          content: [{ type: 'thinking', thinking: 'draft', signature: 'sig' }],
          stop_reason: null,
        },
      }
    },
  })
  assert.equal(result.status, 502)
  assert.equal(result.body.error.code, 'incomplete_response')
  assert.equal(result.vmId, 'vm-01')
  assert.equal(result.attemptCount, 2)
  assert.deepEqual(seen, ['vm-01', 'vm-01'])
})

test('a hop that failed with a kernel-named cause ends with that cause, not incomplete_response', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const seen = []
  const runner = new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0 },
  })
  const result = await runner.run({
    requestId: 'req-network',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      return {
        ok: false,
        status: 502,
        committed: false,
        terminalState: 'incomplete',
        body: {
          type: 'error',
          error: { type: 'api_error', code: 'upstream_network_error', message: 'fetch failed: ECONNRESET' },
        },
      }
    },
  })
  assert.equal(result.status, 502)
  assert.equal(result.body.error.code, 'upstream_network_error')
  assert.ok(seen.includes('vm-02'), 'a network failure moves on to another VM')
  assert.deepEqual(scheduler.cooldowns, [], 'no account is penalised for it')
})

test('the default account cap stops before the fifth VM even when later VMs are healthy', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3), candidate(4), candidate(5)])
  const seen = []
  const result = await new FailoverRunner({
    scheduler,
    config: { same_account_retry_delay_ms: 0, max_total_attempts: 4, max_account_switches: 3 },
  }).run({
    requestId: 'req-fifth',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      if (selected.vmId === 'vm-05') return success('fifth')
      return {
        ok: false,
        status: 529,
        terminalState: 'rejected',
        body: { type: 'error', error: { type: 'overloaded_error', message: 'Overloaded' } },
      }
    },
  })
  assert.equal(result.status, 529)
  assert.equal(result.vmId, 'vm-04')
  assert.equal(result.account_cap, 4)
  assert.deepEqual(seen, ['vm-01', 'vm-02', 'vm-03', 'vm-04'])
})

test('Web account caps reload live and legacy unlimited values cannot bypass the sixteen-account ceiling', async () => {
  for (const cap of [1, 2, 3, 4, 0, 'invalid']) {
    const scheduler = new Scheduler(Array.from({ length: 6 }, (_, i) => candidate(i + 1)))
    const runner = new FailoverRunner({ scheduler, config: { max_accounts_per_request: 1 } })
    runner.reloadConfig({ max_accounts_per_request: cap, same_account_retry_delay_ms: 0 })
    const seen = []
    const result = await runner.run({
      model: 'claude-sonnet-test',
      callAttempt: ({ candidate: selected }) => {
        seen.push(selected.accountId)
        return { ok: false, status: 529, body: { error: { message: 'Overloaded' } } }
      },
    })
    const expected = Number.isInteger(cap) && cap >= 1 && cap <= 4 ? cap : 4
    assert.equal(seen.length, expected, String(cap))
    assert.equal(result.account_cap, expected)
    assert.equal(scheduler.selectCalls, expected, 'do not acquire an extra account just to reject it')
  }

  for (const cap of [6, 16, 50]) {
    const scheduler = new Scheduler(Array.from({ length: 18 }, (_, i) => candidate(i + 1)))
    const runner = new FailoverRunner({ scheduler, config: { max_accounts_per_request: 1 } })
    runner.reloadConfig({
      max_accounts_per_request: cap,
      max_account_switches: 15,
      max_total_attempts: 20,
      same_account_retry_delay_ms: 0,
    })
    const seen = []
    const result = await runner.run({
      model: 'claude-sonnet-test',
      callAttempt: ({ candidate: selected }) => {
        seen.push(selected.accountId)
        return { ok: false, status: 529, body: { error: { message: 'Overloaded' } } }
      },
    })
    const expected = Math.min(cap, 16)
    assert.equal(seen.length, expected, String(cap))
    assert.equal(result.account_cap, expected)
    assert.equal(scheduler.selectCalls, expected, 'do not exceed the 16-account ceiling')
  }
})

test('a lower switch budget stops even when an untried account is healthy', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
  const seen = []
  const result = await new FailoverRunner({ scheduler, config: { max_account_switches: 1 } }).run({
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.vmId)
      if (selected.vmId === 'vm-03') return success()
      return { ok: false, status: 529, body: { error: { message: 'Overloaded' } } }
    },
  })
  assert.equal(result.status, 529)
  assert.deepEqual(seen, ['vm-01', 'vm-02'])
})

test('reaching the account cap still permits a bounded retry on the current account', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const seen = []
  const result = await new FailoverRunner({
    scheduler,
    config: { max_accounts_per_request: 1, same_account_retry_delay_ms: 0 },
  }).run({
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      if (seen.length > 1) return success()
      return { ok: false, status: 200, terminalState: 'incomplete', body: { type: 'message', content: [] } }
    },
  })
  assert.equal(result.ok, true)
  assert.deepEqual(seen, ['account-1', 'account-1'])
  assert.equal(scheduler.selectCalls, 1)
})

test('upstream refusal_guard 400 never repairs, switches or penalizes an account', async () => {
  for (const error of [
    { code: 'refusal_guard' },
    { type: 'refusal_guard' },
    { code: 'invalid_request_error', type: 'refusal_guard' },
    { code: 'invalid_request_error', upstream_code: 'refusal_guard' },
  ]) {
    const scheduler = new Scheduler([candidate(1), candidate(2)])
    const runner = new FailoverRunner({ scheduler, config: { signature_repair: true } })
    let calls = 0
    const rejected = {
      ok: false,
      status: 400,
      terminalState: 'rejected',
      body: { error: { ...error, message: 'refused: thinking signature invalid; organization has been disabled' } },
    }
    const result = await runner.run({
      model: 'claude-sonnet-test',
      canonicalBody: { messages: [{ role: 'user', content: 'test' }] },
      callAttempt: () => {
        calls++
        return rejected
      },
    })
    assert.equal(calls, 1)
    assert.equal(scheduler.selectCalls, 1)
    assert.equal(result.status, 400)
    assert.equal(result.policy.action, 'stop')
    assert.equal(result.policy.reason, 'content_policy_refusal')
    assert.deepEqual(scheduler.cooldowns, [])
    assert.deepEqual(scheduler.releasedAccounts, [])
  }
})

test('upstream HTTP 400 with plan-limit wording stops immediately without switching or cooling', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
  const runner = new FailoverRunner({ scheduler })
  let calls = 0
  const result = await runner.run({
    model: 'claude-sonnet-test',
    canonicalBody: { messages: [{ role: 'user', content: 'test' }] },
    callAttempt: () => {
      calls++
      return {
        ok: false,
        status: 400,
        terminalState: 'rejected',
        body: { error: { type: 'invalid_request_error', message: "You've hit your limit · resets 11am" } },
      }
    },
  })
  assert.equal(calls, 1)
  assert.equal(scheduler.selectCalls, 1)
  assert.equal(result.status, 400)
  assert.deepEqual(scheduler.cooldowns, [])
})

test('failover config has no session_queue_timeout_ms default; the scheduler pool column owns it', () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler })
  assert.equal(Object.hasOwn(runner.config, 'session_queue_timeout_ms'), false)
  // A stored routing.json that still carries the key reloads without error.
  runner.reloadConfig({ session_queue_timeout_ms: 900_000, total_retry_deadline_ms: 50 })
  assert.equal(runner.config.total_retry_deadline_ms, 50)
})

test('batch member requests sharing a sticky key run concurrently, not serialized', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler })
  const memberKey = 'p:anthropic:bg:key_1:s:abc#0'
  let release
  let entered
  const holderEntered = new Promise((resolve) => {
    entered = resolve
  })
  const holder = runner.run({
    requestId: 'req-bg-1',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: memberKey,
    batchMember: true,
    callAttempt: () => {
      entered()
      return new Promise((resolve) => {
        release = () => resolve(success())
      })
    },
  })
  await holderEntered
  const second = await runner.run({
    requestId: 'req-bg-2',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: memberKey,
    batchMember: true,
    callAttempt: () => success(),
  })
  assert.equal(second.ok, true)
  release()
  assert.equal((await holder).ok, true)
  assert.equal(scheduler.selectCalls, 2)
})

test('a caller session id that looks like a batch member key is still serialized', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { session_queue_timeout_ms: 40 } })
  const forgedKey = 'p:anthropic:k1:bg:s:ab#0'
  let release
  let entered
  const holderEntered = new Promise((resolve) => {
    entered = resolve
  })
  const holder = runner.run({
    requestId: 'req-forged-1',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: forgedKey,
    callAttempt: () => {
      entered()
      return new Promise((resolve) => {
        release = () => resolve(success())
      })
    },
  })
  await holderEntered
  let waiterCalls = 0
  const second = await runner.run({
    requestId: 'req-forged-2',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: forgedKey,
    callAttempt: () => {
      waiterCalls += 1
      return success()
    },
  })
  assert.equal(second.ok, false)
  assert.equal(waiterCalls, 0)
  release()
  assert.equal((await holder).ok, true)
})

test('a same-session waiter times out without starting or overlapping the holder', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { session_queue_timeout_ms: 40 } })
  let release
  let entered
  const holderEntered = new Promise((resolve) => {
    entered = resolve
  })
  let holderCalls = 0
  let waiterCalls = 0
  let followerCalls = 0
  const holder = runner.run({
    requestId: 'req-hold',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'shared-session',
    callAttempt: () => {
      holderCalls += 1
      entered()
      return new Promise((resolve) => {
        release = () => resolve(success())
      })
    },
  })
  await holderEntered
  const waiter = await runner.run({
    requestId: 'req-wait',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'shared-session',
    callAttempt: () => {
      waiterCalls += 1
      return success()
    },
  })
  assert.equal(waiter.ok, false)
  assert.equal(waiter.status, 529)
  assert.equal(waiter.body.error.type, 'overloaded_error')
  assert.equal(waiter.body.error.code, 'pool_overloaded')
  assert.equal(waiter.body.error.explain, undefined)
  assert.equal(waiter.body.error.details, undefined)
  assert.equal(waiter.explain.reason, 'session_queue_timeout')
  assert.equal(waiterCalls, 0)
  assert.equal(holderCalls, 1)
  let followerEntered = false
  const follower = runner.run({
    requestId: 'req-follow',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'shared-session',
    callAttempt: () => {
      followerEntered = true
      followerCalls += 1
      return success()
    },
  })
  await new Promise((resolve) => setTimeout(resolve, 30))
  assert.equal(followerEntered, false)
  release()
  const held = await holder
  const followed = await follower
  assert.equal(held.ok, true)
  assert.equal(followed.ok, true)
  assert.equal(followerCalls, 1)
  assert.equal(waiterCalls, 0)
  assert.equal(scheduler.selectCalls, 2)
})

test('session queue wait still aborts with the caller', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { session_queue_timeout_ms: 5_000 } })
  let release
  let entered
  const holderEntered = new Promise((resolve) => {
    entered = resolve
  })
  const holder = runner.run({
    requestId: 'req-hold-abort',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'abort-session',
    callAttempt: () => {
      entered()
      return new Promise((resolve) => {
        release = () => resolve(success())
      })
    },
  })
  await holderEntered
  const controller = new AbortController()
  const pending = runner.run({
    requestId: 'req-abort-wait',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    stickyKey: 'abort-session',
    signal: controller.signal,
    callAttempt: () => success(),
  })
  controller.abort()
  const aborted = await pending
  assert.equal(aborted.terminalState, 'cancelled')
  assert.equal(aborted.status, 499)
  release()
  assert.equal((await holder).ok, true)
})

test('same sticky session requests execute serially', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler })
  let active = 0
  let peak = 0
  const callAttempt = async () => {
    active += 1
    peak = Math.max(peak, active)
    await new Promise((resolve) => setTimeout(resolve, 20))
    active -= 1
    return success()
  }
  const request = (requestId) =>
    runner.run({
      requestId,
      canonicalBody: { model: 'claude-opus-test' },
      model: 'claude-opus-test',
      stickyKey: 'shared-session',
      callAttempt,
    })
  const [first, second] = await Promise.all([request('req-serial-1'), request('req-serial-2')])
  assert.equal(first.ok, true)
  assert.equal(second.ok, true)
  assert.equal(peak, 1)
})

test('different sticky sessions still execute concurrently', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler })
  let active = 0
  let peak = 0
  const callAttempt = async () => {
    active += 1
    peak = Math.max(peak, active)
    await new Promise((resolve) => setTimeout(resolve, 20))
    active -= 1
    return success()
  }
  await Promise.all(
    ['session-a', 'session-b'].map((stickyKey) =>
      runner.run({
        requestId: `req-${stickyKey}`,
        canonicalBody: { model: 'claude-opus-test' },
        model: 'claude-opus-test',
        stickyKey,
        callAttempt,
      }),
    ),
  )
  assert.equal(peak, 2)
})

test('fable 403 marks pro and failovers without credential cooldown', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const denied = []
  const accepted = []
  const runner = new FailoverRunner({
    scheduler,
    onFablePlanDenied: (event) => denied.push(event.selected.accountId),
    onFableSuccess: (event) => accepted.push(event.selected.accountId),
  })
  const result = await runner.run({
    requestId: 'req-fable-pro',
    canonicalBody: { model: 'claude-fable-5' },
    model: 'claude-fable-5',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 403,
          terminalState: 'rejected',
          body: { error: { type: 'permission_error', message: 'permission denied' } },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(denied, ['account-1'])
  assert.deepEqual(accepted, ['account-2'])
  assert.equal(scheduler.cooldowns.length, 0)
})

test('fable usage-credits 429 marks the account and failovers to the next one', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const denied = []
  const accepted = []
  const runner = new FailoverRunner({
    scheduler,
    onFablePlanDenied: (event) => denied.push([event.selected.accountId, event.policy.reason]),
    onFableSuccess: (event) => accepted.push(event.selected.accountId),
  })
  const result = await runner.run({
    requestId: 'req-fable-credits',
    canonicalBody: { model: 'claude-fable-5-2' },
    model: 'claude-fable-5-2',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 429,
          terminalState: 'rejected',
          body: {
            type: 'error',
            error: { type: 'rate_limit_error', message: 'Usage credits are required for this model.' },
          },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(denied, [['account-1', 'fable_credits_required']])
  assert.deepEqual(accepted, ['account-2'])
  assert.equal(scheduler.cooldowns.length, 0)
})

test('when every account needs Fable usage credits the caller gets that 429, not a generic 502', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler, onFablePlanDenied: () => {} })
  const result = await runner.run({
    requestId: 'req-fable-credits-all',
    canonicalBody: { model: 'claude-fable-5-2' },
    model: 'claude-fable-5-2',
    callAttempt: () => ({
      ok: false,
      status: 429,
      terminalState: 'incomplete',
      body: {
        type: 'error',
        error: { type: 'rate_limit_error', message: 'Usage credits are required for this model.' },
      },
    }),
  })
  assert.equal(result.ok, false)
  assert.equal(result.status, 429)
  assert.match(result.body.error.message, /Usage credits are required/)
})

function leasingScheduler(candidates, cap = 2) {
  const state = { inflight: 0, selects: [] }
  return {
    state,
    async selectAndReserve(opts) {
      state.selects.push(opts)
      const vmId = opts.pinVmId || opts.familyVmId || candidates[0].vmId
      const found = candidates.find((item) => item.vmId === vmId)
      if (!found || state.inflight >= cap) return { ok: false, reason: 'all_accounts_busy', eligible: 1 }
      state.inflight++
      let released = false
      return {
        ...found,
        ok: true,
        release() {
          if (released) return
          released = true
          state.inflight--
        },
      }
    },
    markCooldown() {},
    markSuccess() {},
  }
}

test('explicit VM pin is not redirected by a family locked elsewhere', async () => {
  const scheduler = leasingScheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: {
      resolve: (key) => (key === 'family2:root' ? { accountId: 'account-2', vmId: 'vm-02' } : null),
      bind: () => true,
    },
  })
  for (let i = 0; i < 3; i++) {
    const result = await runner.run({
      requestId: `req-pinned-${i}`,
      canonicalBody: { model: 'claude-haiku-test' },
      model: 'claude-haiku-test',
      pinVmId: 'vm-01',
      familyKey: 'family2:root',
      familyVmId: 'vm-02',
      callAttempt: () => success(),
    })
    assert.equal(result.ok, true)
    assert.equal(result.vmId, 'vm-01')
  }
  assert.equal(scheduler.state.selects.length, 3)
  assert.equal(scheduler.state.inflight, 0)
})

test('an all-rest pool 503 carries Retry-After for the next window open', async () => {
  const scheduler = {
    async selectAndReserve() {
      return { ok: false, reason: 'no_eligible_accounts', retry_after_ms: 90_500, eligible: 0, available: 0 }
    },
  }
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-all-rest',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: () => success(),
  })
  assert.equal(result.status, 503)
  assert.equal(result.body.error.code, 'account_pool_exhausted')
  assert.equal(result.retryAfterSec, 91)
})

test('org OAuth refusal pauses that slot and the family request hops to another', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const pauses = []
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: { resolve: () => null, bind: () => true, unbind: () => true },
    onSchedulePause: (value) => pauses.push(value),
  })
  const result = await runner.run({
    requestId: 'req-org-refusal',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    familyKey: 'family2:root',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 403,
          terminalState: 'rejected',
          body: {
            type: 'error',
            error: {
              type: 'permission_error',
              message: 'OAuth authentication is currently not allowed for this organization.',
            },
          },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  // A pause, not a timed or permanent runtime cooldown.
  assert.deepEqual(scheduler.cooldowns, [])
  assert.equal(scheduler.releasedAccounts[0].accountId, 'account-1')
  assert.equal(pauses.length, 1)
  assert.equal(pauses[0].selected.vmId, 'vm-01')
  assert.equal(pauses[0].policy.reason, 'organization_disabled')
  assert.equal(pauses[0].policy.detail.status, 403)
})

test('a slot that cannot refresh its credential hops and cools down', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const seen = []
  const runner = new FailoverRunner({ scheduler })
  const result = await runner.run({
    requestId: 'req-credential-ensure',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 400,
          credential_ensure_failed: true,
          terminalState: 'rejected',
          body: {
            type: 'error',
            error: { type: 'worker_error', code: 'refresh_failed', message: 'OAuth refresh failed' },
          },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(seen, ['account-1', 'account-2'])
  assert.equal(scheduler.cooldowns.length, 1)
  assert.equal(scheduler.cooldowns[0].update.reason, 'credential_refresh_failed')
  assert.equal(scheduler.cooldowns[0].update.status, 'cooldown')
})

test('credential_ensure_failed 400 reports auth_error (not client4xx) with 600s retry_after_sec to switchNode (#3123)', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const switches = []
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const rt = {
    ...baseRt,
    async switchNode(req, opts) {
      switches.push(req)
      return baseRt.switchNode(req, opts)
    },
  }
  const runner = new FailoverRunner({ scheduler, schedulerRuntime: rt })
  const result = await runner.run({
    requestId: 'req-credential-ensure-rust-report',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      if (selected.accountId === 'account-1') {
        return {
          ok: false,
          status: 400,
          credential_ensure_failed: true,
          terminalState: 'rejected',
          body: {
            type: 'error',
            error: { type: 'worker_error', code: 'refresh_failed', message: 'OAuth refresh failed' },
          },
        }
      }
      return success()
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.equal(switches.length, 1)
  assert.equal(switches[0].failure.http_status, 400)
  assert.equal(switches[0].failure.error_class, 'auth_error')
  assert.ok(
    switches[0].failure.retry_after_sec >= 595 && switches[0].failure.retry_after_sec <= 605,
    `expected ~600s retry_after_sec, got ${switches[0].failure.retry_after_sec}`,
  )
})

test('signature 400 on a hop that replayed foreign thinking is stripped and retried with the switch off', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler })
  const seen = []
  const result = await runner.run({
    requestId: 'req-foreign-sig',
    canonicalBody: {
      model: 'claude-opus-test',
      thinking: { type: 'adaptive' },
      messages: [
        { role: 'user', content: 'q' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: '', signature: 'other-pool-signature' },
            { type: 'text', text: 'keep' },
          ],
        },
        { role: 'user', content: 'next' },
      ],
    },
    model: 'claude-opus-test',
    applyAttempt: (body, _selected, extra) => {
      seen.push(extra.repairs)
      return { body, meta: { foreignThinking: true } }
    },
    callAttempt: ({ body }) => {
      if (seen.length === 1) {
        return {
          ok: false,
          status: 400,
          terminalState: 'error',
          body: { error: { message: 'messages.1.content.0: Invalid `signature` in `thinking` block' } },
        }
      }
      assert.deepEqual(body.messages[1].content, [{ type: 'text', text: 'keep' }])
      return success('stripped')
    },
  })
  assert.equal(result.ok, true)
  assert.equal(seen.length, 2)
  assert.deepEqual(seen[1], [{ action: 'repair-and-retry', reason: 'signature_repairable' }])
})

test('signature 400 without foreign thinking still surfaces with the switch off', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler })
  let calls = 0
  const result = await runner.run({
    requestId: 'req-own-sig',
    canonicalBody: { model: 'claude-opus-test', messages: [{ role: 'user', content: 'q' }] },
    model: 'claude-opus-test',
    applyAttempt: (body) => ({ body, meta: { foreignThinking: false } }),
    callAttempt: () => {
      calls++
      return {
        ok: false,
        status: 400,
        terminalState: 'error',
        body: { error: { message: 'Invalid `signature` in `thinking` block' } },
      }
    },
  })
  assert.equal(result.status, 400)
  assert.equal(calls, 1)
})

// 2026-11-17 prod: three accounts each answered 429 (native stream path tags any
// failed hop 'incomplete'), and the caller got 502 incomplete_response.
test('a Fable 429 with only Retry-After probes usage without cooling ordinary Opus', async () => {
  const scheduler = new Scheduler([candidate(1)])
  const probes = []
  const runner = new FailoverRunner({
    scheduler,
    rateLimitService: {
      handleUpstreamError({ accountId, policy }) {
        probes.push({ accountId, policy })
        return null
      },
    },
  })
  const failed = await runner.run({
    requestId: 'fable-unknown-quota',
    canonicalBody: { model: 'claude-fable-5-2' },
    model: 'claude-fable-5-2',
    callAttempt: () => ({
      ok: false,
      status: 429,
      terminalState: 'incomplete',
      providerResult: { response_headers: { 'retry-after': '109005' } },
      body: { error: { type: 'rate_limit_error', message: "This request would exceed your account's rate limit." } },
    }),
  })
  assert.equal(failed.status, 429)
  assert.equal(failed.headers['retry-after'], '109005')
  assert.equal(probes.length, 1)
  assert.equal(probes[0].policy.reason, 'rate_limited_unknown')
  assert.ok(
    probes[0].policy.cooldownUntil > Date.now() &&
      probes[0].policy.cooldownUntil <= Date.now() + BARE_429_COOLDOWN_MS + 1000,
    'bounded 8s bare-429 cooldown must never honor a 109005s Retry-After',
  )
  assert.equal(scheduler.cooldowns.length, 1)
  assert.equal(scheduler.cooldowns[0].update.reason, 'rate_limited_unknown')
  assert.deepEqual(scheduler.releasedAccounts, [])
  const opus = await runner.run({
    requestId: 'opus-after-fable',
    canonicalBody: { model: 'claude-opus-5-5' },
    model: 'claude-opus-5-5',
    callAttempt: () => success('OK'),
  })
  assert.equal(opus.status, 200)
})

test('when every account answers 429 the caller gets that 429, not a generic 502', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const seen = []
  const runner = new FailoverRunner({ scheduler, config: { same_account_retry_delay_ms: 0 } })
  const result = await runner.run({
    requestId: 'req-all-429',
    canonicalBody: { model: 'claude-opus-test' },
    model: 'claude-opus-test',
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      return {
        ok: false,
        status: 429,
        committed: false,
        terminalState: 'incomplete',
        headers: { 'retry-after': '30' },
        body: { type: 'error', error: { type: 'rate_limit_error', message: 'Error' } },
      }
    },
  })
  assert.ok(seen.includes('account-1') && seen.includes('account-2'), 'every account was tried first')
  assert.equal(result.ok, false)
  assert.equal(result.status, 429)
  assert.equal(result.body.error.type, 'rate_limit_error')
  assert.equal(result.headers['retry-after'], '30')
})

test('keep_pin_on_model_gate: a borrowed account never takes the session, family or device pin', async () => {
  const binds = []
  const scheduler = new Scheduler([{ ...candidate(2), stickyBorrowed: true }])
  const runner = new FailoverRunner({
    scheduler,
    stickyRouter: {
      resolve: (key) => (key === 'sess:home' ? { accountId: 'account-1', vmId: 'vm-01', generation: 1 } : null),
      bind: (key) => binds.push(key),
      bindDeviceAffinity: (key) => binds.push(key),
      unbind() {},
    },
    config: { same_account_retry_delay_ms: 0, keep_session_home: true },
  })
  const result = await runner.run({
    requestId: 'req-borrow',
    canonicalBody: { model: 'claude-fable-test' },
    model: 'claude-fable-test',
    stickyKey: 'sess:home',
    familyKey: 'family2:home',
    deviceKey: 'dev2:machine',
    callAttempt: () => success('borrowed'),
  })
  assert.equal(result.ok, true)
  assert.equal(result.accountId, 'account-2')
  assert.deepEqual(binds, [])
})

// --- poison request quarantine ---------------------------------------------

function silentTimeout() {
  return {
    ok: false,
    status: 504,
    committed: false,
    terminalState: 'rejected',
    body: {
      error: { type: 'upstream_timeout', code: 'upstream_timeout', message: 'job idle timeout: no CLI frame for 180s' },
    },
  }
}

const turnBody = (...extra) => ({
  model: 'claude-opus-test',
  messages: [
    { role: 'user', content: 'hi' },
    { role: 'assistant', content: [{ type: 'tool_use', id: 't1', name: 'Read', input: { file_path: '/x' } }] },
    { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'ok' }] },
    ...extra,
  ],
})

function poisonHarness(config = {}) {
  const scheduler = new Scheduler([candidate(1)])
  const runner = new FailoverRunner({ scheduler, config: { max_same_account_retries: 0, ...config } })
  runner.poisonGuard.logger = { warn() {} }
  const calls = { n: 0 }
  const send = (body, { stickyKey = 'sess:client-1', outcome = silentTimeout() } = {}) =>
    runner.run({
      requestId: `req-${calls.n + 1}`,
      canonicalBody: body,
      model: 'claude-opus-test',
      stream: false,
      stickyKey,
      stickyKeys: [stickyKey],
      callAttempt: () => {
        calls.n += 1
        return typeof outcome === 'function' ? outcome() : outcome
      },
    })
  return { runner, scheduler, calls, send }
}

test('after two silent timeouts the third identical request is refused without touching a seat', async () => {
  const { scheduler, calls, send } = poisonHarness()
  await send(turnBody())
  await send(turnBody())
  assert.equal(calls.n, 2)
  const selectBefore = scheduler.selectCalls
  const started = Date.now()
  const out = await send(turnBody())
  assert.equal(calls.n, 2, 'no kernel job for the quarantined request')
  assert.equal(scheduler.selectCalls, selectBefore, 'no seat reserved')
  assert.ok(Date.now() - started < 500)
  assert.equal(out.status, 400)
  assert.equal(out.body.error.type, 'invalid_request_error')
  assert.equal(out.body.error.code, 'request_quarantined')
  assert.match(out.body.error.message, /rewind|new conversation|new session/i)
  assert.equal(out.finalState, 'rejected')
  assert.equal(out.attemptCount, 0)
})

test('a quarantined conversation that only grew is still refused, a rewound one goes through', async () => {
  const { calls, send } = poisonHarness()
  await send(turnBody())
  await send(turnBody())
  const grown = await send(turnBody({ role: 'assistant', content: 'x' }, { role: 'user', content: 'continue' }))
  assert.equal(grown.body.error.code, 'request_quarantined')
  const rewound = turnBody()
  rewound.messages.pop()
  const out = await send(rewound, { outcome: success() })
  assert.equal(out.ok, true)
  assert.equal(calls.n, 3)
})

test('another session on the same seat is unaffected', async () => {
  const { send } = poisonHarness()
  await send(turnBody())
  await send(turnBody())
  const other = await send(turnBody(), { stickyKey: 'sess:client-2', outcome: success() })
  assert.equal(other.ok, true)
})

test('ordinary timeouts and other failures never quarantine', async () => {
  const { calls, send } = poisonHarness()
  const plain = () => ({
    ...silentTimeout(),
    body: { error: { type: 'upstream_timeout', message: 'upstream request timed out' } },
  })
  await send(turnBody(), { outcome: plain })
  await send(turnBody(), { outcome: plain })
  const out = await send(turnBody(), { outcome: plain })
  assert.equal(calls.n, 3)
  assert.notEqual(out.body?.error?.code, 'request_quarantined')
})

test('a success on the session lifts the record', async () => {
  const { calls, send } = poisonHarness()
  await send(turnBody())
  await send(turnBody(), { outcome: success() })
  const out = await send(turnBody())
  assert.equal(calls.n, 3)
  assert.notEqual(out.body?.error?.code, 'request_quarantined')
})

test('the guard can be turned off from config', async () => {
  const { calls, send } = poisonHarness({ poison_request_threshold: 0 })
  for (let i = 0; i < 4; i += 1) await send(turnBody())
  assert.equal(calls.n, 4)
})

test('a quarantined session is not counted toward the per-VM kernel circuit', async () => {
  const { vmTimeoutTracker } = await import('../../src/lib/pool/failover-runner.mjs')
  vmTimeoutTracker.reset()
  const { send } = poisonHarness()
  for (let i = 0; i < 6; i += 1) await send(turnBody())
  assert.ok((vmTimeoutTracker.counts.get('vm-01')?.count || 0) < 3, 'refused requests never reach the tracker')
})

// --- per-VM size ceiling in the runner --------------------------------------

const bigBody = (kb) => ({ model: 'claude-opus-test', messages: [{ role: 'user', content: 'x'.repeat(kb * 1024) }] })

function ceilingHarness(candidates) {
  const scheduler = new Scheduler(candidates)
  const runner = new FailoverRunner({ scheduler, config: { max_same_account_retries: 0 } })
  runner.poisonGuard.logger = { warn() {} }
  const served = []
  const send = (kb, session, { outcome = success(), extra = {} } = {}) =>
    runner.run({
      requestId: `req-${served.length + 1}`,
      canonicalBody: bigBody(kb),
      model: 'claude-opus-test',
      stream: false,
      stickyKey: `sess:${session}`,
      stickyKeys: [`sess:${session}`],
      callAttempt: ({ candidate }) => {
        served.push(candidate.vmId)
        return typeof outcome === 'function' ? outcome(candidate) : outcome
      },
      ...extra,
    })
  return { send, served, scheduler, runner }
}

test('once two sessions went silent on a VM, a larger request is served by another seat', async () => {
  const { send, served } = ceilingHarness([candidate(1), candidate(2)])
  // Only vm-01 goes quiet; its failed requests are answered by vm-02 within the same call.
  const onlyVm01Silent = (seat) => (seat.vmId === 'vm-01' ? silentTimeout() : success())
  await send(60, 'a', { outcome: onlyVm01Silent })
  await send(70, 'b', { outcome: onlyVm01Silent })
  served.length = 0
  const out = await send(80, 'c')
  assert.equal(out.ok, true)
  assert.deepEqual(served, ['vm-02'], 'the VM that went silent is skipped for requests this large')
  served.length = 0
  await send(10, 'd')
  assert.deepEqual(served, ['vm-01'], 'small requests still use it')
})

test('with no other seat the oversized request is refused with a clear 400 and sends nothing', async () => {
  const { send, served } = ceilingHarness([candidate(1)])
  await send(60, 'a', { outcome: silentTimeout })
  await send(70, 'b', { outcome: silentTimeout })
  served.length = 0
  const out = await send(80, 'c')
  assert.deepEqual(served, [])
  assert.equal(out.status, 400)
  assert.equal(out.body.error.type, 'invalid_request_error')
  assert.equal(out.body.error.code, 'request_too_large_for_slot')
  assert.match(out.body.error.message, /rewind|new session|new conversation/i)
  assert.match(out.body.error.message, /compact/i, 'warns that compacting sends the whole conversation')
  assert.equal(out.attemptCount, 0)
})

test('an operator pin to the VM still reaches it, for diagnosis', async () => {
  const { send, served } = ceilingHarness([candidate(1)])
  await send(60, 'a', { outcome: silentTimeout })
  await send(70, 'b', { outcome: silentTimeout })
  served.length = 0
  await send(80, 'c', { extra: { pinVmId: 'vm-01' } })
  assert.deepEqual(served, ['vm-01'])
})

test('while a ceiling is active a small request is still sent and a large one is still refused', async () => {
  const { send, served } = ceilingHarness([candidate(1)])
  await send(60, 'a', { outcome: silentTimeout })
  await send(70, 'b', { outcome: silentTimeout })
  served.length = 0
  await send(10, 'd')
  const still = await send(80, 'c')
  assert.equal(still.body.error.code, 'request_too_large_for_slot')
  assert.deepEqual(served, ['vm-01'], 'only the small request was sent')
})

test('successes that pass through the runner raise the floor, so an incident cannot close the VM below them', async () => {
  const { send, served } = ceilingHarness([candidate(1)])
  await send(50, 'z') // the VM answers a 50 KB request
  await send(8, 'a', { outcome: silentTimeout }) // then two sessions go quiet for an unrelated reason
  await send(300, 'b', { outcome: silentTimeout })
  served.length = 0
  const small = await send(10, 'c')
  assert.equal(small.ok, true, 'a 10 KB request is below what the VM has just served')
  assert.deepEqual(served, ['vm-01'])
  const big = await send(120, 'd')
  assert.equal(big.body.error.code, 'request_too_large_for_slot', 'what was never shown to work is still kept off')
})

test('#1562: CRAG pre-first-frame SOCKS5/transport_error 502 fails over across sticky/affinity slots without ping-pong', async (t) => {
  const sticky = await createTestStickyRouter(t, 'failover_1562_socks5')

  const createAffinityScheduler = () => {
    const cooled = new Map()
    const cooldowns = []
    const candidates = [
      { vmId: 'vm-A', accountId: 'account-A', waitMs: 0 },
      { vmId: 'vm-B', accountId: 'account-B', waitMs: 0 },
      { vmId: 'vm-C', accountId: 'account-C', waitMs: 0 },
    ]
    return {
      cooldowns,
      async selectAndReserve({ stickyKey, deviceVmId, familyVmId, excluded, avoid = null, allowWait = true }) {
        const now = Date.now()
        const stickyBound = stickyKey ? sticky.resolve(stickyKey) : null
        const ordered = [...candidates].sort((a, b) => {
          const rank = (item) => {
            if (stickyBound?.vmId === item.vmId) return 0
            if (deviceVmId === item.vmId || familyVmId === item.vmId) return 1
            return 2
          }
          return rank(a) - rank(b)
        })
        const open = ordered.filter((item) => {
          if (excluded.has(item.accountId) || excluded.has(item.vmId)) return false
          const until = cooled.get(item.accountId) || 0
          return until <= now
        })
        const preferred = avoid ? open.filter((item) => !avoid.has(item.accountId) && !avoid.has(item.vmId)) : open
        const selected = preferred[0] || (allowWait ? open[0] : null)
        if (!selected) return { ok: false, reason: 'no_eligible_accounts' }
        return { ...selected, ok: true, release() {} }
      },
      markCooldown(selected, update) {
        cooldowns.push({ candidate: selected, update })
        if (update?.until) cooled.set(selected.accountId, update.until)
      },
      markSuccess() {},
      releaseAccountSessions() {},
    }
  }

  // Subcase 1: SOCKS5 splice_rst (vm-A) + SOCKS5 greeting i/o timeout (vm-B) -> vm-C in 3 hops
  {
    const callerSession = 'sess-1562-proxy'
    const stickyKey = sticky.canonicalSessionKey(callerSession)
    sticky.bind(stickyKey, { accountId: 'account-A', vmId: 'vm-A', sessionId: 'out-a' }, { countHit: false })
    sticky.bindDeviceAffinity('dev2:caller-1', { accountId: 'account-B', vmId: 'vm-B' }, { countHit: false })

    const scheduler = createAffinityScheduler()
    const proxyFailures = []
    const runner = new FailoverRunner({
      scheduler,
      stickyRouter: sticky,
      config: { same_account_retry_delay_ms: 0 },
      onProxyFailure: (vmId, reason) => proxyFailures.push({ vmId, reason }),
    })

    const visited = []
    const result = await runner.run({
      requestId: 'req-1562-proxy',
      canonicalBody: { model: 'claude-opus-test' },
      model: 'claude-opus-test',
      stickyKey,
      deviceKey: 'dev2:caller-1',
      familyVmId: 'vm-B',
      callAttempt: ({ candidate: selected }) => {
        visited.push(selected.vmId)
        if (selected.vmId === 'vm-A') {
          return {
            ok: false,
            status: 502,
            upstreamStatus: 200,
            via: 'rust-kernel-stream',
            nativeHandoff: true,
            committed: false,
            firstByteAt: null,
            terminalState: 'incomplete',
            transportError: false,
            providerResult: {
              type: 'kin_provider_result',
              schema_version: 2,
              source: 'crag',
              provider_complete: false,
              usage_complete: false,
              http_status: null,
              public_status: 502,
              error: {
                type: 'transport_error',
                message: 'splice_rst dest=api.anthropic.com:443: connection reset by peer',
              },
            },
            body: {
              type: 'error',
              error: {
                type: 'transport_error',
                message: 'splice_rst dest=api.anthropic.com:443: connection reset by peer',
              },
            },
          }
        }
        if (selected.vmId === 'vm-B') {
          return {
            ok: false,
            status: 502,
            upstreamStatus: 200,
            via: 'rust-kernel-stream',
            nativeHandoff: true,
            committed: false,
            firstByteAt: null,
            terminalState: 'incomplete',
            transportError: false,
            providerResult: {
              type: 'kin_provider_result',
              schema_version: 2,
              source: 'crag',
              provider_complete: false,
              usage_complete: false,
              http_status: null,
              public_status: 502,
              error: {
                type: 'transport_error',
                message: 'socks_dial dest=api.anthropic.com:443: read SOCKS5 greeting: i/o timeout',
              },
            },
            body: {
              type: 'error',
              error: {
                type: 'transport_error',
                message: 'socks_dial dest=api.anthropic.com:443: read SOCKS5 greeting: i/o timeout',
              },
            },
          }
        }
        return success('healthy-c')
      },
    })

    assert.equal(result.ok, true)
    assert.equal(result.vmId, 'vm-C')
    assert.equal(result.attemptCount, 3)
    assert.deepEqual(visited, ['vm-A', 'vm-B', 'vm-C'])
    assert.deepEqual(proxyFailures, [
      { vmId: 'vm-A', reason: 'proxy_transport_failure' },
      { vmId: 'vm-B', reason: 'proxy_transport_failure' },
    ])
    assert.equal(scheduler.cooldowns.length, 2)
    assert.deepEqual(
      scheduler.cooldowns.map((entry) => ({ vmId: entry.candidate.vmId, reason: entry.update.reason })),
      [
        { vmId: 'vm-A', reason: 'proxy_transport_failure' },
        { vmId: 'vm-B', reason: 'proxy_transport_failure' },
      ],
    )
  }

  // Subcase 2: generic pre-first-frame transport_error (no proxy keyword) -> vm-A -> vm-B -> vm-C
  {
    const callerSession = 'sess-1562-net'
    const stickyKey = sticky.canonicalSessionKey(callerSession)
    sticky.bind(stickyKey, { accountId: 'account-A', vmId: 'vm-A', sessionId: 'out-a2' }, { countHit: false })
    sticky.bindDeviceAffinity('dev2:caller-2', { accountId: 'account-B', vmId: 'vm-B' }, { countHit: false })

    const scheduler = createAffinityScheduler()
    const runner = new FailoverRunner({
      scheduler,
      stickyRouter: sticky,
      config: { same_account_retry_delay_ms: 0 },
    })

    const visited = []
    const result = await runner.run({
      requestId: 'req-1562-net',
      canonicalBody: { model: 'claude-opus-test' },
      model: 'claude-opus-test',
      stickyKey,
      deviceKey: 'dev2:caller-2',
      familyVmId: 'vm-B',
      callAttempt: ({ candidate: selected }) => {
        visited.push(selected.vmId)
        if (selected.vmId === 'vm-C') return success('healthy-c')
        return {
          ok: false,
          status: 502,
          upstreamStatus: 200,
          via: 'rust-kernel-stream',
          nativeHandoff: true,
          committed: false,
          firstByteAt: null,
          terminalState: 'incomplete',
          transportError: false,
          providerResult: {
            type: 'kin_provider_result',
            schema_version: 2,
            source: 'crag',
            provider_complete: false,
            usage_complete: false,
            http_status: null,
            public_status: 502,
            error: { type: 'transport_error', message: 'unexpected EOF writing request body' },
          },
          body: {
            type: 'error',
            error: { type: 'transport_error', message: 'unexpected EOF writing request body' },
          },
        }
      },
    })

    assert.equal(result.ok, true)
    assert.equal(result.vmId, 'vm-C')
    assert.equal(result.attemptCount, 3)
    assert.deepEqual(visited, ['vm-A', 'vm-B', 'vm-C'])
  }
})

test('timeout tracker: repeat trips back off 15/30/60 minutes; success forgets them, reset does not', async () => {
  const { vmTimeoutTracker } = await import('../../src/lib/pool/failover-runner.mjs')
  vmTimeoutTracker.reset()
  const m = 60_000
  assert.equal(vmTimeoutTracker.recordTrip('vm-t', 0), 1)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 0), 0, 'one trip: no hold')
  vmTimeoutTracker.recordTrip('vm-t', 10 * m)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 10 * m), 25 * m)
  vmTimeoutTracker.reset('vm-t')
  vmTimeoutTracker.recordTrip('vm-t', 30 * m)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 30 * m), 60 * m, 'reset keeps trip history')
  vmTimeoutTracker.recordTrip('vm-t', 70 * m)
  vmTimeoutTracker.recordTrip('vm-t', 80 * m)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 80 * m), 140 * m, 'capped at 60 minutes')
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 80 * m + 3 * 60 * m), 0, 'trips age out of the 2h window')
  vmTimeoutTracker.recordSuccess('vm-t')
  assert.equal(vmTimeoutTracker.trips.has('vm-t'), false)
  vmTimeoutTracker.reset()
})

test('timeout tracker: a running hold survives the earlier trip aging out of the window', async () => {
  const { vmTimeoutTracker } = await import('../../src/lib/pool/failover-runner.mjs')
  vmTimeoutTracker.reset()
  const m = 60_000
  vmTimeoutTracker.recordTrip('vm-t', 0)
  vmTimeoutTracker.recordTrip('vm-t', 119 * m)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 119 * m), 134 * m)
  // The trip at 0 leaves the 2h window at 120m; the hold set at 119m still runs to 134m.
  assert.equal(vmTimeoutTracker.tripCount('vm-t', 120 * m), 1)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 120 * m), 134 * m)
  assert.equal(vmTimeoutTracker.faultHoldUntil('vm-t', 134 * m), 0, 'the hold ends on time')
  vmTimeoutTracker.reset()
})

test('timeout tracker: tripCount only counts trips inside the window and prunes the rest', async () => {
  const { vmTimeoutTracker } = await import('../../src/lib/pool/failover-runner.mjs')
  vmTimeoutTracker.reset()
  const m = 60_000
  vmTimeoutTracker.recordTrip('vm-t', 0)
  vmTimeoutTracker.recordTrip('vm-t', 10 * m)
  vmTimeoutTracker.recordTrip('vm-t', 130 * m)
  // The oldest two have left the 2h window by now: the circuit log must not
  // claim them. recordTrip is the only other writer and it is skipped while the
  // fault is already set, so tripCount has to do the pruning itself.
  assert.equal(vmTimeoutTracker.tripCount('vm-t', 140 * m), 1, 'aged-out trips are not counted')
  assert.deepEqual(vmTimeoutTracker.trips.get('vm-t'), [130 * m], 'and are dropped from the list')
  assert.equal(vmTimeoutTracker.tripCount('vm-t', 400 * m), 0, 'an empty window counts nothing')
  assert.equal(vmTimeoutTracker.trips.has('vm-t'), false, 'the VM leaves the map once nothing is left')
  assert.equal(vmTimeoutTracker.tripCount(null), 0)
  vmTimeoutTracker.reset()
})

test('upstream generic 400 stops without failover while upstream 403 fails over to the next candidate', async () => {
  const candidates = [
    { vmId: 'vm-A', accountId: 'account-A', waitMs: 0 },
    { vmId: 'vm-B', accountId: 'account-B', waitMs: 0 },
  ]
  const scheduler = {
    async selectAndReserve({ excluded }) {
      const picked = candidates.find((item) => !excluded.has(item.accountId) && !excluded.has(item.vmId))
      if (!picked) return { ok: false, reason: 'no_eligible_accounts' }
      return { ...picked, ok: true, release() {} }
    },
    markCooldown() {},
    markSuccess() {},
    releaseAccountSessions() {},
  }
  const runner = new FailoverRunner({ scheduler, config: { same_account_retry_delay_ms: 0 } })

  // 1. Upstream generic 400 stops immediately on vm-A (no failover).
  const hop1Vms = []
  const r1 = await runner.run({
    requestId: 'req-400-1',
    canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    model: 'claude-sonnet-5',
    callAttempt: ({ candidate }) => {
      hop1Vms.push(candidate.vmId)
      return {
        ok: false,
        status: 400,
        terminalState: 'rejected',
        body: { type: 'error', error: { type: 'invalid_request_error', message: 'bad upstream payload' } },
      }
    },
  })
  assert.equal(r1.status, 400)
  assert.deepEqual(hop1Vms, ['vm-A'])

  // 2. Upstream 403 fails over from vm-A to vm-B.
  const hop2Vms = []
  const r2 = await runner.run({
    requestId: 'req-403-2',
    canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    model: 'claude-sonnet-5',
    callAttempt: ({ candidate }) => {
      hop2Vms.push(candidate.vmId)
      if (candidate.vmId === 'vm-A') {
        return {
          ok: false,
          status: 403,
          terminalState: 'rejected',
          body: { type: 'error', error: { type: 'permission_error', message: 'permission denied' } },
        }
      }
      return success('ok-from-b')
    },
  })
  assert.equal(r2.ok, true)
  assert.deepEqual(hop2Vms, ['vm-A', 'vm-B'])
})

/**
 * A kernel-preflight 400 is a local rejection: the slot's kernel refused to
 * assemble the body, and `via` marks it as such. When the code points at a
 * capability rather than at the request, the other kernel kind may accept the
 * same body, so the conversation gets one hop off that slot.
 */
function preflightReject(code, param = 'messages[1].content[0]') {
  return {
    ok: false,
    status: 400,
    via: 'kernel-preflight',
    headers: {},
    terminalState: 'rejected',
    transportError: false,
    committed: false,
    upstreamExecutions: 0,
    body: { type: 'error', error: { type: 'invalid_request_error', code, message: `rejected: ${code}`, param } },
  }
}

function runtimeDeleteStickySpy(scheduler) {
  const deletedStickies = []
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const schedulerRuntime = {
    ...baseRt,
    async deleteSticky(filter) {
      deletedStickies.push(filter)
      return { ok: true, deleted: 1 }
    },
  }
  return { deletedStickies, schedulerRuntime }
}

test('#3 a kernel capability rejection re-dispatches once and drops the session binding', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const { deletedStickies, schedulerRuntime } = runtimeDeleteStickySpy(scheduler)
  const runner = new FailoverRunner({ scheduler, schedulerRuntime })
  const seen = []
  const result = await runner.run({
    requestId: 'req-kernel-mismatch',
    stickyKey: 'session-A',
    model: 'claude-sonnet-5',
    canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      // The first slot cannot model this block type; the second one can.
      return selected.accountId === 'account-1' ? preflightReject('invalid_kernel_request') : success('ok-from-2')
    },
  })
  assert.equal(result.ok, true, 'the other kernel must get a chance to answer')
  assert.deepEqual(seen, ['account-1', 'account-2'])
  assert.ok(
    deletedStickies.some((entry) => entry?.scope_kind === 'session' && entry?.session_id === 'session-A'),
    'the session binding must be released in Rust, not just the slot seat',
  )
})

test('#3 the re-dispatch happens at most once', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2), candidate(3)])
  const { schedulerRuntime } = runtimeDeleteStickySpy(scheduler)
  const runner = new FailoverRunner({ scheduler, schedulerRuntime })
  const seen = []
  const result = await runner.run({
    requestId: 'req-kernel-mismatch-all',
    stickyKey: 'session-A',
    model: 'claude-sonnet-5',
    canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      return preflightReject('unsupported_capability', 'tools[0].type')
    },
  })
  // Two slots tried, then the clear 400 is returned instead of walking the pool.
  assert.equal(seen.length, 2, 'must not keep hopping when every kernel refuses')
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'unsupported_capability')
})

test('#3 request-shaped preflight rejections are not re-dispatched', async () => {
  for (const code of ['invalid_cache_control', 'image_too_large', 'invalid_image_url', 'invalid_tool_schema']) {
    const scheduler = new Scheduler([candidate(1), candidate(2)])
    const { deletedStickies, schedulerRuntime } = runtimeDeleteStickySpy(scheduler)
    const runner = new FailoverRunner({ scheduler, schedulerRuntime })
    const seen = []
    const result = await runner.run({
      requestId: `req-fatal-${code}`,
      stickyKey: 'session-A',
      model: 'claude-sonnet-5',
      canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
      callAttempt: ({ candidate: selected }) => {
        seen.push(selected.accountId)
        return preflightReject(code)
      },
    })
    assert.equal(seen.length, 1, `${code} is refused by every kernel; one slot is enough`)
    assert.equal(result.status, 400, code)
    assert.deepEqual(deletedStickies, [], `${code} must not disturb the Rust session binding`)
  }
})

test('#3 an upstream 400 with the same code is not treated as a capability mismatch', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const { deletedStickies, schedulerRuntime } = runtimeDeleteStickySpy(scheduler)
  const runner = new FailoverRunner({ scheduler, schedulerRuntime })
  const seen = []
  // Same code, but no `via: kernel-preflight`: this came back from upstream, so
  // the slot assembled the request fine and hopping proves nothing.
  const result = await runner.run({
    requestId: 'req-upstream-code',
    stickyKey: 'session-A',
    model: 'claude-sonnet-5',
    canonicalBody: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    callAttempt: ({ candidate: selected }) => {
      seen.push(selected.accountId)
      return {
        ok: false,
        status: 400,
        terminalState: 'rejected',
        body: { type: 'error', error: { code: 'invalid_kernel_request', message: 'upstream said no' } },
      }
    },
  })
  assert.equal(seen.length, 1)
  assert.equal(result.status, 400)
  assert.deepEqual(deletedStickies, [])
})

test('terminal switchNode errors (422 poison_abort, 403 pool_forbidden, 429 session_*) never fall back to same-unit acquireNode', async () => {
  const cases = [
    { status: 422, code: 'poison_abort', message: 'Poison request aborted' },
    { status: 403, code: 'pool_forbidden', message: 'Pool forbidden' },
    { status: 429, code: 'session_in_flight', message: 'Session already in flight' },
    { status: 429, code: 'session_queue_full', message: 'Session queue full' },
    { status: 429, code: 'session_queue_timeout', message: 'Session queue timed out' },
    { status: 429, code: 'session_node_busy', message: 'Session node busy' },
  ]
  for (const tc of cases) {
    const scheduler = new Scheduler([candidate(1)])
    let acquireCalls = 0
    let switchCalls = 0
    const baseRt = makeMockFailoverRuntime({ scheduler })
    const schedulerRuntime = {
      ...baseRt,
      async acquireNode(params, opts) {
        acquireCalls += 1
        return baseRt.acquireNode(params, opts)
      },
      async switchNode() {
        switchCalls += 1
        throw new SchedulerApiError({
          status: tc.status,
          code: tc.code,
          message: tc.message,
          retryAfterSec: tc.status === 429 ? 1 : undefined,
        })
      },
    }
    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime,
      config: { same_account_retry_delay_ms: 0, max_same_account_retries: 2 },
    })
    const result = await runner.run({
      requestId: `req-terminal-switch-${tc.code}`,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      // Fast 502 keeps canSameUnit === true, verifying terminal switch errors are NOT swallowed.
      callAttempt: () => badGateway(),
    })
    assert.equal(acquireCalls, 1, `${tc.code} must not trigger same-unit acquireNode retry`)
    assert.equal(switchCalls, 1, `${tc.code} must call switchNode once`)
    assert.equal(result.ok, false, tc.code)
    assert.equal(result.status, tc.status, tc.code)
    assert.equal(result.body.error.code, tc.code, tc.code)
  }
})

test('Requirement 4: 503 continuation_storage_error and WAL overloaded_error record exact sub-category in request_attempts and Rust server5xx report', async () => {
  const completedAttempts = []
  const switchFailures = []
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const schedulerRuntime = {
    ...baseRt,
    async switchNode(params, opts) {
      if (params?.failure) switchFailures.push(params.failure)
      return baseRt.switchNode(params, opts)
    },
  }
  const attemptsRepo = {
    begin() {},
    complete(reqId, attemptNo, data) {
      completedAttempts.push({ reqId, attemptNo, data })
    },
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime,
    attemptsRepo,
    config: { max_attempts: 2, max_account_switches: 2, same_account_retry_delay_ms: 0 },
  })
  let hop = 0
  const res = await runner.run({
    requestId: 'req-503-subcat',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: async () => {
      hop += 1
      if (hop === 1) {
        return {
          ok: false,
          status: 503,
          body: {
            type: 'error',
            error: {
              type: 'continuation_storage_error',
              message: 'ENOSPC: no space left on device',
            },
          },
        }
      }
      return {
        ok: false,
        status: 503,
        body: {
          type: 'error',
          error: {
            type: 'overloaded_error',
            message: 'append tool grant WAL failed: disk full',
          },
        },
      }
    },
  })
  assert.equal(res.ok, false)
  assert.equal(completedAttempts.length, 2)
  assert.equal(completedAttempts[0].data.errorCode, 'continuation_storage_error')
  assert.equal(completedAttempts[0].data.errorDetails.sub_category, 'continuation_storage_error')
  assert.match(completedAttempts[0].data.errorDetails.root_cause, /continuation storage unavailable/i)
  assert.equal(completedAttempts[1].data.errorCode, 'tool_grant_storage_error')
  assert.equal(completedAttempts[1].data.errorDetails.sub_category, 'tool_grant_storage_error')
  assert.match(completedAttempts[1].data.errorDetails.root_cause, /Tool grant WAL/i)

  assert.equal(switchFailures.length >= 1, true)
  assert.equal(switchFailures[0].http_status, 503)
  assert.equal(switchFailures[0].error_class, 'server5xx')
  assert.equal(switchFailures[0].error_signature, 'continuation_storage_error')
})

test('503 CRAG runtime queue rejection is reported to Rust as kernel_busy', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const baseRuntime = makeMockFailoverRuntime({ scheduler })
  const failures = []
  const schedulerRuntime = {
    ...baseRuntime,
    async switchNode(params, opts) {
      failures.push(params.failure)
      return baseRuntime.switchNode(params, opts)
    },
  }
  const runner = new FailoverRunner({ scheduler, schedulerRuntime, config: { same_account_retry_delay_ms: 0 } })
  const result = await runner.run({
    requestId: 'req-kernel-busy',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) =>
      selected.accountId === 'account-1'
        ? {
            ok: false,
            status: 503,
            upstreamExecutions: 0,
            terminalState: 'rejected',
            body: {
              type: 'error',
              error: { code: 'slot_busy', type: 'overloaded_error', message: 'runtime queue is full' },
            },
          }
        : success(),
  })
  assert.equal(result.ok, true)
  assert.equal(failures.length, 1)
  assert.equal(failures[0].http_status, 503)
  assert.equal(failures[0].error_signature, 'runtime_queue_full')
  assert.equal(failures[0].error_class, 'kernel_busy')
})

test('a CRAG host admission 403 before dispatch is reported to Rust as kernel_busy, not auth_error', async () => {
  for (const code of ['license_crag_host_usage_unverified', 'license_crag_host_over_quota']) {
    const scheduler = new Scheduler([candidate(1), candidate(2)])
    const baseRuntime = makeMockFailoverRuntime({ scheduler })
    const failures = []
    const schedulerRuntime = {
      ...baseRuntime,
      async switchNode(params, opts) {
        failures.push(params.failure)
        return baseRuntime.switchNode(params, opts)
      },
    }
    const runner = new FailoverRunner({ scheduler, schedulerRuntime, config: { same_account_retry_delay_ms: 0 } })
    const result = await runner.run({
      requestId: `req-${code}`,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      callAttempt: ({ candidate: selected }) =>
        selected.accountId === 'account-1'
          ? {
              ok: false,
              status: 403,
              upstreamExecutions: 0,
              committed: false,
              terminalState: 'rejected',
              // admitInference: the host lock outlived the 15 s wait budget.
              retryAfterSec: 15,
              body: {
                type: 'error',
                error: { type: 'permission_error', code, details: { retryable: true } },
              },
            }
          : success(),
    })
    assert.equal(result.ok, true, code)
    assert.equal(result.accountId, 'account-2', code)
    assert.equal(failures.length, 1, code)
    assert.equal(failures[0].http_status, 403, code)
    assert.equal(failures[0].error_signature, code)
    assert.equal(failures[0].error_class, 'kernel_busy', code)
    assert.deepEqual(scheduler.cooldowns, [], code)
  }
})

test('L2-15a real bin/kin-scheduler: PoisonAbort rolls back prior hop DB and vm.json cooldowns and leaves current node clean', async (t) => {
  const { AccountRuntimeRepo } = await import('../../src/lib/db/repos/account-runtime-repo.mjs')
  const { PoolScheduler } = await import('../../src/lib/pool/pool-scheduler.mjs')
  const { createSchedulerRuntime, formatNodeKey } = await import('../../src/lib/scheduler/scheduler-runtime.mjs')
  const { listVms } = await import('../../src/lib/vm/vm-registry.mjs')
  const { fileURLToPath } = await import('node:url')

  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
  const binPath = [
    process.env.KIN_SCHEDULER_BIN,
    path.join(repoRoot, 'bin', process.platform === 'win32' ? 'kin-scheduler.exe' : 'kin-scheduler'),
  ].find((p) => p && fs.existsSync(p))
  assert.ok(binPath, 'kin-scheduler binary must exist for L2-15a PoisonAbort test (set KIN_SCHEDULER_BIN)')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-l2-15a-'))
  const schedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-l2-15a-sched-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const testDb = await openTestDatabase({ prefix: 'failover_l2_15a' })
  const db = testDb.db
  const runtimeRepo = new AccountRuntimeRepo(db)

  const writeSlot = (id, accId, priority) => {
    fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        platform: 'anthropic',
        dataplane: 'wrap',
        status: 'running',
        schedulable: true,
        proxy_cli_enabled: true,
        proxy: { id: `proxy-${id}`, url: 'socks5h://127.0.0.1:10001' },
        runtime: { worker_socket: path.join(root, 'vms', id, 'run', 'worker.sock') },
        policy: { maxConcurrency: 4, concurrencyOverride: true, weight: 10, priority },
        claude: {
          account_uuid: accId,
          account_tier: 'max',
          access_token: `at-${accId}`,
          refresh_token: `rt-${accId}`,
          expires_at: Math.floor(Date.now() / 1000) + 3600,
        },
      }),
    )
  }
  writeSlot('vm-a', 'acc-a', 9)
  writeSlot('vm-b', 'acc-b', 6)

  const rt = createSchedulerRuntime({
    cfg: { paths: { project: root, data: schedDir } },
    getDb: () => db,
    getVms: () => listVms(root),
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      socketPath: path.join(schedDir, 'run', 'scheduler.sock'),
      tokenPath: path.join(schedDir, 'run', 'scheduler.token'),
      capFile: path.join(schedDir, 'run', 'scheduler.cap.json'),
      manageProcess: true,
    },
  })
  t.after(async () => {
    try {
      await rt.shutdown({ drain: false, stopProcess: true })
    } catch {}
    try {
      await testDb.close()
    } catch {}
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(schedDir, { recursive: true, force: true })
  })
  await rt.start({ waitMs: 5_000, startLoops: false })
  await rt.syncConfigNow('l2_15a_init')
  await rt.pushTelemetryNow()

  const pool = new PoolScheduler({ projectRoot: root, runtimeRepo, schedulerRuntime: rt })
  const runner = new RawFailoverRunner({
    scheduler: pool,
    schedulerRuntime: rt,
    config: { max_same_account_retries: 0, max_account_switches: 3, total_retry_deadline_ms: 5000 },
  })

  // Step A: Prime provider health within Rust's 300s is_provider_recently_healthy window.
  const primeRes = await runner.run({
    requestId: 'l2-15a-prime',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'prime' }] },
    callAttempt: async ({ onFirstByte }) => {
      onFirstByte?.()
      return success('prime-ok')
    },
  })
  assert.equal(primeRes.ok, true)

  // Step B: Send toxic request that triggers 403 permission_denied cooldown on Hop 1 and PoisonAbort on Hop 2.
  const visited = []
  const toxicRes = await runner.run({
    requestId: 'l2-15a-toxic',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'toxic' }] },
    callAttempt: async ({ candidate }) => {
      visited.push(candidate.vmId)
      return {
        ok: false,
        status: 403,
        committed: false,
        terminalState: 'rejected',
        body: {
          type: 'error',
          error: {
            type: 'permission_error',
            code: 'toxic_forbidden_payload',
            message: 'toxic request rejected identically across healthy slots',
          },
        },
      }
    },
  })

  assert.deepEqual([...visited].sort(), ['vm-a', 'vm-b'])
  assert.equal(toxicRes.status, 422)
  assert.equal(toxicRes.terminalState, 'poison_abort')
  await rt.drainPersistenceNow()

  for (const [vmId, accId] of [
    ['vm-a', 'acc-a'],
    ['vm-b', 'acc-b'],
  ]) {
    const row = runtimeRepo.get(accId)
    assert.notEqual(row?.status, 'cooldown', `${accId} must not remain in DB cooldown after PoisonAbort`)
    assert.equal(row?.cooldown_until ?? null, null, `${accId} DB cooldown_until must be rolled back`)
    assert.equal(row?.cooldown_reason ?? null, null, `${accId} DB cooldown_reason must be rolled back`)
    const vmDoc = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vmId}.json`), 'utf8'))
    assert.equal(
      vmDoc?.claude?.temp_unschedulable_until ?? null,
      null,
      `${vmId}.json claude cooldown must be rolled back`,
    )
    assert.equal(vmDoc?.temp_unschedulable_until ?? null, null, `${vmId}.json cooldown must be rolled back`)
  }
  assert.equal(rt.activeNodePenalties(Date.now()).has(formatNodeKey('claude_vm', 'vm-a')), false)
  assert.equal(rt.activeNodePenalties(Date.now()).has(formatNodeKey('claude_vm', 'vm-b')), false)
  assert.equal(rt.activeNodePenalties(Date.now()).size, 0)

  // Step C: Subsequent healthy request succeeds immediately on vm-a without waiting on cooldown.
  const followRes = await runner.run({
    requestId: 'l2-15a-followup',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'follow-up' }] },
    callAttempt: async ({ onFirstByte }) => {
      onFirstByte?.()
      return success('follow-ok')
    },
  })
  assert.equal(followRes.ok, true)
})

test('issue #2316: request_attempts.upstreamStatus prefers providerResult.http_status and upstreamStatus over synthetic 502 on native_handoff_invalid', async () => {
  const runCase = async ({ result, abortBeforeReturn = false }) => {
    const completedAttempts = []
    const scheduler = new Scheduler([candidate(1)])
    const attemptsRepo = {
      begin() {},
      complete(reqId, attemptNo, data) {
        completedAttempts.push({ reqId, attemptNo, data })
      },
    }
    const runner = new FailoverRunner({
      scheduler,
      attemptsRepo,
      config: { max_attempts: 1, max_account_switches: 0, same_account_retry_delay_ms: 0 },
    })
    const ac = new AbortController()
    const res = await runner.run({
      requestId: 'req-2316',
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      signal: ac.signal,
      callAttempt: async ({ onCommit }) => {
        if (result.committed) onCommit?.()
        if (abortBeforeReturn) ac.abort()
        return result
      },
    })
    return { res, completedAttempts }
  }

  // Case 1: Real go-worker-client V2 post-stream native_handoff_invalid shape (HTTP 200 SSE, synthesized status 502)
  const v2Invalid = await runCase({
    result: {
      ok: false,
      status: 502,
      via: 'go-worker-stream',
      committed: true,
      terminalState: 'incomplete',
      nativeHandoff: true,
      providerResult: {
        schema_version: 2,
        http_status: 200,
        provider_complete: true,
        handoff_complete: true,
      },
      body: {
        type: 'error',
        error: {
          type: 'api_error',
          code: 'native_handoff_invalid',
          message: 'Native tool batch has invalid identity or arguments (tool_use #1: empty name)',
        },
      },
    },
  })
  assert.equal(v2Invalid.res.status, 502, 'synthetic gateway status remains 502')
  assert.equal(v2Invalid.completedAttempts.length, 1)
  assert.equal(
    v2Invalid.completedAttempts[0].data.upstreamStatus,
    200,
    'request_attempts must record real providerResult.http_status=200 instead of synthetic 502',
  )

  // Case 2: V1 / no providerResult.http_status, response.statusCode captured as upstreamStatus=200 with synthetic 502
  const v1Fallback = await runCase({
    result: {
      ok: false,
      status: 502,
      upstreamStatus: 200,
      via: 'go-worker-stream',
      committed: true,
      terminalState: 'incomplete',
      nativeHandoff: true,
      providerResult: { schema_version: 1 },
      body: {
        type: 'error',
        error: { type: 'api_error', code: 'native_handoff_invalid', message: 'invalid tool batch' },
      },
    },
  })
  assert.equal(v1Fallback.completedAttempts[0].data.upstreamStatus, 200)

  // Case 3: Cancelled attempt path (shouldCancelAttempt) also preserves providerResult.http_status=200 over synthetic 502
  const cancelled = await runCase({
    abortBeforeReturn: true,
    result: {
      ok: false,
      status: 502,
      committed: true,
      providerResult: { schema_version: 2, http_status: 200 },
      body: { type: 'error', error: { type: 'api_error', code: 'native_handoff_invalid', message: 'cancelled' } },
    },
  })
  assert.equal(cancelled.completedAttempts[0].data.terminalState, 'cancelled')
  assert.equal(cancelled.completedAttempts[0].data.upstreamStatus, 200)

  // Case 4: Real upstream 502 continues to record 502
  const real502 = await runCase({
    result: {
      ok: false,
      status: 502,
      committed: false,
      terminalState: 'rejected',
      providerResult: { schema_version: 2, http_status: 502 },
      body: { type: 'error', error: { type: 'api_error', code: 'upstream_502', message: 'bad gateway' } },
    },
  })
  assert.equal(real502.completedAttempts[0].data.upstreamStatus, 502)
})

test('FailoverRunner records lifecycleTracker.recordAttemptError on pre-failover hops without double-counting terminal errors', async () => {
  const attemptErrors = []
  const nodes = [
    { vmId: 'vm-a', accountId: 'acc-a', nodeKey: 'claude_vm:vm-a' },
    { vmId: 'vm-b', accountId: 'acc-b', nodeKey: 'claude_vm:vm-b' },
  ]
  const rt = {
    acquireNode: async () => ({
      lease_id: 'l-1',
      selected_node: { node_id: 'vm-a', node_key: 'claude_vm:vm-a', account_id: 'acc-a' },
    }),
    switchNode: async () => ({
      lease_id: 'l-2',
      selected_node: { node_id: 'vm-b', node_key: 'claude_vm:vm-b', account_id: 'acc-b' },
    }),
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const scheduler = {
    resolveCandidateForNode: (node) => nodes.find((n) => n.vmId === node?.node_id) || null,
    markSuccess() {},
    markCooldown() {},
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime: rt,
    config: { max_account_switches: 2, max_total_attempts: 4 },
  })
  runner.setLifecycleTracker({
    recordAttemptError(ev) {
      attemptErrors.push(ev)
    },
  })
  let hop = 0
  const res = await runner.run({
    requestId: 'req-fr-attempt-err',
    canonicalBody: { model: 'claude-sonnet-4', messages: [{ role: 'user', content: 'hi' }] },
    model: 'claude-sonnet-4',
    callAttempt: async ({ selected }) => {
      hop += 1
      if (hop === 1) {
        return {
          ok: false,
          status: 429,
          committed: false,
          terminalState: 'rejected',
          body: { type: 'error', error: { type: 'rate_limit_error', message: 'rate limited' } },
        }
      }
      return {
        ok: true,
        status: 200,
        committed: true,
        terminalState: 'verified',
        body: {
          id: 'msg_ok',
          type: 'message',
          role: 'assistant',
          content: [{ type: 'text', text: 'ok' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 5, output_tokens: 3 },
        },
      }
    },
  })
  assert.equal(res.ok, true)
  assert.equal(res.vmId, 'vm-b')
  assert.deepEqual(attemptErrors, [{ slotId: 'vm-a', provider: 'anthropic', statusCode: 429 }])
})

test('FailoverRunner switchNode daily_session_limit allows same-unit retry on uncapped slot and preserves lastResult when exhausted', async () => {
  const slotA = {
    vmId: 'vm-a',
    accountId: 'acc-a',
    nodeKey: 'claude_vm:vm-a',
    vm: { id: 'vm-a', status: 'running', claude: { mode: 'setup-token', account_uuid: 'acc-a' } },
    exec: { vmId: 'vm-a', vm: { id: 'vm-a', claude: { mode: 'setup-token', account_uuid: 'acc-a' } } },
  }
  const makeDsgLimitErr = () =>
    new SchedulerApiError({
      status: 429,
      code: 'daily_session_limit',
      message: 'All Anthropic accounts in this pool have reached their daily session limit',
      retryAfterSec: 7200,
    })

  // Case 1: canSameUnit is true -> falls back to same-unit retry on uncapped vm-a instead of aborting with 429
  let acquires1 = 0
  const rtRetry = {
    acquireNode: async () => {
      acquires1 += 1
      return {
        lease_id: `lease-${acquires1}`,
        selected_node: { node_type: 'claude_vm', node_id: 'vm-a', node_key: 'claude_vm:vm-a' },
      }
    },
    switchNode: async () => {
      throw makeDsgLimitErr()
    },
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runnerRetry = new RawFailoverRunner({
    scheduler: { resolveCandidateForNode: () => slotA, markSuccess() {}, markCooldown() {} },
    schedulerRuntime: rtRetry,
    config: { max_account_switches: 2, max_same_account_retries: 1, same_account_retry_delay_ms: 1 },
  })
  let hops1 = 0
  const okRes = await runnerRetry.run({
    requestId: 'req-dsg-same-unit',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
    model: 'claude-sonnet-4-6',
    callAttempt: async () => {
      hops1 += 1
      if (hops1 === 1) {
        return badGateway()
      }
      return {
        ok: true,
        status: 200,
        committed: true,
        terminalState: 'verified',
        body: { id: 'msg_1', type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
      }
    },
  })
  assert.equal(okRes.ok, true)
  assert.equal(hops1, 2)

  // Case 2: same-unit retries disabled -> preserves upstream lastResult (502) instead of clobbering with 429 daily_session_limit
  const rtNoSame = {
    acquireNode: async () => ({
      lease_id: 'lease-only-1',
      selected_node: { node_type: 'claude_vm', node_id: 'vm-a', node_key: 'claude_vm:vm-a' },
    }),
    switchNode: async () => {
      throw makeDsgLimitErr()
    },
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runnerNoSame = new RawFailoverRunner({
    scheduler: { resolveCandidateForNode: () => slotA, markSuccess() {}, markCooldown() {} },
    schedulerRuntime: rtNoSame,
    config: { max_account_switches: 2, max_same_account_retries: 0 },
  })
  const errRes = await runnerNoSame.run({
    requestId: 'req-dsg-prefer-last',
    canonicalBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
    model: 'claude-sonnet-4-6',
    callAttempt: async () => ({
      ok: false,
      status: 502,
      committed: false,
      terminalState: 'rejected',
      body: { type: 'error', error: { type: 'api_error', code: 'bad_gateway', message: 'Upstream 502' } },
    }),
  })
  assert.equal(errRes.ok, false)
  assert.equal(errRes.status, 502)
  assert.equal(errRes.body?.error?.code, 'bad_gateway')
})

test('SchedulerRuntime + shouldGateSchedulerLease suppress false daily_session_limit when uncapped VMs exist and exempt summary_fork continuations', async (t) => {
  const claudeRes = (why) => ({
    selected_node: { node_type: 'claude_vm', node_id: 'vm-a' },
    explain: { affinity: { why } },
  })
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 'fork-1', session_id_source: 'summary_fork', is_ephemeral_probe: true, parent_session_id: 'p-1' },
      claudeRes('ephemeral_follow_session'),
    ),
    false,
  )
  assert.equal(
    shouldGateSchedulerLease(
      { session_id: 'fork-1', is_ephemeral_probe: true, parent_session_id: 'p-1' },
      claudeRes('ephemeral_follow_session'),
    ),
    true,
  )

  const vms = [
    { id: 'vm-a', status: 'running', claude: { mode: 'setup-token', account_uuid: 'acc-a', subscription_type: 'pro' } },
    { id: 'vm-b', status: 'running', claude: { mode: 'setup-token', account_uuid: 'acc-b', subscription_type: 'pro' } },
    { id: 'vm-c', status: 'running', claude: { mode: 'setup-token', account_uuid: 'acc-c', subscription_type: 'pro' } },
  ]
  const dailyGate = createDailySessionGate({
    config: { enabled: true, reset_timezone: 'UTC', tier_limits: { default: 1, pro: 1 } },
  })
  t.after(() => dailyGate.close?.())

  const resB = dailyGate.tryReserveNewSession({ vm: vms[1], sessionId: 'sess-b1', leaseToken: 'lease-b1' })
  assert.equal(resB.ok, true)
  dailyGate.commitReservation({ vm: vms[1], sessionId: 'sess-b1', leaseToken: 'lease-b1' })

  let nextAcquireImpl = null
  let nextSwitchImpl = null
  const rt = createSchedulerRuntime({
    client: {
      controllerEpoch: 'ep-1',
      configVersion: 1,
      acquire: async (req) => nextAcquireImpl(req),
      switchLease: async (payload) => nextSwitchImpl(payload),
      releaseLease: async () => ({ ok: true }),
      pushTelemetry: async () => ({ ok: true }),
    },
    getVms: () => vms,
    dailySessionGate: dailyGate,
    telemetryIntervalMs: 0,
  })
  t.after(() => rt.stop?.())

  // 1. Uncapped vm-a in explain.order (busy) + vm-b new_session_blocked -> 503 pool_exhausted
  nextAcquireImpl = async () => {
    throw new SchedulerApiError({
      status: 503,
      code: 'pool_exhausted',
      message: 'No ready capacity',
      explain: {
        order: [{ node: 'claude_vm:vm-a', tier: 0, in_flight: 2, max_conc: 2 }],
        excluded: [{ node: 'claude_vm:vm-b', reason: 'new_session_blocked' }],
      },
    })
  }
  await assert.rejects(
    () => rt.acquireNode({ model: 'claude-sonnet-4-6', sessionId: 'sess-try-1', nodeTypes: ['claude_vm'] }),
    (err) => err instanceof SchedulerApiError && err.status === 503 && err.code === 'pool_exhausted',
  )

  // 2. Failover switchNode excludes uncapped vm-a (`explicit_exclude`) + vm-b new_session_blocked -> 503 pool_exhausted
  nextSwitchImpl = async () => {
    throw new SchedulerApiError({
      status: 503,
      code: 'pool_exhausted',
      message: 'No alternate slot',
      explain: {
        order: [],
        excluded: [
          { node: 'claude_vm:vm-a', reason: 'explicit_exclude' },
          { node: 'claude_vm:vm-b', reason: 'new_session_blocked' },
        ],
      },
    })
  }
  await assert.rejects(
    () =>
      rt.switchNode({
        releaseLeaseId: 'lease-prev',
        failure: { http_status: 502 },
        nextAttempt: {
          model: 'claude-sonnet-4-6',
          sessionId: 'sess-try-2',
          nodeTypes: ['claude_vm'],
          excludeNodes: ['claude_vm:vm-a'],
        },
      }),
    (err) => err instanceof SchedulerApiError && err.status === 503 && err.code === 'pool_exhausted',
  )

  // 3. Rust-owned DSG: vm-a & vm-b capped (`new_session_blocked`) while vm-c is in `node_cooldown` -> 503 pool_exhausted
  const resA = dailyGate.tryReserveNewSession({ vm: vms[0], sessionId: 'sess-a1', leaseToken: 'lease-a1' })
  assert.equal(resA.ok, true)
  dailyGate.commitReservation({ vm: vms[0], sessionId: 'sess-a1', leaseToken: 'lease-a1' })
  nextAcquireImpl = async () => {
    throw new SchedulerApiError({
      status: 503,
      code: 'pool_exhausted',
      message: 'Cooling peer',
      explain: {
        order: [],
        excluded: [
          { node: 'claude_vm:vm-a', reason: 'new_session_blocked', detail: 'daily_session_limit' },
          { node: 'claude_vm:vm-b', reason: 'new_session_blocked', detail: 'daily_session_limit' },
          { node: 'claude_vm:vm-c', reason: 'node_cooldown' },
        ],
      },
    })
  }
  await assert.rejects(
    () => rt.acquireNode({ model: 'claude-sonnet-4-6', sessionId: 'sess-try-3', nodeTypes: ['claude_vm'] }),
    (err) => err instanceof SchedulerApiError && err.status === 503 && err.code === 'pool_exhausted',
  )

  // 4. Genuine all-slots-capped DSG in Rust -> 429 daily_session_limit in a single acquire call
  const resC = dailyGate.tryReserveNewSession({ vm: vms[2], sessionId: 'sess-c1', leaseToken: 'lease-c1' })
  assert.equal(resC.ok, true)
  dailyGate.commitReservation({ vm: vms[2], sessionId: 'sess-c1', leaseToken: 'lease-c1' })
  let acquireCalls = 0
  nextAcquireImpl = async () => {
    acquireCalls += 1
    throw new SchedulerApiError({
      status: 503,
      code: 'pool_exhausted',
      message: 'All capped',
      explain: {
        order: [],
        excluded: [
          { node: 'claude_vm:vm-a', reason: 'new_session_blocked', detail: 'daily_session_limit' },
          { node: 'claude_vm:vm-b', reason: 'new_session_blocked', detail: 'daily_session_limit' },
          { node: 'claude_vm:vm-c', reason: 'new_session_blocked', detail: 'daily_session_limit' },
        ],
      },
    })
  }
  await assert.rejects(
    () => rt.acquireNode({ model: 'claude-sonnet-4-6', sessionId: 'sess-try-4', nodeTypes: ['claude_vm'] }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'daily_session_limit',
  )
  assert.equal(acquireCalls, 1, 'no Node retry loop: Rust owns daily_session_gate in a single acquire')
})

test('FailoverRunner Phase 1 SSOT: monotonic attemptsRepo attemptNo on zero-execution switch, session_stand_in_hit home pin, and fail-closed scheduler errors', async () => {
  const { SchedulerUnavailableError } = await import('../../src/lib/transport/scheduler-client.mjs')

  // 1. Monotonic attemptsRepo attemptNo when attempt 1 switches with upstreamExecutions: 0
  const attempts = new Attempts()
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const runner = new FailoverRunner({ scheduler, attemptsRepo: attempts })
  const resSwitch = await runner.run({
    requestId: 'req-monotonic-attempt-no',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: ({ candidate: selected }) =>
      selected.vmId === 'vm-01'
        ? {
            ok: false,
            status: 503,
            upstreamExecutions: 0,
            terminalState: 'rejected',
            body: { type: 'error', error: { type: 'worker_error', code: 'slot_oauth_unavailable' } },
          }
        : success('recovered'),
  })
  assert.equal(resSwitch.ok, true)
  assert.deepEqual(
    attempts.items.map((item) => ({ attemptNo: item.attemptNo, vmId: item.vmId, state: item.state })),
    [
      { attemptNo: 1, vmId: 'vm-01', state: 'completed' },
      { attemptNo: 2, vmId: 'vm-02', state: 'completed' },
    ],
  )

  // 2. session_stand_in_hit is treated as a live session pin under keep_session_home
  let switchCalls = 0
  const standInScheduler = {
    resolveCandidateForNode: () => ({
      vmId: 'vm-02',
      accountId: 'account-2',
      nodeKey: 'claude_vm:vm-02',
      selectionReason: 'session_stand_in_hit',
      stoodIn: true,
      waitMs: 0,
    }),
    bumpInflight() {},
    markSuccess() {},
    markCooldown() {},
  }
  const standInRuntime = {
    async acquireNode() {
      return {
        lease_id: 'lease-standin-1',
        selected_node: { node_type: 'claude_vm', node_id: 'vm-02', node_key: 'claude_vm:vm-02' },
        stood_in: true,
        keep_session_pin: true,
        explain: { affinity: { why: 'session_stand_in_hit' } },
      }
    },
    async switchNode() {
      switchCalls += 1
      throw new Error('switchNode must not be called when keep_session_home holds session_stand_in_hit')
    },
    async commitLease() {},
    async releaseLease() {},
  }
  const homeRunner = new RawFailoverRunner({
    scheduler: standInScheduler,
    schedulerRuntime: standInRuntime,
    config: {
      keep_session_home: true,
      home_slot_busy_retry_ms: 5,
      max_same_account_retries: 0,
      same_account_retry_delay_ms: 0,
    },
  })

  let standInAttempts = 0
  const busyThenOk = await homeRunner.run({
    requestId: 'req-standin-busy',
    model: 'claude-opus-test',
    canonicalBody: { model: 'claude-opus-test' },
    stickyKey: 'sess:standin-1',
    callAttempt: () => {
      standInAttempts += 1
      if (standInAttempts === 1) {
        return {
          ok: false,
          status: 503,
          upstreamExecutions: 0,
          terminalState: 'rejected',
          body: { type: 'error', error: { type: 'worker_error', code: 'slot_busy', message: 'slot_busy' } },
        }
      }
      return success('standin-ok')
    },
  })
  assert.equal(busyThenOk.ok, true)
  assert.equal(standInAttempts, 2)
  assert.equal(switchCalls, 0)

  const homeKeptOn502 = await homeRunner.run({
    requestId: 'req-standin-502',
    model: 'claude-opus-test',
    canonicalBody: { model: 'claude-opus-test' },
    stickyKey: 'sess:standin-1',
    callAttempt: () => ({
      ok: false,
      status: 502,
      terminalState: 'rejected',
      body: { type: 'error', error: { type: 'api_error', message: 'upstream 502' } },
    }),
  })
  assert.equal(homeKeptOn502.ok, false)
  assert.equal(homeKeptOn502.session_home_kept, true)
  assert.equal(switchCalls, 0)

  // 3. Fail-closed on SchedulerApiError & SchedulerUnavailableError (zero local JS fallback)
  let attemptCalled = false
  const apiErrRunner = new RawFailoverRunner({
    scheduler: standInScheduler,
    schedulerRuntime: {
      async acquireNode() {
        throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'No healthy slots' })
      },
    },
  })
  const apiErrRes = await apiErrRunner.run({
    requestId: 'req-fail-closed-api',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: () => {
      attemptCalled = true
      return success()
    },
  })
  assert.equal(apiErrRes.ok, false)
  assert.equal(apiErrRes.status, 503)
  assert.equal(attemptCalled, false)

  const unavailRunner = new RawFailoverRunner({
    scheduler: standInScheduler,
    schedulerRuntime: {
      async acquireNode() {
        throw new SchedulerUnavailableError('scheduler sidecar down', { reason: 'child_exited' })
      },
    },
  })
  const unavailRes = await unavailRunner.run({
    requestId: 'req-fail-closed-unavail',
    model: 'claude-sonnet-test',
    canonicalBody: { model: 'claude-sonnet-test' },
    callAttempt: () => {
      attemptCalled = true
      return success()
    },
  })
  assert.equal(unavailRes.ok, false)
  assert.equal(unavailRes.status, 503)
  assert.equal(attemptCalled, false)
})

test('FailoverRunner post-commit HTTP 200 stream tail timeout awaits commitLease before releaseLease and sends timeout class without cooling node', async () => {
  const callOrder = []
  let releasePayload = null
  const scheduler = {
    resolveCandidateForNode: () => ({
      vmId: 'vm-01',
      accountId: 'account-1',
      nodeKey: 'claude_vm:vm-01',
      selectionReason: 'tier_ranked',
      waitMs: 0,
    }),
    bumpInflight() {},
    markSuccess() {},
    markCooldown() {
      throw new Error('post-commit HTTP 200 stream tail timeout must not trigger local cooldown')
    },
  }
  const runtime = {
    async acquireNode() {
      return {
        lease_id: 'lease-http200-tail',
        selected_node: { node_type: 'claude_vm', node_id: 'vm-01', node_key: 'claude_vm:vm-01' },
        explain: { affinity: { why: 'tier_ranked' } },
      }
    },
    async commitLease(lid) {
      await new Promise((r) => setTimeout(r, 25))
      callOrder.push(`commit:${lid}`)
      return { ok: true, committed: true }
    },
    async releaseLease(lid, payload) {
      callOrder.push(`release:${lid}`)
      releasePayload = payload
      return { ok: true, released: true }
    },
  }
  const runner = new RawFailoverRunner({
    scheduler,
    schedulerRuntime: runtime,
  })
  const res = await runner.run({
    requestId: 'req-http200-tail-timeout',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6' },
    callAttempt: ({ onCommit }) => {
      onCommit?.()
      return {
        ok: false,
        status: 200,
        committed: true,
        terminalState: 'incomplete',
        body: {
          type: 'error',
          error: { type: 'stream_error', code: 'stream_idle_timeout', message: 'stream idle timeout after 180s' },
        },
      }
    },
  })
  assert.equal(res.ok, false)
  assert.deepEqual(callOrder, ['commit:lease-http200-tail', 'release:lease-http200-tail'])
  assert.equal(releasePayload?.outcome, 'timeout')
  assert.equal(releasePayload?.error_class, 'timeout')
})

test('FailoverRunner switches away from CRAG 409 principal_identity_drift to a sibling slot sharing the same account without account-wide cooldown', async () => {
  const switchCalls = []
  const cooldowns = []
  const sharedAccountId = '0838af1d-a390-4ac7-87df-f3b91e67bbf5'
  const candidates = {
    'claude_vm:vm-34': {
      vmId: 'vm-34',
      accountId: sharedAccountId,
      nodeKey: 'claude_vm:vm-34',
      selectionReason: 'tier_ranked',
      waitMs: 0,
    },
    'claude_vm:vm-32': {
      vmId: 'vm-32',
      accountId: sharedAccountId,
      nodeKey: 'claude_vm:vm-32',
      selectionReason: 'tier_ranked',
      waitMs: 0,
    },
  }
  const scheduler = {
    resolveCandidateForNode: (node) => candidates[node.node_key] || null,
    bumpInflight() {},
    markSuccess() {},
    markCooldown(sel, info) {
      cooldowns.push({ vmId: sel?.vmId, accountId: sel?.accountId, reason: info?.reason })
    },
  }
  const runtime = {
    async acquireNode() {
      return {
        lease_id: 'lease-drift-1',
        selected_node: { node_type: 'claude_vm', node_id: 'vm-34', node_key: 'claude_vm:vm-34' },
        explain: { affinity: { why: 'tier_ranked' } },
      }
    },
    async switchNode(payload) {
      switchCalls.push(payload)
      return {
        lease_id: 'lease-drift-2',
        selected_node: { node_type: 'claude_vm', node_id: 'vm-32', node_key: 'claude_vm:vm-32' },
        explain: { affinity: { why: 'tier_ranked' } },
      }
    },
    async commitLease() {
      return { ok: true, committed: true }
    },
    async releaseLease() {
      return { ok: true, released: true }
    },
  }
  const runner = new RawFailoverRunner({ scheduler, schedulerRuntime: runtime })
  const res = await runner.run({
    requestId: 'req-principal-drift',
    model: 'claude-sonnet-4-6',
    canonicalBody: { model: 'claude-sonnet-4-6' },
    callAttempt: ({ candidate }) => {
      if (candidate.vmId === 'vm-34') {
        return {
          ok: false,
          status: 409,
          committed: false,
          body: {
            type: 'error',
            error: {
              type: 'principal_identity_drift',
              message:
                'incoming credential account_uuid (0838af1d-a390-4ac7-87df-f3b91e67bbf5) drifted from locked principal (8be755aa-455e-494a-95fc-5e61c5c2c7d9)',
            },
          },
        }
      }
      return {
        ok: true,
        status: 200,
        terminalState: 'verified',
        body: {
          id: 'msg_ok',
          type: 'message',
          role: 'assistant',
          stop_reason: 'end_turn',
          content: [{ type: 'text', text: 'ok' }],
        },
      }
    },
  })
  assert.equal(res.ok, true)
  assert.equal(switchCalls.length, 1)
  assert.deepEqual(switchCalls[0].next_attempt.excludeNodes, ['claude_vm:vm-34'])
  assert.equal(switchCalls[0].failure.http_status, 409)
  assert.equal(switchCalls[0].failure.error_class, 'server5xx')
  assert.equal(switchCalls[0].failure.error_signature, 'principal_identity_drift')
  assert.deepEqual(cooldowns, [])
})

test('P0-2: recoverCredential respects AbortSignal (releases lease immediately) and returns bounded cooldown on non-invalid_grant failure', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-p02-recover-'))
  try {
    const homeDir = path.join(dir, 'cli-home')
    fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
    fs.writeFileSync(
      path.join(homeDir, '.claude', 'credentials.json'),
      JSON.stringify({
        claudeAiOauth: {
          accessToken: 'sk-ant-oat01-expired',
          refreshToken: 'sk-ant-ort01-stuck',
          expiresAt: Date.now() - 60_000,
        },
      }),
    )

    // 1. Client abort while recoverCredential is waiting releases the scheduler lease immediately (real clock).
    const c1 = { ...candidate(1), hasRefresh: true, exec: { vmId: 'vm-1', homeDir } }
    const scheduler1 = new Scheduler([c1, candidate(2)])
    const releases = []
    const baseRt = makeMockFailoverRuntime({ scheduler: scheduler1 })
    const rt = {
      ...baseRt,
      async releaseLease(leaseId, payload) {
        releases.push({ leaseId, payload })
        return baseRt.releaseLease(leaseId, payload)
      },
    }
    const runner1 = new FailoverRunner({ scheduler: scheduler1, schedulerRuntime: rt })
    runner1.recoverCredential = async (_sel, _pol, { signal }) => {
      await new Promise((resolve, reject) => {
        const t = setTimeout(resolve, 2_000)
        t.unref?.()
        signal?.addEventListener(
          'abort',
          () => {
            clearTimeout(t)
            reject(Object.assign(new Error('Request cancelled'), { name: 'AbortError', code: 'ABORT_ERR' }))
          },
          { once: true },
        )
      })
      return _pol
    }
    const ac = new AbortController()
    setTimeout(() => ac.abort(), 35)
    const t0 = Date.now()
    const abortedRes = await runner1.run({
      requestId: 'req-p02-abort',
      model: 'claude-sonnet-4-6',
      signal: ac.signal,
      callAttempt: () => ({
        ok: false,
        status: 401,
        terminalState: 'rejected',
        body: { error: { type: 'authentication_error', message: 'OAuth token has expired' } },
      }),
    })
    const elapsedMs = Date.now() - t0
    assert.equal(abortedRes.status, 499)
    assert.equal(abortedRes.clientCancelled, true)
    assert.ok(elapsedMs < 500, `client abort must exit promptly without hanging 2s (took ${elapsedMs}ms)`)
    assert.equal(releases.length, 1)
    assert.equal(releases[0].payload.outcome, 'aborted')

    // 2. Non-invalid_grant refresh failure returns bounded short cooldown (15-30s) and reports retry_after_sec to switchNode.
    const c2 = { ...candidate(1), hasRefresh: true, exec: { vmId: 'vm-1', homeDir } }
    const scheduler2 = new Scheduler([c2, candidate(2)])
    const switches = []
    const baseRt2 = makeMockFailoverRuntime({ scheduler: scheduler2 })
    const rt2 = {
      ...baseRt2,
      async switchNode(req, opts) {
        switches.push(req)
        return baseRt2.switchNode(req, opts)
      },
    }
    const runner2 = new FailoverRunner({
      scheduler: scheduler2,
      schedulerRuntime: rt2,
      config: { oauth_refresh_failed_cooldown_ms: 20_000 },
    })
    // Point KIN_PANEL_WORKER_BIN to a nonexistent binary so ensureWorkerCredential fails with a non-invalid_grant error.
    const prevBin = process.env.KIN_PANEL_WORKER_BIN
    process.env.KIN_PANEL_WORKER_BIN = path.join(dir, 'nonexistent-kin-worker')
    try {
      const res2 = await runner2.run({
        requestId: 'req-p02-cooldown',
        model: 'claude-sonnet-4-6',
        callAttempt: ({ candidate: selected }) => {
          if (selected.accountId === 'account-1') {
            return {
              ok: false,
              status: 401,
              terminalState: 'rejected',
              body: { error: { type: 'authentication_error', message: 'OAuth token has expired' } },
            }
          }
          return success('OK-2')
        },
      })
      assert.equal(res2.ok, true)
      assert.equal(switches.length, 1)
      assert.ok(
        switches[0].failure.retry_after_sec >= 15 && switches[0].failure.retry_after_sec <= 25,
        `expected bounded retry_after_sec ~20s, got ${switches[0].failure.retry_after_sec}`,
      )
      assert.equal(scheduler2.cooldowns.length, 1)
      assert.equal(scheduler2.cooldowns[0].update.reason, 'oauth_refresh_failed')
      assert.ok(
        scheduler2.cooldowns[0].update.until >= Date.now() + 10_000 &&
          scheduler2.cooldowns[0].update.until <= Date.now() + 30_000,
      )
    } finally {
      if (prevBin === undefined) delete process.env.KIN_PANEL_WORKER_BIN
      else process.env.KIN_PANEL_WORKER_BIN = prevBin
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('FailoverRunner wires credential-free exit_id on switchNode and releaseLease for shared proxy slots', async () => {
  const c1 = {
    ...candidate(1),
    vm: { id: 'vm-1', proxy: { id: 'px-shared', url: 'socks5://alice:topsecret@10.0.0.1:1080' } },
  }
  const c2 = {
    ...candidate(2),
    vm: { id: 'vm-2', proxy: { id: 'px-shared', url: 'socks5://alice:topsecret@10.0.0.1:1080' } },
  }
  const c3 = {
    ...candidate(3),
    vm: { id: 'vm-3', proxy: { url: 'http://bob:p@ssword@10.0.0.9:8080/path?token=xyz' } },
  }
  const scheduler = new Scheduler([c1, c2, c3])
  const switches = []
  const releases = []
  const baseRt = makeMockFailoverRuntime({ scheduler })
  const rt = {
    ...baseRt,
    async switchNode(req, opts) {
      switches.push(req)
      return baseRt.switchNode(req, opts)
    },
    async releaseLease(leaseId, payload) {
      releases.push({ leaseId, payload })
      return baseRt.releaseLease(leaseId, payload)
    },
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime: rt,
    config: { max_accounts_per_request: 3, max_account_switches: 3, max_same_account_retries: 0 },
  })
  const res = await runner.run({
    requestId: 'req-exit-id-wiring',
    model: 'claude-sonnet-4-6',
    callAttempt: () => ({
      ok: false,
      status: 500,
      terminalState: 'rejected',
      body: { error: { type: 'api_error', message: 'upstream transient failure' } },
    }),
  })
  assert.equal(res.ok, false)
  assert.equal(switches.length, 2)
  assert.equal(switches[0].failure.exit_id, 'px-shared')
  assert.equal(switches[1].failure.exit_id, 'px-shared')
  assert.equal(releases.length, 1)
  assert.equal(
    releases[0].payload.exit_id,
    'http://10.0.0.9:8080',
    'proxy_url fallback must strip userinfo, path, and query',
  )
  assert.equal(JSON.stringify({ switches, releases }).includes('topsecret'), false)
  assert.equal(JSON.stringify({ switches, releases }).includes('p@ssword'), false)
})

test('keep_session_home waits for home kernel on 503 runtime_queue_full and 504 runtime_queue_timeout instead of aborting on hop 1', async () => {
  for (const queueFailure of [
    {
      label: '503 runtime_queue_full',
      status: 503,
      body: { type: 'error', error: { code: 'slot_busy', type: 'overloaded_error', message: 'runtime queue is full' } },
    },
    {
      label: '504 runtime_queue_timeout',
      status: 504,
      body: {
        type: 'error',
        error: { code: 'slot_busy', type: 'timeout_error', message: 'runtime queue timeout waiting for slot' },
      },
    },
  ]) {
    let switchCalls = 0
    const homeScheduler = {
      resolveCandidateForNode: () => ({
        vmId: 'vm-home-1',
        accountId: 'account-1',
        nodeKey: 'claude_vm:vm-home-1',
        selectionReason: 'session_hit',
        waitMs: 0,
      }),
      bumpInflight() {},
      markSuccess() {},
      markCooldown() {},
    }
    const homeRuntime = {
      async acquireNode() {
        return {
          lease_id: `lease-home-${queueFailure.status}`,
          selected_node: { node_type: 'claude_vm', node_id: 'vm-home-1', node_key: 'claude_vm:vm-home-1' },
          keep_session_pin: true,
          explain: { affinity: { why: 'session_hit' } },
        }
      },
      async switchNode() {
        switchCalls += 1
        throw new Error(`switchNode must not be called for keep_session_home on ${queueFailure.label}`)
      },
      async commitLease() {},
      async releaseLease() {},
    }
    const runner = new RawFailoverRunner({
      scheduler: homeScheduler,
      schedulerRuntime: homeRuntime,
      config: {
        keep_session_home: true,
        home_slot_busy_retry_ms: 5,
        home_slot_busy_max_wait_ms: 500,
        max_same_account_retries: 0,
        same_account_retry_delay_ms: 0,
      },
    })

    let attempts = 0
    const recovered = await runner.run({
      requestId: `req-home-wait-${queueFailure.status}`,
      stickyKey: 'sess-home-queue',
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      callAttempt: ({ candidate: selected }) => {
        attempts += 1
        assert.equal(selected.vmId, 'vm-home-1', `${queueFailure.label} must stay on home slot`)
        if (attempts === 1) {
          return {
            ok: false,
            status: queueFailure.status,
            upstreamExecutions: 0,
            terminalState: 'rejected',
            body: queueFailure.body,
          }
        }
        return success()
      },
    })
    assert.equal(recovered.ok, true, queueFailure.label)
    assert.equal(attempts, 2, queueFailure.label)
    assert.equal(switchCalls, 0, queueFailure.label)

    const noQueue = await runner.run({
      requestId: `req-home-noqueue-${queueFailure.status}`,
      stickyKey: 'sess-home-queue',
      allowQueue: false,
      canonicalBody: { model: 'claude-sonnet-test' },
      model: 'claude-sonnet-test',
      callAttempt: () => ({
        ok: false,
        status: queueFailure.status,
        upstreamExecutions: 0,
        terminalState: 'rejected',
        body: queueFailure.body,
      }),
    })
    assert.equal(noQueue.ok, false, queueFailure.label)
    assert.equal(noQueue.status, 529, queueFailure.label)
    assert.equal(noQueue.body?.error?.details?.reason, 'session_home_slot_busy', queueFailure.label)
  }
})

test('504 CRAG runtime queue timeout reports runtime_queue_timeout signature to Rust while preserving timeout error_class', async () => {
  const scheduler = new Scheduler([candidate(1), candidate(2)])
  const baseRuntime = makeMockFailoverRuntime({ scheduler })
  const failures = []
  const schedulerRuntime = {
    ...baseRuntime,
    async switchNode(params, opts) {
      failures.push(params.failure)
      return baseRuntime.switchNode(params, opts)
    },
  }
  const runner = new FailoverRunner({ scheduler, schedulerRuntime, config: { same_account_retry_delay_ms: 0 } })
  const result = await runner.run({
    requestId: 'req-504-queue-timeout',
    canonicalBody: { model: 'claude-sonnet-test' },
    model: 'claude-sonnet-test',
    callAttempt: ({ candidate: selected }) =>
      selected.accountId === 'account-1'
        ? {
            ok: false,
            status: 504,
            upstreamExecutions: 0,
            terminalState: 'rejected',
            body: {
              type: 'error',
              error: { code: 'slot_busy', type: 'timeout_error', message: 'runtime queue timeout' },
            },
          }
        : success(),
  })
  assert.equal(result.ok, true)
  assert.equal(failures.length, 1)
  assert.equal(failures[0].http_status, 504)
  assert.equal(failures[0].error_signature, 'runtime_queue_timeout')
  assert.equal(failures[0].error_class, 'timeout')
})
