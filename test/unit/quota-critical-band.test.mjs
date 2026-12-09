import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import { officialMessagesBody } from '../../src/lib/protocol/anthropic-messages.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  SchedulerApiError,
  VIRTUAL_POOL_IDS,
  createSchedulerRuntime,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createFailoverMockSchedulerRuntime, createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import {
  VerifiedQuotaReads,
  estimatePromptTokens,
  estimateRequestRisk,
  DEFAULT_LARGE_COLD_UNCACHED_TOKENS,
  promptEstimateStats,
  resetPromptEstimateStats,
} from '../../src/lib/pool/quota-request-risk.mjs'
import {
  clearCachePrefixSessions,
  confirmCachePrefix,
  peekCachePrefix,
  prepareCachePrefix,
} from '../../src/lib/protocol/cache-prefix.mjs'
import { rewritePoolErrorForClient, mapUpstreamError } from '../../src/lib/core/errors.mjs'
import { evaluateAccount } from '../../src/lib/pool/availability.mjs'
import { listQuotaFromHeaders } from '../../src/lib/pool/quota-window.mjs'

function track(key, body, now) {
  const { body: _sent, ...prefix } = prepareCachePrefix(key, body, now)
  return prefix
}

const pgTest = await openTestDatabase({ prefix: 'quota_band', global: true })
test.after(() => pgTest.close())

function tmpDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'kin-quota-band-'))
}

function quota(extra = {}) {
  return new AccountQuota({
    dataDir: tmpDir(),
    config: {
      quota: {
        safety_ratio: 0.8,
        weekly_safety_ratio: 0.8,
        block_on_5h: true,
        block_on_7d: true,
        critical_band: 0.05,
        large_cold_uncached_tokens: 100000,
        guard_large_cold: true,
        ...extra,
      },
      tiers: {
        default: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
        pro: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
        max: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
      },
    },
  })
}

const smallRisk = {
  estimatedPromptTokens: 800,
  uncachedTokens: 1200,
  cold: true,
  largeCold: false,
}
const largeColdRisk = {
  estimatedPromptTokens: 180000,
  uncachedTokens: 240000,
  cold: true,
  largeCold: true,
}

function setUtil(q, id, { u5 = null, u7 = null } = {}) {
  const headers = {}
  if (u5 != null) {
    headers['anthropic-ratelimit-unified-5h-utilization'] = String(u5)
    headers['anthropic-ratelimit-unified-5h-status'] = 'allowed'
  }
  if (u7 != null) {
    headers['anthropic-ratelimit-unified-7d-utilization'] = String(u7)
    headers['anthropic-ratelimit-unified-7d-status'] = 'allowed'
  }
  q.ingestHeaders(id, headers)
}

test('79% admits a small request and rejects a single large cold with inflight=0', () => {
  const q = quota()
  setUtil(q, 'a', { u5: 0.79 })
  assert.equal(q.canAccept('a', { requestRisk: smallRisk }).ok, true)
  const large = q.canAccept('a', { requestRisk: largeColdRisk })
  assert.equal(large.ok, false)
  assert.equal(large.reason, 'quota_guard_request_too_large')
  assert.equal(q.tryAcquire('a', { requestRisk: largeColdRisk }).reason, 'quota_guard_request_too_large')
  assert.equal(q.inflight.get('a') || 0, 0)
})

test('5h and 7d bands are independent', () => {
  const q = quota()
  setUtil(q, 'five', { u5: 0.79, u7: 0.2 })
  assert.equal(q.canAccept('five', { requestRisk: largeColdRisk }).reason, 'quota_guard_request_too_large')
  assert.equal(q.canAccept('five', { requestRisk: smallRisk }).ok, true)

  setUtil(q, 'seven', { u5: 0.2, u7: 0.78 })
  assert.equal(q.canAccept('seven', { requestRisk: largeColdRisk }).reason, 'quota_guard_request_too_large')
  assert.equal(q.canAccept('seven', { requestRisk: smallRisk }).ok, true)

  setUtil(q, 'open', { u5: 0.5, u7: 0.5 })
  assert.equal(q.canAccept('open', { requestRisk: largeColdRisk }).ok, true)
})

test('past the line plus overshoot still blocks ordinary requests', () => {
  const q = quota()
  setUtil(q, 'line', { u5: 0.8 })
  assert.equal(q.canAccept('line', { requestRisk: smallRisk }).ok, true, 'at the line, inside the 5% overshoot')
  setUtil(q, 'full', { u5: 0.85 })
  assert.equal(q.canAccept('full', { requestRisk: smallRisk }).reason, 'quota_5h_safety')
  setUtil(q, 'over', { u5: 0.99 })
  assert.equal(q.canAccept('over').reason, 'quota_5h_safety')
})

test('failed or cancelled release does not leave a reservation or stale band debt', () => {
  const q = quota()
  setUtil(q, 'rel', { u5: 0.79 })
  assert.equal(q.tryAcquire('rel', { requestRisk: smallRisk }).ok, true)
  assert.equal(q.inflight.get('rel'), 1)
  q.release('rel')
  assert.equal(q.inflight.get('rel'), 0)
  assert.equal(q.staleSettled.get('rel') || 0, 0)
  assert.equal(q.canAccept('rel', { requestRisk: smallRisk }).ok, true)
})

test('out-of-order release preserves the surviving reservation’s draining-band charge', () => {
  const q = quota()
  setUtil(q, 'ordered', { u5: 0.79 })
  const first = q.tryAcquire('ordered', { requestRisk: smallRisk })
  assert(first.ok)
  setUtil(q, 'ordered', { u5: 0.5 })
  const second = q.tryAcquire('ordered', { requestRisk: smallRisk })
  assert(second.ok)
  first.release()
  first.release()
  assert.equal(q.inflight.get('ordered'), 1)
  assert.equal(q.noteBandSettled('ordered', second.token), 0)
  second.release()
  assert.equal(q.inflight.get('ordered'), 0)
})

test('stale reading after an in-band settle blocks the next large request', () => {
  const q = quota()
  setUtil(q, 'stale', { u5: 0.79 })
  assert.equal(q.tryAcquire('stale', { requestRisk: smallRisk }).ok, true)
  q.noteBandSettled('stale')
  q.release('stale')
  assert.equal(q.canAccept('stale', { requestRisk: smallRisk }).ok, true)
  assert.equal(q.canAccept('stale', { requestRisk: largeColdRisk }).reason, 'quota_guard_request_too_large')
  setUtil(q, 'stale', { u5: 0.86 })
  assert.equal(q.canAccept('stale', { requestRisk: smallRisk }).reason, 'quota_5h_safety')
})

test('a same-percent header after settle keeps the stale large-cold block', () => {
  const q = quota()
  setUtil(q, 'lag', { u5: 0.78 })
  assert.equal(q.tryAcquire('lag', { requestRisk: smallRisk }).ok, true)
  q.noteBandSettled('lag')
  q.release('lag')
  setUtil(q, 'lag', { u5: 0.78 })
  assert.equal(q.canAccept('lag', { requestRisk: largeColdRisk }).reason, 'quota_guard_request_too_large')
})

test('official usage refresh clears stale band debt', () => {
  const q = quota()
  setUtil(q, 'off', { u5: 0.79 })
  assert.equal(q.tryAcquire('off', { requestRisk: smallRisk }).ok, true)
  q.noteBandSettled('off')
  q.release('off')
  q.ingestOAuthUsage('off', {
    ok: true,
    limits_present: true,
    five_hour: { utilization: 0.79, status: 'allowed' },
    seven_day: { utilization: 0.2, status: 'allowed' },
    interpretations: { official: { five_hour: { utilization: 0.79, status: 'allowed' } } },
  })
  assert.equal(q.staleSettled.get('off') || 0, 0)
})

function schedulerProject() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-quota-sched-'))
  const vms = path.join(root, 'vms')
  fs.mkdirSync(vms, { recursive: true })
  const write = (id, accountId) => {
    const vm = {
      id,
      name: id,
      status: 'running',
      schedulable: true,
      proxy_cli_enabled: true,
      proxy: { id: `proxy-${id}`, url: `socks5h://127.0.0.1:${id === 'vm-01' ? 10001 : 10002}` },
      runtime: { worker_socket: path.join(vms, id, 'run', 'worker.sock') },
      policy: { maxConcurrency: 2, concurrencyOverride: true, weight: 1, priority: 0 },
      claude: {
        account_uuid: accountId,
        account_tier: 'pro',
        access_token: `access-${accountId}`,
        refresh_token: `refresh-${accountId}`,
        expires_at: Math.floor(Date.now() / 1000) + 3600,
      },
    }
    fs.writeFileSync(path.join(vms, `${id}.json`), JSON.stringify(vm))
  }
  write('vm-01', 'account-1')
  write('vm-02', 'account-2')
  fs.writeFileSync(path.join(vms, 'active.json'), JSON.stringify({ active_vm: 'vm-01' }))
  return root
}

class RuntimeRepo {
  constructor(accounts = null) {
    this.accounts = accounts
  }
  schedulingSnapshot(ids) {
    return new Map(
      ids.map((id) => [
        id,
        {
          state: this.get(id),
          account: this.accounts?.get(id) ? { status: 'active', schedulable: true, ...this.accounts.get(id) } : null,
        },
      ]),
    )
  }
  writeHeartbeat(input) {
    this.upsert(input)
  }
  states = new Map()
  get(id) {
    return this.states.get(id) || null
  }
  clearExpired() {}
  upsert(state) {
    const next = { ...(this.states.get(state.account_id) || {}), ...state }
    this.states.set(state.account_id, next)
    return next
  }
}

test('scheduler switches using requestRisk on the quotaRequest body estimate', async (t) => {
  const root = schedulerProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const accountQuota = quota()
  setUtil(accountQuota, 'account-1', { u5: 0.79 })
  setUtil(accountQuota, 'account-2', { u5: 0.2 })
  const orig = accountQuota.canAccept.bind(accountQuota)
  accountQuota.canAccept = (id, opts = {}) => orig(id, { ...opts, requestRisk: largeColdRisk })
  const origAcq = accountQuota.tryAcquire.bind(accountQuota)
  accountQuota.tryAcquire = (id, opts = {}) => origAcq(id, { ...opts, requestRisk: largeColdRisk })
  const quotaRequest = { body: { messages: [{ role: 'user', content: 'x' }] } }
  assert.equal(accountQuota.canAccept('account-1', { quotaRequest }).reason, 'quota_guard_request_too_large')
  assert.equal(accountQuota.canAccept('account-2', { quotaRequest }).ok, true)

  const pool = new PoolScheduler({
    projectRoot: root,
    runtimeRepo: new RuntimeRepo(accountQuota.repo),
    accountQuota,
    schedulerRuntime: createMockSchedulerRuntime({
      projectRoot: root,
      listNodes: () =>
        [
          { id: 'vm-01', accountId: 'account-1' },
          { id: 'vm-02', accountId: 'account-2' },
        ]
          .filter((entry) => accountQuota.canAccept(entry.accountId, { quotaRequest }).ok)
          .map((entry) => `claude_vm:${entry.id}`),
    }),
    workerHealth: async () => ({ ok: true, credential: { generation: 1, has_access: true } }),
    config: { fallback_wait_timeout_ms: 5 },
  })
  const selected = await pool.selectAndReserve({
    model: 'claude-sonnet-4-5',
    allowWait: false,
    quotaRequest,
  })
  assert.equal(selected.ok, true)
  assert.equal(selected.accountId, 'account-2')
  assert.equal(selected.quotaRequest, quotaRequest)
  selected.release()
})

test('all in-band accounts yield quota_guard_request_too_large', async (t) => {
  const root = schedulerProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const accountQuota = quota()
  setUtil(accountQuota, 'account-1', { u5: 0.79 })
  setUtil(accountQuota, 'account-2', { u5: 0.77 })
  const orig = accountQuota.canAccept.bind(accountQuota)
  accountQuota.canAccept = (id, opts = {}) => orig(id, { ...opts, requestRisk: largeColdRisk })
  const quotaRequest = { body: { messages: [{ role: 'user', content: 'x' }] } }
  assert.equal(accountQuota.canAccept('account-1', { quotaRequest }).reason, 'quota_guard_request_too_large')
  assert.equal(accountQuota.canAccept('account-2', { quotaRequest }).reason, 'quota_guard_request_too_large')

  const pool = new PoolScheduler({
    projectRoot: root,
    runtimeRepo: new RuntimeRepo(accountQuota.repo),
    accountQuota,
    schedulerRuntime: createMockSchedulerRuntime({
      projectRoot: root,
      listNodes: () => [],
      exhaustedError: () =>
        new SchedulerApiError({
          status: 429,
          code: 'quota_guard_request_too_large',
          message: 'Request exceeds remaining quota band',
        }),
    }),
    workerHealth: async () => ({ ok: true, credential: { generation: 1, has_access: true } }),
    config: { fallback_wait_timeout_ms: 5 },
  })
  const selected = await pool.selectAndReserve({
    model: 'claude-sonnet-4-5',
    allowWait: false,
    quotaRequest,
  })
  assert.equal(selected.ok, false)
  assert.equal(selected.reason, 'quota_guard_request_too_large')
  const scheduler = {
    selectAndReserve: async () => selected,
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
    config: { total_retry_deadline_ms: 50, fallback_wait_timeout_ms: 5 },
  })
  const result = await runner.runOnce({
    requestId: 'r1',
    canonicalBody: { model: 'claude-sonnet-4-5', messages: [] },
    model: 'claude-sonnet-4-5',
    callAttempt: async () => {
      throw new Error('must not hop')
    },
  })
  assert.equal(result.status, 429)
  assert.equal(result.body.error.code, 'quota_guard_request_too_large')
})

test('peek does not record; unconfirmed attempts stay cold', () => {
  clearCachePrefixSessions()
  const body1 = { tools: [], system: 's', messages: [{ role: 'user', content: 'u1' }] }
  const body2 = {
    tools: [],
    system: 's',
    messages: [
      { role: 'user', content: 'u1' },
      { role: 'assistant', content: 'a1' },
      { role: 'user', content: 'u2' },
    ],
  }
  assert.equal(peekCachePrefix('acc:s', body1, 0).turn, 1)
  assert.equal(peekCachePrefix('acc:s', body1, 0).confirmed, false)
  assert.deepEqual(track('acc:s', body1, 0), { turn: 1, break: null })
  const peeked = peekCachePrefix('acc:s', body2, 1)
  assert.equal(peeked.turn, 2)
  assert.equal(peeked.confirmed, false)
  assert.equal(peeked.break, null)
  const risk = estimateRequestRisk(body2, { accountId: 'acc', sessionId: 's', now: 1, threshold: 100 })
  assert.equal(risk.cold, true)
  assert.equal(risk.coldReason, 'unconfirmed')
  assert.equal(confirmCachePrefix('acc:s', 1), true)
  const warm = estimateRequestRisk(body2, { accountId: 'acc', sessionId: 's', now: 1, threshold: 100 })
  assert.equal(warm.cold, false)
  assert.equal(warm.coldReason, 'warm')
})

test('token estimate counts a long prompt as large cold on first turn', () => {
  clearCachePrefixSessions()
  const body = {
    model: 'claude-opus-4-5',
    max_tokens: 64000,
    messages: [{ role: 'user', content: 'word '.repeat(80000) }],
  }
  const prompt = estimatePromptTokens(body)
  assert.ok(prompt > 50000, `prompt ${prompt}`)
  const risk = estimateRequestRisk(body, { accountId: 'a', sessionId: 's' })
  assert.equal(risk.cold, true)
  assert.ok(risk.uncachedTokens >= DEFAULT_LARGE_COLD_UNCACHED_TOKENS)
  assert.equal(risk.largeCold, true)
})

test('output ceiling does not make a short prompt large in the critical band', () => {
  clearCachePrefixSessions()
  const account = 'band'
  const session = 'sess-demo'
  const system = [{ type: 'text', text: 'You are Claude Code.' }]
  const history = [
    { role: 'user', content: 'read src/app.ts and fix the failing test' },
    { role: 'assistant', content: 'Done. The test now passes.' },
  ]
  const turn = (n) => ({
    model: 'claude-opus-5-5',
    max_tokens: 128000,
    system,
    messages: [...history.slice(0, n), { role: 'user', content: `follow-up ${n}` }],
  })
  const key = `${account}:${session}`
  track(key, turn(0))
  assert.equal(confirmCachePrefix(key), true)
  track(key, turn(2))
  assert.equal(confirmCachePrefix(key), true)

  const warm = estimateRequestRisk(turn(2), { accountId: account, sessionId: session })
  assert.equal(warm.cold, false)
  assert.equal(warm.coldReason, 'warm')
  assert.equal(warm.maxTokens, 128000)
  assert.ok(warm.uncachedTokens < 1000, `warm uncached ${warm.uncachedTokens}`)
  assert.equal(warm.largeCold, false)

  const fresh = estimateRequestRisk(turn(0), { accountId: account, sessionId: 'sess-new' })
  assert.equal(fresh.cold, true)
  assert.equal(fresh.coldReason, 'first_turn')
  assert.equal(fresh.maxTokens, 128000)
  assert.ok(fresh.uncachedTokens < 1000, `fresh uncached ${fresh.uncachedTokens}`)
  assert.equal(fresh.largeCold, false)

  const filled = officialMessagesBody({
    model: 'claude-opus-5-5',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(filled.max_tokens, 128000)
  const omitted = estimateRequestRisk(filled, { accountId: account, sessionId: 'sess-omit' })
  assert.equal(omitted.largeCold, false)
  assert.ok(omitted.uncachedTokens < DEFAULT_LARGE_COLD_UNCACHED_TOKENS)

  const q = quota()
  setUtil(q, account, { u5: 0.79 })
  const warmReq = { body: turn(2), sessionId: session }
  assert.equal(q.canAccept(account, { quotaRequest: warmReq }).ok, true)
  assert.equal(q.tryAcquire(account, { quotaRequest: warmReq }).ok, true)
  q.noteBandSettled(account)
  q.release(account)
  assert.equal(q.staleSettled.get(account), 1)
  assert.equal(q.canAccept(account, { quotaRequest: warmReq }).ok, true)
  assert.equal(q.canAccept(account, { quotaRequest: { body: turn(0), sessionId: 'sess-new' } }).ok, true)

  const huge = {
    model: 'claude-opus-5-5',
    max_tokens: 128000,
    messages: [{ role: 'user', content: 'word '.repeat(80000) }],
  }
  assert.equal(estimateRequestRisk(huge, { accountId: account, sessionId: 'sess-huge' }).largeCold, true)
  assert.equal(
    q.canAccept(account, { quotaRequest: { body: huge, sessionId: 'sess-huge' } }).reason,
    'quota_guard_request_too_large',
  )
})

test('quota prediction respects caller cache ownership when switching away from image optimization', () => {
  clearCachePrefixSessions()
  const history = {
    messages: Array.from({ length: 5 }, (_, i) => ({
      role: 'user',
      content: [
        { type: 'text', text: `shot ${i}` },
        { type: 'image', source: { type: 'base64', media_type: 'image/png', data: `image-${i}` } },
      ],
    })),
  }
  prepareCachePrefix('images:s', history, 0)
  const dropped = structuredClone(history)
  dropped.messages[0].content.pop()
  assert.ok(prepareCachePrefix('images:s', dropped, 1).image_floor > 0)
  confirmCachePrefix('images:s', 1)
  dropped.messages.at(-1).content.at(-1).cache_control = { type: 'ephemeral', ttl: '1h' }
  assert.equal(estimateRequestRisk(dropped, { accountId: 'images', sessionId: 's', now: 2 }).cold, false)
  // Caller policy sends all remaining images, so the old trimmed prefix is cold.
  const risk = estimateRequestRisk(dropped, {
    accountId: 'images',
    sessionId: 's',
    now: 2,
    quotaRequest: { preserveMessageCache: true },
  })
  const actual = prepareCachePrefix('images:s', dropped, 2, { preserveMessageCache: true })
  assert.equal(risk.coldReason, 'prefix_break')
  assert.equal(risk.cold, !!actual.break)
})

test('stale band still blocks a warm turn whose new user text is itself large', () => {
  clearCachePrefixSessions()
  const base = {
    model: 'claude-opus-5-5',
    max_tokens: 128000,
    messages: [{ role: 'user', content: 'short' }],
  }
  track('band:sess', base)
  assert.equal(confirmCachePrefix('band:sess'), true)
  const extended = {
    ...base,
    messages: [
      { role: 'user', content: 'short' },
      { role: 'assistant', content: 'ok' },
      { role: 'user', content: 'word '.repeat(80000) },
    ],
  }
  const risk = estimateRequestRisk(extended, { accountId: 'band', sessionId: 'sess' })
  assert.equal(risk.cold, false)
  assert.equal(risk.largeCold, false)
  assert.ok(risk.uncachedTokens >= DEFAULT_LARGE_COLD_UNCACHED_TOKENS)
  const q = quota()
  setUtil(q, 'band', { u5: 0.79 })
  const quotaRequest = { body: extended, sessionId: 'sess' }
  assert.equal(q.canAccept('band', { quotaRequest }).ok, true)
  assert.equal(q.tryAcquire('band', { quotaRequest }).ok, true)
  q.noteBandSettled('band')
  q.release('band')
  assert.equal(q.canAccept('band', { quotaRequest }).reason, 'quota_guard_request_too_large')
})

test('quota_guard_request_too_large stays a 429 and is not rewritten to pool_unavailable', () => {
  const mapped = mapUpstreamError(429, {
    error: { type: 'rate_limit_error', code: 'quota_guard_request_too_large', message: '临近额度闸线' },
  })
  assert.equal(mapped.status, 429)
  assert.equal(mapped.body.error.code, 'quota_guard_request_too_large')
  const rewritten = rewritePoolErrorForClient(mapped, mapped.body)
  assert.equal(rewritten.status, 429)
  assert.equal(rewritten.body.error.code, 'quota_guard_request_too_large')
})

test('prompt estimate is skipped below the band and walked once for in-band accounts', () => {
  resetPromptEstimateStats()
  const q = quota()
  setUtil(q, 'low', { u5: 0.5, u7: 0.2 })
  setUtil(q, 'band-a', { u5: 0.79 })
  setUtil(q, 'band-b', { u5: 0.76 })
  const body = {
    model: 'claude-opus-4-5',
    max_tokens: 1024,
    messages: [{ role: 'user', content: 'word '.repeat(200) }],
    tools: [{ name: 'Read', description: 'read a file', input_schema: { type: 'object' } }],
  }
  const quotaRequest = { body, sessionId: 'sess-1' }
  assert.equal(q.canAccept('low', { quotaRequest }).ok, true)
  assert.equal(promptEstimateStats.misses, 0)
  q.canAccept('band-a', { quotaRequest })
  q.canAccept('band-b', { quotaRequest })
  q.tryAcquire('band-a', { quotaRequest })
  assert.equal(promptEstimateStats.misses, 1)
  q.release('band-a')
})

test('admission and the panel agree near the gate (vm-10: pro, 7d 90% of a 95% line)', () => {
  const tier = { limit_5h: 0.95, limit_7d: 0.95, max_concurrency: 2 }
  const q = new AccountQuota({
    dataDir: tmpDir(),
    config: {
      quota: { block_on_5h: true, block_on_7d: true, critical_band: 0.05, gate_overshoot: 0.05 },
      tiers: { default: tier, pro: tier, max: tier },
    },
  })
  const panel = (u7) => {
    q.ingestHeaders('vm10', {
      'anthropic-ratelimit-unified-5h-utilization': '0.12',
      'anthropic-ratelimit-unified-5h-status': 'allowed',
      'anthropic-ratelimit-unified-7d-utilization': String(u7),
      'anthropic-ratelimit-unified-7d-status': 'allowed_warning',
    })
    const acc = q.repo.get('vm10')
    const now = Date.now()
    return evaluateAccount({
      vm: { id: 'vm-10', schedulable: true },
      account: acc,
      hasToken: true,
      hasRefresh: true,
      schedulable: true,
      lastProbe: { ok: true, source: 'official-cc-usage', at: new Date(now).toISOString() },
      quota: listQuotaFromHeaders(acc.unified, { now }),
      policy: q.policyFor(acc),
      now,
    })
  }

  const near = panel(0.9)
  assert.equal(near.key, 'drain', 'the console must not paint this as 可用')
  assert.equal(near.accept, true)
  assert.equal(q.canAccept('vm10', { requestRisk: smallRisk }).ok, true)
  q.inflight.set('vm10', 1)
  assert.equal(q.canAccept('vm10', { requestRisk: smallRisk }).reason, 'quota_band_inflight')
  q.inflight.set('vm10', 0)

  const open = panel(0.5)
  assert.equal(open.key, 'ok')
  assert.equal(q.canAccept('vm10', { requestRisk: largeColdRisk }).ok, true)

  const gated = panel(1)
  assert.equal(gated.accept, false)
  assert.equal(q.canAccept('vm10', { requestRisk: smallRisk }).ok, false)
})

const readOrderingBody = {
  model: 'claude-opus-test',
  messages: [
    { role: 'user', content: 'a'.repeat(1500) },
    { role: 'assistant', content: 'tail' },
  ],
}
const readOrderingQuota = { large_cold_uncached_tokens: 100 }
const readOrderingHit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
const readOrderingMiss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }

function readOrderingRisk(verifiedReads, request, now, { accountId = 'acct', readScope = request.readScope } = {}) {
  return estimateRequestRisk(readOrderingBody, {
    accountId,
    sessionId: 'quota-ordering-new-outbound-session',
    threshold: 100,
    now,
    quotaRequest: { ...request, readScope, verifiedReads },
  })
}

test('verified-read: a miss that started later keeps an older, later-finishing hit from restoring stale evidence', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 1000 }
  verifiedReads.remember(request, 'acct', readOrderingHit, readOrderingQuota, 1050)
  assert.equal(readOrderingRisk(verifiedReads, request, 1100).coldReason, 'verified_cache_read')

  verifiedReads.remember({ ...request, startedAt: 2100 }, 'acct', readOrderingMiss, readOrderingQuota, 2150)
  assert.equal(readOrderingRisk(verifiedReads, request, 2200).largeCold, true)
  verifiedReads.remember({ ...request, startedAt: 2000 }, 'acct', readOrderingHit, readOrderingQuota, 2250)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2300).largeCold,
    true,
    'an older hit must not undo the newer miss',
  )

  verifiedReads.remember({ ...request, startedAt: 2400 }, 'acct', readOrderingHit, readOrderingQuota, 2450)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2500).coldReason,
    'verified_cache_read',
    'a newer hit restores it',
  )
})

test('verified-read: a miss wins a startedAt tie in either completion order', () => {
  for (const completions of [
    [readOrderingMiss, readOrderingHit],
    [readOrderingHit, readOrderingMiss],
  ]) {
    const verifiedReads = new VerifiedQuotaReads()
    const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 2000 }
    verifiedReads.remember(request, 'acct', completions[0], readOrderingQuota, 2100)
    verifiedReads.remember(request, 'acct', completions[1], readOrderingQuota, 2200)
    assert.equal(verifiedReads.uncachedTokens({ ...request, body: readOrderingBody }, 'acct', 2300), null)
    verifiedReads.remember({ ...request, startedAt: 2400 }, 'acct', readOrderingHit, readOrderingQuota, 2450)
    assert.notEqual(verifiedReads.uncachedTokens({ ...request, body: readOrderingBody }, 'acct', 2500), null)
  }
})

test('verified-read: miss watermarks stay scoped to caller and account, and a request past its lifetime stays dead', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 2000 }
  verifiedReads.remember(request, 'acct', readOrderingMiss, readOrderingQuota, 2050)
  verifiedReads.remember(
    { ...request, startedAt: 1000, readScope: 'other-scope' },
    'acct',
    readOrderingHit,
    readOrderingQuota,
    2100,
  )
  verifiedReads.remember({ ...request, startedAt: 1000 }, 'other-acct', readOrderingHit, readOrderingQuota, 2100)
  assert.equal(readOrderingRisk(verifiedReads, request, 2150).largeCold, true)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2150, { readScope: 'other-scope' }).coldReason,
    'verified_cache_read',
  )
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2150, { accountId: 'other-acct' }).coldReason,
    'verified_cache_read',
  )

  // A late hit dispatched at 1900 is past its own five-minute lifetime by 302000 and must not be stored;
  // a hit dispatched after the miss is usable again, and expires five minutes after its own dispatch.
  verifiedReads.remember({ ...request, startedAt: 1900 }, 'acct', readOrderingHit, readOrderingQuota, 302000)
  assert.equal(readOrderingRisk(verifiedReads, request, 302000).largeCold, true)
  verifiedReads.remember({ ...request, startedAt: 302100 }, 'acct', readOrderingHit, readOrderingQuota, 302150)
  assert.equal(readOrderingRisk(verifiedReads, request, 302200).coldReason, 'verified_cache_read')
  assert.equal(readOrderingRisk(verifiedReads, request, 602100).largeCold, true)
})

test('verified-read: a hit that completes after its own five-minute lifetime is dropped, not cached forever', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 1000 }
  // No miss watermark exists here, so this reaches the lifetime check itself (a non-positive ttl would mean
  // "never expires" to the LRU).
  verifiedReads.remember(request, 'acct', readOrderingHit, readOrderingQuota, 301500)
  assert.equal(verifiedReads.uncachedTokens(request, 'acct', 301600), null)
  assert.equal(verifiedReads.uncachedTokens(request, 'acct', 1_000_000), null)
})

test('verified-read: a flood of misses neither evicts warm evidence nor grows the watermarks without bound', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const warm = { body: readOrderingBody, readScope: 'warm-scope', startedAt: 1000 }
  verifiedReads.remember(warm, 'acct', readOrderingHit, readOrderingQuota, 1050)
  const first = { body: readOrderingBody, readScope: 'flood-0', startedAt: 2000 }
  verifiedReads.remember(first, 'acct', readOrderingMiss, readOrderingQuota, 2050)
  // More distinct sessions than the evidence LRU holds (8192) and than the watermark cap (4096).
  for (let i = 1; i < 9000; i++) {
    verifiedReads.remember({ ...first, readScope: `flood-${i}` }, 'acct', readOrderingMiss, readOrderingQuota, 2050)
  }
  assert.equal(readOrderingRisk(verifiedReads, warm, 2100).coldReason, 'verified_cache_read', 'warm evidence survives')
  // The newest watermark is still enforced; the oldest was dropped to honour the cap (a late hit there is accepted).
  verifiedReads.remember(
    { ...first, readScope: 'flood-8999', startedAt: 1500 },
    'acct',
    readOrderingHit,
    readOrderingQuota,
    2200,
  )
  assert.equal(readOrderingRisk(verifiedReads, first, 2300, { readScope: 'flood-8999' }).largeCold, true)
  verifiedReads.remember({ ...first, startedAt: 1500 }, 'acct', readOrderingHit, readOrderingQuota, 2200)
  assert.equal(readOrderingRisk(verifiedReads, first, 2300).coldReason, 'verified_cache_read')
})

function resolveSchedulerBin() {
  const candidates = [
    process.env.KIN_SCHEDULER_BIN,
    path.resolve(process.cwd(), 'bin/kin-scheduler'),
    path.resolve(process.cwd(), 'scheduler/target/release/kin-scheduler'),
    path.resolve(process.cwd(), 'scheduler/target/debug/kin-scheduler'),
    '/tmp/vm2api-sched-m3-target/release/kin-scheduler',
  ].filter(Boolean)
  for (const p of candidates) if (fs.existsSync(p)) return p
  throw new Error(`kin-scheduler binary not found in candidates: ${candidates.join(', ')}`)
}

async function bootQuotaRuntime(t, { vms, routing, accounts = {} }) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-band-rt-'))
  const db = pgTest.db
  const state = { vms, routing }
  const accountQuota = {
    repo: { get: (id) => accounts[id] || null, list: () => Object.values(accounts) },
    snapshot: () => ({ accounts: Object.values(accounts) }),
  }
  const rt = createSchedulerRuntime({
    getDb: () => db,
    getVms: () => state.vms,
    getRoutingConfig: () => state.routing,
    accountQuota,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: resolveSchedulerBin(),
      dataDir: tmp,
      socketPath: path.join(tmp, 'sched.sock'),
      tokenPath: path.join(tmp, 'sched.token'),
      capFile: path.join(tmp, 'sched.cap.json'),
    },
  })
  t.after(async () => {
    await rt.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  await rt.start({ waitMs: 5_000, startLoops: false })
  await rt.pushTelemetryNow()
  return { rt, state }
}

function makeRuntimeVm(id, { priority = 8, maxConcurrency = 2 } = {}) {
  return {
    id,
    name: id,
    kind: 'claude',
    status: 'running',
    schedulable: true,
    claude: { account_uuid: `acct-${id}`, account_tier: 'pro', account_tier_source: 'profile' },
    policy: { priority, weight: 10, max_concurrency: maxConcurrency, session_slots: maxConcurrency },
  }
}

test('SchedulerRuntime enforces quota.guard_large_cold in GATE_DRAINING and returns 429 when sole node is in band', async (t) => {
  clearCachePrefixSessions()
  const routing = {
    quota: {
      safety_ratio: 0.8,
      weekly_safety_ratio: 0.8,
      block_on_5h: true,
      block_on_7d: true,
      critical_band: 0.05,
      gate_overshoot: 0.05,
      large_cold_uncached_tokens: 100000,
      guard_large_cold: true,
    },
    tiers: {
      default: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
      pro: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 2 },
    },
  }
  const bandAccount = {
    account_id: 'acct-vm-band',
    unified: {
      account_tier: 'pro',
      headers: {
        '5h': { utilization: 0.79, status: 'allowed', reset: null },
        '7d': { utilization: 0.2, status: 'allowed', reset: null },
      },
    },
  }
  const openAccount = {
    account_id: 'acct-vm-open',
    unified: {
      account_tier: 'pro',
      headers: {
        '5h': { utilization: 0.2, status: 'allowed', reset: null },
        '7d': { utilization: 0.2, status: 'allowed', reset: null },
      },
    },
  }
  const hugeBody = {
    model: 'claude-opus-4-6',
    max_tokens: 1024,
    messages: [{ role: 'user', content: 'word '.repeat(90000) }],
  }

  // 1. Sole node in draining band rejects large cold with 429 quota_guard_request_too_large,
  // while admitting small requests and respecting guard_large_cold: false.
  const { rt: soleRt, state: soleState } = await bootQuotaRuntime(t, {
    vms: [makeRuntimeVm('vm-band', { priority: 10 })],
    routing: structuredClone(routing),
    accounts: { 'acct-vm-band': bandAccount },
  })

  const smallLease = await soleRt.acquireNode({
    requestId: 'band-small-1',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: 'sess-band-small',
    quotaRequest: {
      body: { model: 'claude-opus-4-6', messages: [{ role: 'user', content: 'hi' }] },
      sessionId: 'sess-band-small',
    },
  })
  assert.equal(smallLease.selected_node.node_id, 'vm-band')
  await soleRt.releaseLease(smallLease.lease_id, 'ok')

  const explained = await soleRt.explainDispatch({
    requestId: 'band-explain-large',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: 'sess-band-large',
    quotaRequest: { body: hugeBody, sessionId: 'sess-band-large' },
  })
  assert.equal(explained.ok, false)
  assert.equal(explained.error_code, 'quota_guard_request_too_large')

  await assert.rejects(
    () =>
      soleRt.acquireNode({
        requestId: 'band-large-1',
        originPoolId: VIRTUAL_POOL_IDS.claude,
        model: 'claude-opus-4-6',
        sessionId: 'sess-band-large',
        quotaRequest: { body: hugeBody, sessionId: 'sess-band-large' },
      }),
    (err) => err instanceof SchedulerApiError && err.status === 429 && err.code === 'quota_guard_request_too_large',
  )

  soleState.routing.quota.guard_large_cold = false
  const disabledGuardLease = await soleRt.acquireNode({
    requestId: 'band-large-off',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: 'sess-band-large-off',
    quotaRequest: { body: hugeBody, sessionId: 'sess-band-large-off' },
  })
  assert.equal(disabledGuardLease.selected_node.node_id, 'vm-band')
  await soleRt.releaseLease(disabledGuardLease.lease_id, 'ok')

  // 2. When an open lower-priority sibling exists, large cold spills cleanly to the open node.
  const { rt: multiRt } = await bootQuotaRuntime(t, {
    vms: [makeRuntimeVm('vm-band', { priority: 10 }), makeRuntimeVm('vm-open', { priority: 5 })],
    routing: structuredClone(routing),
    accounts: { 'acct-vm-band': bandAccount, 'acct-vm-open': openAccount },
  })
  const openLease = await multiRt.acquireNode({
    requestId: 'band-multi-large',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: 'sess-band-multi',
    quotaRequest: { body: hugeBody, sessionId: 'sess-band-multi' },
  })
  assert.equal(openLease.selected_node.node_id, 'vm-open')
  await multiRt.releaseLease(openLease.lease_id, 'ok')
})

test('SchedulerRuntime forwards pool.session_affinity_first to keep or move sticky pin on spillover commit', async (t) => {
  const routing = { pool: { session_affinity_first: false } }
  const { rt, state } = await bootQuotaRuntime(t, {
    vms: [
      makeRuntimeVm('vm-1', { priority: 10, maxConcurrency: 1 }),
      makeRuntimeVm('vm-2', { priority: 5, maxConcurrency: 2 }),
    ],
    routing,
  })
  const sid = '88888888-8888-4888-8888-888888888801'

  const t1 = await rt.acquireNode({
    requestId: 'aff-1',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: sid,
  })
  assert.equal(t1.selected_node.node_id, 'vm-1')
  await rt.commitLease(t1.lease_id)
  await rt.releaseLease(t1.lease_id, 'ok')

  const hold1 = await rt.acquireNode({
    requestId: 'aff-hold-1',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: '88888888-8888-4888-8888-888888888802',
    allowedNodeKeys: ['claude_vm:vm-1'],
  })
  assert.equal(hold1.selected_node.node_id, 'vm-1')

  // With session_affinity_first=false, committing on stood_in spillover preserves original pin on vm-1.
  const spillFalse = await rt.acquireNode({
    requestId: 'aff-spill-false',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: sid,
  })
  assert.equal(spillFalse.selected_node.node_id, 'vm-2')
  assert.equal(spillFalse.stood_in, true)
  assert.equal(spillFalse._request.session_affinity_first, false)
  await rt.commitLease(spillFalse.lease_id)
  await rt.releaseLease(spillFalse.lease_id, 'ok')
  await rt.releaseLease(hold1.lease_id, 'ok')

  const backHome = await rt.acquireNode({
    requestId: 'aff-back-home',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: sid,
  })
  assert.equal(backHome.selected_node.node_id, 'vm-1')
  assert.equal(backHome.stood_in, false)
  await rt.releaseLease(backHome.lease_id, 'ok')

  // With session_affinity_first=true (or omitted default), committing on spillover moves pin to vm-2.
  delete state.routing.pool.session_affinity_first
  const hold2 = await rt.acquireNode({
    requestId: 'aff-hold-2',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: '88888888-8888-4888-8888-888888888803',
    allowedNodeKeys: ['claude_vm:vm-1'],
  })
  assert.equal(hold2.selected_node.node_id, 'vm-1')

  const spillDefaultTrue = await rt.acquireNode({
    requestId: 'aff-spill-true',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: sid,
  })
  assert.equal(spillDefaultTrue.selected_node.node_id, 'vm-2')
  assert.equal(spillDefaultTrue.stood_in, true)
  assert.equal(spillDefaultTrue._request.session_affinity_first, true)
  await rt.commitLease(spillDefaultTrue.lease_id)
  await rt.releaseLease(spillDefaultTrue.lease_id, 'ok')
  await rt.releaseLease(hold2.lease_id, 'ok')

  const followedHome = await rt.acquireNode({
    requestId: 'aff-followed-home',
    originPoolId: VIRTUAL_POOL_IDS.claude,
    model: 'claude-opus-4-6',
    sessionId: sid,
  })
  assert.equal(followedHome.selected_node.node_id, 'vm-2')
  assert.equal(followedHome.explain?.affinity?.why, 'session_hit')
  await rt.releaseLease(followedHome.lease_id, 'ok')
})

test('verified-read fallback checks the exact prefix, uncached suffix, scope and lifetime', () => {
  const quota = { large_cold_uncached_tokens: 100 }
  const verifiedReads = new VerifiedQuotaReads()
  const first = {
    model: 'claude-opus-test',
    system: 'system',
    tools: [{ name: 'local', input_schema: { type: 'object' } }],
    messages: [
      { role: 'user', content: 'a'.repeat(1500) },
      { role: 'assistant', content: 'old tail' },
    ],
  }
  const request = { body: first, readScope: 'caller-scope', verifiedReads, startedAt: 1000 }
  const usage = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
  const warm = {
    ...first,
    messages: [first.messages[0], { role: 'assistant', content: 'edited tail' }, { role: 'user', content: 'ok' }],
  }
  const risk = (body, options = {}, now = 1100) =>
    estimateRequestRisk(body, {
      accountId: 'acct',
      sessionId: 'quota-test-pending',
      threshold: 100,
      now,
      quotaRequest: { ...request, body, ...options },
    })
  verifiedReads.remember(request, 'acct', usage, quota, 1050)
  assert.equal(risk(warm).coldReason, 'verified_cache_read')
  assert.equal(risk({ ...warm, system: 'changed' }).largeCold, true)
  assert.equal(risk({ ...warm, tools: [] }).largeCold, true)
  assert.equal(
    risk({ ...warm, messages: [{ role: 'user', content: 'b'.repeat(1500) }, ...warm.messages.slice(1)] }).largeCold,
    true,
  )
  assert.equal(
    risk({
      ...warm,
      messages: [...warm.messages, { role: 'assistant', content: 'x'.repeat(500) }, { role: 'user', content: 'ok' }],
    }).largeCold,
    true,
  )
  assert.equal(risk(warm, { readScope: 'new-session' }).largeCold, true)
  assert.equal(risk(warm, {}, 301000).largeCold, true)
  const next = { ...request, startedAt: 302000 }
  verifiedReads.remember(next, 'acct', usage, quota, 302050)
  verifiedReads.remember(request, 'acct', null, quota, 302060)
  assert.equal(risk(warm, {}, 302100).coldReason, 'verified_cache_read')
  verifiedReads.remember(
    { ...next, startedAt: 302200 },
    'acct',
    { ...usage, cache_read_input_tokens: 0 },
    quota,
    302250,
  )
  assert.equal(risk(warm, {}, 302300).largeCold, true)
})
