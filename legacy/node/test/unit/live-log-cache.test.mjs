import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import { EntityCache, OWNER_KEYS_PREFIX } from '../../src/lib/cache/entity-cache.mjs'
import {
  BillingCache,
  ConcurrencyCache,
  DashboardCache,
  LiveLogCache,
  MultiTierCacheClient,
  closeCacheRuntime,
  initCacheRuntime,
} from '../../src/lib/cache/index.mjs'
import { isSameRedisConfig, resolveRedisConfig, resolveRedisStateConfig } from '../../src/lib/db/pg/config.mjs'
import { withCredentialRefreshLock } from '../../src/lib/oauth/oauth-credentials.mjs'
import { classifyJev, resumePausedJevKeys } from '../../src/lib/protocol/jev-intercept.mjs'

/** Minimal in-memory Redis mock supporting LiveLogCache commands, pipelines + Lua scripts. */
function createLiveMockRedis({ nowMs = () => Date.now(), failWrites = false } = {}) {
  const store = new Map()
  const setCalls = []
  let pipelineExecCount = 0
  let zremrangebyrankCount = 0
  let zremrangebyscoreCount = 0
  let mgetCount = 0

  function getEntry(key) {
    const e = store.get(key)
    if (!e) return null
    if (e.expiresAt > 0 && e.expiresAt <= nowMs()) {
      store.delete(key)
      return null
    }
    return e
  }

  const redis = {
    store,
    setCalls,
    failWrites,
    get pipelineExecCount() {
      return pipelineExecCount
    },
    get zremrangebyrankCount() {
      return zremrangebyrankCount
    },
    get zremrangebyscoreCount() {
      return zremrangebyscoreCount
    },
    get mgetCount() {
      return mgetCount
    },
    async set(key, value, ...args) {
      if (redis.failWrites) throw new Error('redis write error')
      setCalls.push({ key, value })
      let ttlMs = 0
      for (let i = 0; i < args.length; i += 1) {
        const t = String(args[i]).toUpperCase()
        if (t === 'PX') ttlMs = Number(args[++i]) || 0
        else if (t === 'EX') ttlMs = (Number(args[++i]) || 0) * 1000
      }
      store.set(key, { type: 'str', value: String(value), expiresAt: ttlMs > 0 ? nowMs() + ttlMs : 0 })
      return 'OK'
    },
    async mget(...keys) {
      mgetCount += 1
      if (redis.failWrites) throw new Error('redis read error')
      return keys.map((k) => {
        const e = getEntry(k)
        return e && e.type === 'str' ? e.value : null
      })
    },
    async del(...keys) {
      let n = 0
      for (const k of keys) if (store.delete(k)) n += 1
      return n
    },
    async incr(key) {
      const e = getEntry(key)
      const next = (e && e.type === 'str' ? Number(e.value) || 0 : 0) + 1
      store.set(key, { type: 'str', value: String(next), expiresAt: e?.expiresAt || 0 })
      return next
    },
    async decr(key) {
      const e = getEntry(key)
      const next = (e && e.type === 'str' ? Number(e.value) || 0 : 0) - 1
      store.set(key, { type: 'str', value: String(next), expiresAt: e?.expiresAt || 0 })
      return next
    },
    async pexpire(key, ms) {
      const e = getEntry(key)
      if (!e) return 0
      e.expiresAt = nowMs() + Number(ms)
      return 1
    },
    async expire(key, sec) {
      return this.pexpire(key, Number(sec) * 1000)
    },
    async zadd(key, score, member) {
      let e = getEntry(key)
      if (!e || e.type !== 'zset') {
        e = { type: 'zset', value: new Map(), expiresAt: 0 }
        store.set(key, e)
      }
      e.value.set(String(member), Number(score))
      return 1
    },
    async zrem(key, ...members) {
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return 0
      let n = 0
      for (const m of members) if (e.value.delete(String(m))) n += 1
      return n
    },
    async zcard(key) {
      const e = getEntry(key)
      return e && e.type === 'zset' ? e.value.size : 0
    },
    async zremrangebyscore(key, min, max) {
      zremrangebyscoreCount += 1
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return 0
      const lo = min === '-inf' ? -Infinity : Number(min)
      const hi = max === '+inf' ? Infinity : Number(max)
      let n = 0
      for (const [m, s] of e.value) {
        if (s >= lo && s <= hi) {
          e.value.delete(m)
          n += 1
        }
      }
      return n
    },
    async zremrangebyrank(key, start, stop) {
      zremrangebyrankCount += 1
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return 0
      const sorted = [...e.value.entries()].sort((a, b) => a[1] - b[1])
      const len = sorted.length
      const s = start < 0 ? Math.max(0, len + start) : start
      const end = stop < 0 ? len + stop : Math.min(len - 1, stop)
      if (s > end || s >= len || end < 0) return 0
      const slice = sorted.slice(s, end + 1)
      for (const [m] of slice) e.value.delete(m)
      return slice.length
    },
    async zrevrange(key, start, stop) {
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return []
      const sorted = [...e.value.entries()].sort((a, b) => b[1] - a[1])
      return sorted.slice(start, stop + 1).map(([m]) => m)
    },
    async zrevrangebyscore(key, max, min, _limitKw, offset = 0, count = 200) {
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return []
      const lo = min === '-inf' ? -Infinity : Number(min)
      const hi = max === '+inf' ? Infinity : Number(max)
      const filtered = [...e.value.entries()].filter(([, s]) => s >= lo && s <= hi).sort((a, b) => b[1] - a[1])
      return filtered.slice(Number(offset) || 0, (Number(offset) || 0) + (Number(count) || 200)).map(([m]) => m)
    },
    async eval(script, numKeys, ...rest) {
      if (redis.failWrites) throw new Error('redis lua error')
      const keys = rest.slice(0, numKeys)
      const args = rest.slice(numKeys)
      if (script.includes('local expiry, owners')) {
        const [expiry, owners] = keys
        const entries = getEntry(owners)?.value ?? new Map()
        const count = (key) => [...entries.values()].filter((counter) => counter === key).length
        const mirror = (key) => {
          const members = count(key)
          if (members) store.set(key, { type: 'str', value: String(members), expiresAt: nowMs() + args[1] })
          else store.delete(key)
        }
        const remove = async (id) => {
          const counter = entries.get(id)
          entries.delete(id)
          await this.zrem(expiry, id)
          if (counter) mirror(counter)
        }
        for (const id of await this.zrevrangebyscore(expiry, args[0] - 1, '-inf')) await remove(id)
        for (let i = 2; i < args.length; i += 3) {
          const [id, counter, deadline] = args.slice(i, i + 3)
          if (!counter) await remove(id)
          else {
            if (entries.has(id) && entries.get(id) !== counter) await remove(id)
            entries.set(id, counter)
            mirror(counter)
            await this.zadd(expiry, deadline, id)
          }
        }
        store.set(owners, { type: 'hash', value: entries, expiresAt: nowMs() + args[1] })
        return keys.slice(2).map(count)
      }
      if (script.includes("redis.call('INCR', KEYS[1])") && script.includes("redis.call('DEL', KEYS[i])")) {
        const numDel = Number(args[1]) || 0
        const numEpoch = Math.max(0, keys.length - 1 - numDel)
        for (let i = 1; i <= numEpoch; i += 1) {
          const e = getEntry(keys[1 + numDel + i - 1])
          const cur = e && e.type === 'str' ? e.value : '0'
          if (String(cur) !== String(args[2 + i - 1])) return -1
        }
        const g = await this.incr(keys[0])
        await this.pexpire(keys[0], Number(args[0]))
        for (let i = 1; i <= numDel; i += 1) {
          if (keys[i]) await this.del(keys[i])
        }
        return g
      }
      if (script.includes("redis.call('GET', KEYS[i]) or '0'") && script.includes("redis.call('SET', KEYS[1]")) {
        for (let i = 1; i < keys.length; i += 1) {
          const e = getEntry(keys[i])
          const cur = e && e.type === 'str' ? e.value : '0'
          if (String(cur) !== String(args[i + 1])) return 0
        }
        if (script.includes("'NX'") && getEntry(keys[0])) return 0
        await this.set(keys[0], args[0], 'PX', Number(args[1]))
        if (script.includes("redis.call('INCR', KEYS[2])") && keys[1]) {
          await this.incr(keys[1])
        }
        return 1
      }
      const [inflightKey, reqKey, recentZsetKey, recentReqKey] = keys
      const [reqId, completedAtRaw, recentJson, recentTtlRaw] = args
      const completedAt = Number(completedAtRaw) || 0
      const recentTtlMs = Number(recentTtlRaw) || 15_000

      const removed = await this.zrem(inflightKey, reqId)
      await this.del(reqKey)
      if (recentJson) {
        await this.set(recentReqKey, recentJson, 'PX', recentTtlMs)
        await this.zadd(recentZsetKey, completedAt, reqId)
      }
      return removed
    },
    pipeline() {
      const queue = []
      const pipe = {
        set: (...a) => {
          queue.push(() => redis.set(...a))
          return pipe
        },
        del: (...a) => {
          queue.push(() => redis.del(...a))
          return pipe
        },
        incr: (...a) => {
          queue.push(() => redis.incr(...a))
          return pipe
        },
        decr: (...a) => {
          queue.push(() => redis.decr(...a))
          return pipe
        },
        expire: (...a) => {
          queue.push(() => redis.expire(...a))
          return pipe
        },
        pexpire: (...a) => {
          queue.push(() => redis.pexpire(...a))
          return pipe
        },
        zadd: (...a) => {
          queue.push(() => redis.zadd(...a))
          return pipe
        },
        zrem: (...a) => {
          queue.push(() => redis.zrem(...a))
          return pipe
        },
        zcard: (...a) => {
          queue.push(() => redis.zcard(...a))
          return pipe
        },
        zremrangebyscore: (...a) => {
          queue.push(() => redis.zremrangebyscore(...a))
          return pipe
        },
        zremrangebyrank: (...a) => {
          queue.push(() => redis.zremrangebyrank(...a))
          return pipe
        },
        zrevrange: (...a) => {
          queue.push(() => redis.zrevrange(...a))
          return pipe
        },
        zrevrangebyscore: (...a) => {
          queue.push(() => redis.zrevrangebyscore(...a))
          return pipe
        },
        eval: (...a) => {
          queue.push(() => redis.eval(...a))
          return pipe
        },
        async exec() {
          pipelineExecCount += 1
          if (redis.failWrites) throw new Error('redis pipeline error')
          const out = []
          for (const fn of queue) {
            try {
              out.push([null, await fn()])
            } catch (err) {
              out.push([err, null])
            }
          }
          return out
        },
      }
      return pipe
    },
    async quit() {},
    disconnect() {},
  }
  return redis
}

test('LiveLogCache fallback mode tracks full lifecycle, _live shape, recent bridge, orphan eviction, and sessions', async () => {
  const client = new MultiTierCacheClient({ redisConfig: null })
  const live = new LiveLogCache(client, { reqTtlMs: 300_000, recentTtlMs: 15_000, recentMaxEntries: 500 })

  // Verify default high-capacity bounds on default construction
  const defaults = new LiveLogCache(client)
  assert.equal(defaults.maxLocalInflight, 15_000)
  assert.equal(defaults.recentMaxEntries, 2_000)
  assert.equal(defaults.flushIntervalMs, 50)
  assert.equal(defaults.batchSize, 64)
  assert.equal(defaults.highConcurrencyThreshold, 1_000)

  const t0 = Date.now()
  await live.startRequest('req_1', {
    started_at: t0,
    user_id: 'u_1',
    api_key_id: 'k_1',
    session_id: 'sess_alpha',
    model: 'claude-sonnet-4-5',
    protocol: 'anthropic',
    path: '/v1/messages',
    method: 'POST',
    stream: true,
  })
  await live.startRequest('req_2', {
    started_at: t0 + 50,
    user_id: 'u_2',
    session_id: 'sess_beta',
    model: 'claude-opus-4',
  })

  // Non-blocking phase updates
  live.updatePhase('req_1', {
    phase: 'retrying',
    attempt_count: 1,
    vm_id: 'vm_a',
    account_id: 'acc_a',
    active_provider: 'acc_a@example.com',
  })
  live.updatePhase('req_1', { phase: 'streaming', attempt_count: 2, vm_id: 'vm_b', account_id: 'acc_b', ttft_ms: 145 })

  assert.equal(await live.getInflightCount(), 2)
  const sessCounts = await live.getActiveSessionCounts(['sess_alpha', 'sess_beta', 'sess_none'])
  assert.equal(sessCounts.get('sess_alpha'), 1)
  assert.equal(sessCounts.get('sess_beta'), 1)
  assert.equal(sessCounts.get('sess_none'), 0)
  assert.equal(live.getActiveSessionKeys, undefined)
  assert.equal(live._localActiveSessions, undefined)

  // Verify frontend/backend aligned output fields
  const items = await live.listLiveAndRecent({ limit: 10 })
  assert.equal(items.length, 2)
  const item1 = items.find((i) => i.request_id === 'req_1')
  assert.equal(item1.in_flight, true)
  assert.deepEqual(item1._live, {
    phase: 'streaming',
    attempt_count: 2,
    started_at: t0,
    ttft_ms: 145,
    vm_id: 'vm_b',
    account_id: 'acc_b',
    active_provider: 'acc_a@example.com',
  })

  // Tenant isolation filter
  const u1Only = await live.listLiveAndRecent({ ownerUserId: 'u_1' })
  assert.equal(u1Only.length, 1)
  assert.equal(u1Only[0].request_id, 'req_1')

  // Finish req_1 -> leaves inflight, decrements sess_alpha to 0, appears in recent bridge (in_flight: false)
  await live.finishRequest('req_1', {
    status: 200,
    duration_ms: 820,
    first_token_ms: 145,
    input_tokens: 500,
    output_tokens: 120,
    total_cost: 0.012,
    reasoning_effort: 'ultra',
    actual_reasoning_effort: 'high',
  })
  // The recent bridge is a column whitelist: both effort fields must survive it before the PG flush.
  const firstFinish = (await live.listLiveAndRecent({ limit: 10 })).find((i) => i.request_id === 'req_1')
  assert.equal(firstFinish.reasoning_effort, 'ultra')
  assert.equal(firstFinish.actual_reasoning_effort, 'high')
  // Duplicate finishRequest is idempotent and does not make session count negative
  await live.finishRequest('req_1', { status: 200 })

  assert.equal(await live.getInflightCount(), 1)
  assert.equal((await live.getActiveSessionCounts(['sess_alpha'])).get('sess_alpha'), 0)

  const afterFinish = await live.listLiveAndRecent({ limit: 10 })
  const finishedItem = afterFinish.find((i) => i.request_id === 'req_1')
  assert.equal(finishedItem.in_flight, false)
  assert.equal(finishedItem.status, 200)
  assert.equal(finishedItem._live, undefined)

  // Orphan timeout eviction removes stale req_2 when now advances past maxAgeMs
  const pruned = await live.listLiveAndRecent({ maxAgeMs: 5_000, now: t0 + 20_000 })
  assert.equal(pruned.length, 0)
  assert.equal(await live.getInflightCount({ maxAgeMs: 5_000, now: t0 + 20_000 }), 0)

  await client.close()
})

test('LiveLogCache Redis mode coalesces rapid updatePhase calls in 1 pipeline and handles atomic finish + Fail-Open', async () => {
  const mockRedis = createLiveMockRedis()
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const live = new LiveLogCache(client, { reqTtlMs: 300_000, recentTtlMs: 15_000, recentMaxEntries: 50 })

  const startedAt = Date.now()
  await live.startRequest('req_redis_1', {
    started_at: startedAt,
    user_id: 'u_r1',
    session_id: 'sess_r1',
    model: 'claude-sonnet-4-5',
  })
  await live.flushPending()
  const writesAfterStart = mockRedis.setCalls.length
  assert.equal(writesAfterStart, 1)

  // 4 synchronous updates in the same window MUST coalesce into a SINGLE Redis SET!
  live.updatePhase('req_redis_1', { phase: 'routing', attempt_count: 1 })
  live.updatePhase('req_redis_1', { vm_id: 'vm_1', account_id: 'acc_1' })
  live.updatePhase('req_redis_1', { phase: 'streaming', ttft_ms: 90 })
  live.updatePhase('req_redis_1', { active_provider: 'acc1@demo.io' })

  await live.flushPending()
  assert.equal(
    mockRedis.setCalls.length,
    writesAfterStart + 1,
    '4 same-window updatePhase calls must coalesce to 1 Redis SET',
  )

  // Verify Redis stored final merged _live fields
  const listed = await live.listLiveAndRecent({ limit: 10 })
  assert.equal(listed.length, 1)
  assert.equal(listed[0].in_flight, true)
  assert.equal(listed[0]._live.phase, 'streaming')
  assert.equal(listed[0]._live.ttft_ms, 90)
  assert.equal(listed[0]._live.vm_id, 'vm_1')
  assert.equal(listed[0]._live.active_provider, 'acc1@demo.io')

  // Session concurrency incremented in Redis
  assert.equal(mockRedis.store.get('vm2api:live:sess:conc:sess_r1')?.value, '1')
  assert.equal((await live.getActiveSessionCounts(['sess_r1'])).get('sess_r1'), 1)

  // Finish atomically removes inflight, DELs zeroed session counter, writes recent
  await live.finishRequest('req_redis_1', { status: 200, duration_ms: 350, input_tokens: 100, output_tokens: 40 })
  await live.flushPending()
  assert.equal(mockRedis.store.has('vm2api:live:req:req_redis_1'), false)
  assert.equal(
    mockRedis.store.has('vm2api:live:sess:conc:sess_r1'),
    false,
    'zeroed session concurrency key must be DELeted',
  )
  assert.equal(await live.getInflightCount(), 0)

  const after = await live.listLiveAndRecent({ limit: 10 })
  assert.equal(after.length, 1)
  assert.equal(after[0].request_id, 'req_redis_1')
  assert.equal(after[0].in_flight, false)
  assert.equal(after[0].status, 200)

  // Fail-Open: if Redis starts failing mid-flight, start/update/finish/list degrade to local without throwing
  mockRedis.failWrites = true
  await live.startRequest('req_fo_1', { started_at: Date.now(), session_id: 'sess_fo', model: 'gpt-5' })
  live.updatePhase('req_fo_1', { phase: 'streaming', ttft_ms: 42 })
  await live.flushPending()
  const foList = await live.listLiveAndRecent({ limit: 10 })
  assert.equal(
    foList.some((x) => x.request_id === 'req_fo_1' && x.in_flight === true && x._live.ttft_ms === 42),
    true,
  )
  await live.finishRequest('req_fo_1', { status: 200, duration_ms: 120 })
  const foAfter = await live.listLiveAndRecent({ limit: 10 })
  assert.equal(
    foAfter.some((x) => x.request_id === 'req_fo_1' && x.in_flight === false),
    true,
  )

  live.clearLocal()
  await client.close()
})

test('LiveLogCache merges concurrent start/phase/finish into 1 micro-batch Pipeline (50ms timer or 64-op immediate flush) and trims recent periodically', async () => {
  const mockRedis = createLiveMockRedis()
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const live = new LiveLogCache(client, {
    flushIntervalMs: 50,
    batchSize: 64,
    recentTrimIntervalMs: 5_000,
    recentMaxEntries: 100,
  })

  const t0 = Date.now()
  // 1. 20 concurrent startRequest + updatePhase calls stay buffered (0 pipeline execs) until 50ms timer or flushPending
  for (let i = 0; i < 20; i += 1) {
    await live.startRequest(`mb_${i}`, { started_at: t0 + i, session_id: `sess_${i % 4}`, model: 'claude' })
    live.updatePhase(`mb_${i}`, { phase: 'streaming', ttft_ms: 40 + i })
  }
  assert.equal(mockRedis.pipelineExecCount, 0, 'sub-64 ops should buffer inside 50ms micro-batch window')

  await live.flushPending()
  assert.equal(mockRedis.pipelineExecCount, 1, '20 starts + 20 phase updates must merge into 1 Redis pipeline')
  assert.equal(mockRedis.setCalls.length, 20, 'start+phase in same window coalesces to 1 SET per request')

  // 2. Finish all 20 requests across 2 flush cycles within <5s -> ZREMRANGEBYRANK runs ONCE (not 20x!)
  for (let i = 0; i < 10; i += 1) {
    await live.finishRequest(`mb_${i}`, { status: 200, completed_at: t0 + 100 + i })
  }
  await live.flushPending()
  assert.equal(mockRedis.pipelineExecCount, 2, '10 finishes must merge into 1 Redis pipeline')
  assert.equal(mockRedis.zremrangebyrankCount, 1, 'first recent batch runs periodic trim once')

  for (let i = 10; i < 20; i += 1) {
    await live.finishRequest(`mb_${i}`, { status: 200, completed_at: t0 + 200 + i })
  }
  await live.flushPending()
  assert.equal(mockRedis.pipelineExecCount, 3)
  assert.equal(mockRedis.zremrangebyrankCount, 1, 'subsequent finishes within 5s must skip ZREMRANGEBYRANK')
  assert.equal(live.stats().periodicTrims, 1)

  // 3. Hitting 64 queued ops triggers immediate pipeline flush without waiting for 50ms timer
  const execBefore64 = mockRedis.pipelineExecCount
  for (let i = 0; i < 64; i += 1) {
    await live.startRequest(`burst_${i}`, { started_at: t0 + 500 + i, session_id: 'sess_burst' })
  }
  await Promise.resolve()
  assert.equal(mockRedis.pipelineExecCount, execBefore64 + 1, '64 queued ops must flush immediately in 1 pipeline')

  // 4. Below 64 ops flushes automatically on the 50ms timer
  const execBeforeTimer = mockRedis.pipelineExecCount
  await live.startRequest('timer_req_1', { started_at: t0 + 900, session_id: 'sess_timer' })
  assert.equal(mockRedis.pipelineExecCount, execBeforeTimer)
  await new Promise((r) => setTimeout(r, 90))
  assert.equal(mockRedis.pipelineExecCount, execBeforeTimer + 1, 'pending ops must auto-flush on 50ms timer')

  live.clearLocal()
  await client.close()
})

test('LiveLogCache highConcurrencyMode skips updatePhase Redis writes, preserves session concurrency, and auto-activates above threshold', async () => {
  const mockRedis = createLiveMockRedis()
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true

  // 1. Auto-activation when in-flight requests reach highConcurrencyThreshold
  const autoLive = new LiveLogCache(client, {
    highConcurrencyThreshold: 5,
    highConcurrencySampleRate: 5,
    flushIntervalMs: 50,
  })
  assert.equal(autoLive.highConcurrencyMode, false)
  const base = Date.now()
  for (let i = 0; i < 5; i += 1) {
    await autoLive.startRequest(`hc_${i}`, { started_at: base + i, session_id: 'sess_hc' })
  }
  assert.equal(autoLive.highConcurrencyMode, true, 'must auto-enable highConcurrencyMode at threshold')
  await autoLive.flushPending()

  const setsBeforePhase = mockRedis.setCalls.length
  for (let i = 0; i < 5; i += 1) {
    autoLive.updatePhase(`hc_${i}`, { phase: 'streaming', ttft_ms: 55 })
  }
  await autoLive.flushPending()
  assert.equal(
    mockRedis.setCalls.length,
    setsBeforePhase,
    'highConcurrencyMode must skip live:req:* Redis writes on updatePhase',
  )
  assert.equal(autoLive.stats().skippedPhaseWrites, 5)
  // Local state still updated for in-process readers
  assert.equal(autoLive._localInflight.get('hc_0')._live.phase, 'streaming')

  // Additional starts under highConcurrencyMode: 1-in-5 homepage sampled, yet session concurrency stays exact!
  const setsBeforeBurst = mockRedis.setCalls.length
  for (let i = 5; i < 15; i += 1) {
    await autoLive.startRequest(`hc_${i}`, { started_at: base + i, session_id: 'sess_hc' })
  }
  await autoLive.flushPending()
  assert.equal(
    mockRedis.setCalls.length - setsBeforeBurst,
    2,
    '10 requests with sampleRate=5 should write only 2 homepage live:req:* samples',
  )
  assert.equal(
    (await autoLive.getActiveSessionCounts(['sess_hc'])).get('sess_hc'),
    15,
    'lightweight session concurrency counter must stay exact for all 15 inflight requests',
  )

  // Finishing all 15 requests cleanly zeroes session concurrency with zero leaks
  for (let i = 0; i < 15; i += 1) {
    await autoLive.finishRequest(`hc_${i}`, { status: 200, completed_at: base + 100 + i })
  }
  await autoLive.flushPending()
  assert.equal((await autoLive.getActiveSessionCounts(['sess_hc'])).get('sess_hc'), 0)
  assert.equal(mockRedis.store.has('vm2api:live:sess:conc:sess_hc'), false)
  autoLive.clearLocal()

  // 2. Explicit VM2API_HIGH_CONCURRENCY=1 env activation
  const prevEnv = process.env.VM2API_HIGH_CONCURRENCY
  process.env.VM2API_HIGH_CONCURRENCY = '1'
  try {
    const envLive = new LiveLogCache(client)
    assert.equal(envLive.highConcurrencyMode, true)
    envLive.clearLocal()
  } finally {
    if (prevEnv === undefined) delete process.env.VM2API_HIGH_CONCURRENCY
    else process.env.VM2API_HIGH_CONCURRENCY = prevEnv
  }

  await client.close()
})

test('LiveLogCache caps recent entries at recentMaxEntries', async () => {
  const client = new MultiTierCacheClient({ redisConfig: null })
  const live = new LiveLogCache(client, { recentMaxEntries: 12, recentTtlMs: 30_000 })
  const base = Date.now()
  for (let i = 0; i < 20; i += 1) {
    await live.startRequest(`r_${i}`, { started_at: base + i })
    await live.finishRequest(`r_${i}`, { status: 200, completed_at: base + i + 1 })
  }
  const items = await live.listLiveAndRecent({ limit: 100 })
  assert.equal(items.length, 12)
  assert.equal(items[0].request_id, 'r_19')
  assert.equal(items[11].request_id, 'r_8')
  await client.close()
})

test('LiveLogCache owner filtering matches user_id, owner_user_id, vm_owner_user_id, and ownerKeyIds across inflight and recent', async () => {
  const mockRedis = createLiveMockRedis()
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const live = new LiveLogCache(client, { reqTtlMs: 300_000, recentTtlMs: 15_000 })
  const base = Date.now()

  // 1. Direct user_id match (in-flight)
  await live.startRequest('own_by_user', { started_at: base + 1, user_id: 'u_t1', model: 'claude' })
  // 2. VM owner match where caller is a different user (in-flight -> updatePhase adds vm_owner_user_id)
  await live.startRequest('own_by_vm', { started_at: base + 2, user_id: 'u_other', vm_id: 'vm_t1', model: 'claude' })
  live.updatePhase('own_by_vm', { phase: 'streaming', vm_owner_user_id: 'u_t1' })
  await live.flushPending()
  // 3. owner_user_id match (finished -> recent)
  await live.startRequest('own_by_owner_field', { started_at: base + 3, owner_user_id: 'u_t1', model: 'claude' })
  await live.finishRequest('own_by_owner_field', { status: 200, completed_at: base + 4 })
  // 4. Key owner match via ownerKeyIds (in-flight)
  await live.startRequest('own_by_key', { started_at: base + 5, user_id: null, api_key_id: 'key_t1', model: 'claude' })
  // 5. Completely unrelated tenant (must be excluded)
  await live.startRequest('other_tenant', {
    started_at: base + 6,
    user_id: 'u_stranger',
    owner_user_id: 'u_stranger',
    vm_owner_user_id: 'u_stranger',
    api_key_id: 'key_stranger',
  })

  const withoutKeys = await live.listLiveAndRecent({ ownerUserId: 'u_t1', limit: 20 })
  const idsWithoutKeys = withoutKeys.map((x) => x.request_id).sort()
  assert.deepEqual(idsWithoutKeys, ['own_by_owner_field', 'own_by_user', 'own_by_vm'])
  assert.equal(withoutKeys.find((x) => x.request_id === 'own_by_vm')?.vm_owner_user_id, 'u_t1')
  assert.equal(withoutKeys.find((x) => x.request_id === 'own_by_owner_field')?.owner_user_id, 'u_t1')

  const withKeys = await live.listLiveAndRecent({ ownerUserId: 'u_t1', ownerKeyIds: ['key_t1'], limit: 20 })
  const idsWithKeys = withKeys.map((x) => x.request_id).sort()
  assert.deepEqual(idsWithKeys, ['own_by_key', 'own_by_owner_field', 'own_by_user', 'own_by_vm'])

  live.clearLocal()
  await client.close()
})

test('LiveLogCache L1/L2/L6/L9: omits sess:active, early-breaks inflight prune, strips jev_state, and single-flights/throttles reads', async () => {
  const mockRedis = createLiveMockRedis()
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const live = new LiveLogCache(client, {
    reqTtlMs: 300_000,
    recentTtlMs: 15_000,
    listCacheTtlMs: 1_000,
    readPruneIntervalMs: 5_000,
  })

  // L1: no live:sess:active key ever written, no _localActiveSessions map
  assert.equal(live._localActiveSessions, undefined)
  assert.equal(live.getActiveSessionKeys, undefined)
  const t0 = Date.now()
  await live.startRequest('req_jev', { started_at: t0, session_id: 'sess_clean', model: 'claude-sonnet-4-6' })
  await live.flushPending()
  assert.equal(mockRedis.store.has('vm2api:live:sess:active'), false, 'must not write dead live:sess:active ZSET')
  assert.equal((await live.getActiveSessionCounts(['sess_clean'])).get('sess_clean'), 1)

  // L6: finishRequest preserves bounded jev_state for recent detail views while capping 64KB blobs
  // and omitting non-view advisor_usage/image_usage payloads.
  await live.finishRequest('req_jev', {
    status: 200,
    duration_ms: 420,
    model: 'claude-sonnet-4-6',
    total_cost: 0.05,
    jev_state: 'J'.repeat(64_000),
    advisor_usage: '[{"model":"haiku"}]',
    image_usage: '{"input_tokens":10}',
  })
  await live.finishRequest('req_jev_short', {
    status: 429,
    duration_ms: 15,
    model: 'claude-sonnet-4-6',
    jev_state: '[user message 1]\nshort jev state',
  })
  await live.flushPending()
  const storedRecentRaw = mockRedis.store.get('vm2api:live:recent:req:req_jev')?.value
  assert.ok(storedRecentRaw)
  const storedRecent = JSON.parse(storedRecentRaw)
  assert.equal(storedRecent.status, 200)
  assert.equal(storedRecent.model, 'claude-sonnet-4-6')
  assert.ok(
    typeof storedRecent.jev_state === 'string' &&
      storedRecent.jev_state.endsWith('…[truncated]') &&
      storedRecent.jev_state.length <= 4_120,
    'oversized 64KB jev_state must be kept bounded instead of dropped or stored uncompressed at 64KB',
  )
  assert.equal(storedRecent.advisor_usage, undefined)
  assert.equal(storedRecent.image_usage, undefined)

  const shortRecent = JSON.parse(mockRedis.store.get('vm2api:live:recent:req:req_jev_short')?.value)
  assert.equal(shortRecent.jev_state, '[user message 1]\nshort jev state', 'normal jev_state must stay intact')

  // L9: concurrent calls single-flight into 1 Redis read, repeated calls within 1s reuse cached result,
  // and ZREMRANGEBYSCORE is throttled to readPruneIntervalMs (5s) even after 1s cache expiry.
  const pipeBefore = mockRedis.pipelineExecCount
  const zremBefore = mockRedis.zremrangebyscoreCount
  const [r1, r2, r3] = await Promise.all([
    live.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 100 }),
    live.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 100 }),
    live.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 100 }),
  ])
  assert.equal(r1.length, 2)
  assert.equal(r2.length, 2)
  assert.equal(r3.length, 2)
  assert.equal(mockRedis.pipelineExecCount, pipeBefore + 1, 'concurrent listLiveAndRecent must single-flight')
  assert.equal(mockRedis.zremrangebyscoreCount, zremBefore + 2, 'first read prunes inflight + recent once')

  // Within 1s cache TTL: 0 additional Redis pipelines
  const r4 = await live.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 500 })
  assert.equal(r4.length, 2)
  assert.equal(mockRedis.pipelineExecCount, pipeBefore + 1, 'call within 1s must hit short list cache')

  // After 1s TTL (t0 + 1500) but before 5s readPruneIntervalMs: fetches Redis but skips ZREMRANGEBYSCORE
  const r5 = await live.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 1500 })
  assert.equal(r5.length, 2)
  assert.equal(mockRedis.pipelineExecCount, pipeBefore + 2)
  assert.equal(mockRedis.zremrangebyscoreCount, zremBefore + 2, 'ZREMRANGEBYSCORE must be throttled within 5s')

  // Deployment knob (VM2API_LIVE_LIST_CACHE_TTL_MS=0): cross-instance instance B sees instance A's
  // finish immediately with 0ms cache staleness while keeping single-flight protection.
  const { resolveCacheConfig } = await import('../../src/lib/db/pg/config.mjs')
  assert.equal(resolveCacheConfig({ VM2API_LIVE_LIST_CACHE_TTL_MS: '0' }).liveListCacheTtlMs, 0)
  assert.equal(resolveCacheConfig({}).liveListCacheTtlMs, 1_000)
  const liveB = new LiveLogCache(client, {
    reqTtlMs: 300_000,
    recentTtlMs: 15_000,
    listCacheTtlMs: 0,
    readPruneIntervalMs: 5_000,
  })
  await live.startRequest('req_cross_inst', { started_at: t0 + 2_000, model: 'claude-sonnet-4-6' })
  await live.flushPending()
  const beforeFinishB = await liveB.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 2_100 })
  assert.equal(beforeFinishB.find((x) => x.request_id === 'req_cross_inst')?.in_flight, true)
  await live.finishRequest('req_cross_inst', { status: 200, completed_at: t0 + 2_150 })
  await live.flushPending()
  const afterFinishB = await liveB.listLiveAndRecent({ limit: 50, includeRecent: true, now: t0 + 2_200 })
  assert.equal(
    afterFinishB.find((x) => x.request_id === 'req_cross_inst')?.in_flight,
    false,
    'listCacheTtlMs=0 must reflect cross-instance completion immediately without 1s lag',
  )
  liveB.clearLocal()

  // L2: _pruneLocalInflight breaks immediately upon first non-expired item when monotonic (O(expired)),
  // AND falls back to full scan when out-of-order started_at or wall-clock step-back occurs.
  live.clearLocal()
  const base = Date.now()
  await live.startRequest('exp_1', { started_at: base - 10_000, session_id: 's_exp' })
  await live.startRequest('live_1', { started_at: base - 1_000, session_id: 's_live' })
  // Inject a sentinel entry after `live_1` directly into the Map to prove monotonic fast-path stops at `live_1`
  live._localInflight.set('sentinel_after_live', { request_id: 'sentinel_after_live', started_at: base - 50_000 })
  live._pruneLocalInflight(5_000, base)
  assert.equal(live._localInflight.has('exp_1'), false, 'expired head entry must be pruned')
  assert.equal(live._localInflight.has('live_1'), true, 'non-expired entry must remain')
  assert.equal(
    live._localInflight.has('sentinel_after_live'),
    true,
    '_pruneLocalInflight must break on first started >= cutoff when insertions are monotonic',
  )
  assert.equal(live._localSessionConc.has('s_exp'), false)
  assert.equal(live._localSessionConc.get('s_live'), 1)

  // Out-of-order started_at / wall-clock step-back via startRequest: fresh first, then stale (now - 600s)
  live.clearLocal()
  const nowStep = Date.now()
  await live.startRequest('fresh_first', { started_at: nowStep, session_id: 's_fresh' })
  await live.startRequest('stale_second', { started_at: nowStep - 600_000, session_id: 's_stale' })
  assert.equal(live._localInflight.size, 1, 'out-of-order expired entry must be pruned, not stranded behind fresh')
  assert.equal(live._localInflight.has('fresh_first'), true)
  assert.equal(live._localInflight.has('stale_second'), false)
  assert.equal(live._localSessionConc.has('s_stale'), false, 'expired out-of-order session concurrency must be freed')
  assert.equal(live._localSessionConc.get('s_fresh'), 1)
  assert.equal(live._inflightOrderDirty, false, 'dirty flag must clear once remaining entries are monotonic again')

  live.clearLocal()
  await client.close()
})

test('MultiTierCacheClient prunes expired entries from _localLocks once over threshold', async () => {
  const client = new MultiTierCacheClient({ redisConfig: null })
  const origDateNow = Date.now
  let fakeNow = 1_700_000_000_000
  Date.now = () => fakeNow
  try {
    // Acquire 260 short-lived locks without releasing them, then advance clock past TTL.
    for (let i = 0; i < 260; i += 1) {
      const res = await client.acquireDistributedLock(`stale-${i}`, { ttlMs: 1_000 })
      assert.equal(res.acquired, true)
    }
    assert.equal(client._localLocks.size, 260)

    // Keep one live lock with a longer TTL, advance past the 260 stale locks, then trigger prune on next acquire.
    const liveLock = await client.acquireDistributedLock('live-lock', { ttlMs: 60_000 })
    assert.equal(liveLock.acquired, true)
    fakeNow += 2_000

    const next = await client.acquireDistributedLock('fresh-lock', { ttlMs: 10_000 })
    assert.equal(next.acquired, true)
    assert.equal(client._localLocks.size, 2, 'all 260 expired local locks pruned while live locks remain')
    assert.equal(client._localLocks.has('lock:live-lock'), true)
    assert.equal(client._localLocks.has('lock:fresh-lock'), true)
  } finally {
    Date.now = origDateNow
    await client.close()
  }
  assert.equal(client._localLocks.size, 0, 'close() clears _localLocks')
})

test('LiveLogCache pipeline uses EVALSHA and falls back to evalLua on NOSCRIPT', async () => {
  const mockRedis = createLiveMockRedis()
  const evalShaCalls = []
  let noscriptOnce = true
  let lastLoadedScript = ''
  const origPipeline = mockRedis.pipeline.bind(mockRedis)
  mockRedis.pipeline = () => {
    const p = origPipeline()
    const origExec = p.exec.bind(p)
    const shaResults = []
    let idx = 0
    for (const k of [
      'set',
      'del',
      'incr',
      'decr',
      'pexpire',
      'expire',
      'zadd',
      'zrem',
      'zcard',
      'zremrangebyscore',
      'zremrangebyrank',
      'zrevrange',
      'zrevrangebyscore',
      'eval',
    ]) {
      if (typeof p[k] === 'function') {
        const origFn = p[k].bind(p)
        p[k] = (...a) => {
          idx += 1
          return origFn(...a)
        }
      }
    }
    p.evalsha = (sha, numKeys, ...rest) => {
      evalShaCalls.push({ sha, numKeys, rest })
      const slot = idx
      idx += 1
      if (noscriptOnce) {
        noscriptOnce = false
        shaResults.push({
          slot,
          run: async () => [new Error('NOSCRIPT No matching script. Please use EVAL.'), null],
        })
      } else {
        shaResults.push({
          slot,
          run: async () => [null, await mockRedis.eval(lastLoadedScript, numKeys, ...rest)],
        })
      }
      return p
    }
    p.exec = async () => {
      const base = await origExec()
      if (!shaResults.length) return base
      const merged = [...base]
      for (const item of shaResults) {
        merged.splice(item.slot, 0, await item.run())
      }
      return merged
    }
    return p
  }
  const evalLuaCalls = []
  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const origEvalLua = client.evalLua.bind(client)
  client.evalLua = async (script, keys, args, opts) => {
    lastLoadedScript = script
    evalLuaCalls.push({ keys, args })
    return origEvalLua(script, keys, args, opts)
  }

  const live = new LiveLogCache(client, { reqTtlMs: 300_000, recentTtlMs: 15_000 })
  await live.startRequest('req_es_1', { started_at: Date.now(), session_id: 'sess_es_1', model: 'claude-sonnet-4-6' })
  await live.flushPending()
  await live.finishRequest('req_es_1', { status: 200, duration_ms: 40 })
  await live.flushPending()

  assert.equal(evalShaCalls.length, 1, 'pipeline must invoke evalsha when supported')
  assert.match(evalShaCalls[0].sha, /^[0-9a-f]{40}$/)
  assert.equal(evalLuaCalls.length, 1, 'NOSCRIPT in pipeline must retry once via cache.evalLua')
  assert.equal(mockRedis.store.has('vm2api:live:req:req_es_1'), false)
  assert.equal(mockRedis.store.has('vm2api:live:sess:conc:sess_es_1'), false)
  assert.equal(mockRedis.store.has('vm2api:live:recent:req:req_es_1'), true)

  // Second finish hits cached script SHA directly with zero evalLua fallback
  await live.startRequest('req_es_2', { started_at: Date.now(), session_id: 'sess_es_2', model: 'claude-sonnet-4-6' })
  await live.flushPending()
  await live.finishRequest('req_es_2', { status: 200, duration_ms: 20 })
  await live.flushPending()
  assert.equal(evalShaCalls.length, 2)
  assert.equal(evalLuaCalls.length, 1)

  live.clearLocal()
  await client.close()
})

test('MultiTierCacheClient getOrSetSWR bypass invalidates slower inflight load and honors concurrent invalidate', async () => {
  const client = new MultiTierCacheClient({ redisConfig: null })
  try {
    let resolveSlow
    const slow = client.getOrSetSWR(
      'dash:test:bypass-race',
      () =>
        new Promise((resolve) => {
          resolveSlow = resolve
        }),
      { freshTtlMs: 10_000, ttlMs: 30_000 },
    )
    await new Promise((r) => setTimeout(r, 5))
    const fresh = await client.getOrSetSWR('dash:test:bypass-race', async () => 'fresh-bypass', {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
      bypass: true,
    })
    assert.equal(fresh, 'fresh-bypass')
    resolveSlow('stale-inflight')
    assert.equal(await slow, 'stale-inflight')
    const afterSlow = await client.getOrSetSWR('dash:test:bypass-race', async () => 'unexpected-reload', {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
    })
    assert.equal(afterSlow, 'fresh-bypass', 'slow pre-bypass load must not overwrite fresher bypass writeback')

    // Intervening invalidate() while a bypass load is in flight must also prevent stale writeback.
    let resolveBypass
    const slowBypass = client.getOrSetSWR(
      'dash:test:bypass-inv',
      () =>
        new Promise((resolve) => {
          resolveBypass = resolve
        }),
      { freshTtlMs: 10_000, ttlMs: 30_000, bypass: true },
    )
    await new Promise((r) => setTimeout(r, 5))
    await client.invalidate({ keys: ['dash:test:bypass-inv'] })
    resolveBypass('stale-bypass')
    await slowBypass
    const afterInv = await client.getOrSetSWR('dash:test:bypass-inv', async () => 'post-mutation', {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
    })
    assert.equal(afterInv, 'post-mutation', 'bypass load invalidated mid-flight must not populate cache')
  } finally {
    await client.close()
  }
})

test('MultiTierCacheClient.invalidate resolves depth >3 versioned Redis keys via extraPrefixes without bumping epochs', async () => {
  const mockRedis = createLiveMockRedis()
  mockRedis.get = async (k) => (await mockRedis.mget(k))[0]
  mockRedis.publish = async () => 1

  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  try {
    const deepPrefix = 'a:b:c:d:'
    const prefixes = ['a:', 'a:b:', 'a:b:c:', deepPrefix]
    const k1 = 'a:b:c:d:k1'
    const k2 = 'a:b:c:d:k2'

    // Seed non-zero epoch on depth-4 prefix so default auto-prefix resolution (depth <= 3) differs.
    await client.invalidate({ prefixes: [deepPrefix], broadcast: false })
    const epochBefore = mockRedis.store.get(`vm2api:epoch:${deepPrefix}`)?.value
    assert.equal(epochBefore, '1')

    await client.set(k1, { id: 1 }, { ttlMs: 30_000, prefixes })
    await client.set(k2, { id: 2 }, { ttlMs: 30_000, prefixes })
    const rk1 = await client.resolveRedisKey(k1, prefixes)
    const rk2 = await client.resolveRedisKey(k2, prefixes)
    const rk1Default = await client.resolveRedisKey(k1)
    assert.notEqual(rk1, rk1Default, 'depth-4 prefix epoch must produce a distinct versioned Redis key')
    assert.equal(mockRedis.store.has(rk1), true)
    assert.equal(mockRedis.store.has(rk2), true)

    // Without extraPrefixes, single-key invalidate misses the depth-4 versioned Redis key.
    await client.invalidate({ keys: [k1], broadcast: false })
    assert.equal(mockRedis.store.has(rk1), true)

    // With extraPrefixes, single-key invalidate deletes k1 cleanly without bumping epoch or evicting sibling k2.
    await client.invalidate({ keys: [k1], extraPrefixes: [deepPrefix], broadcast: false })
    assert.equal(mockRedis.store.has(rk1), false, 'depth-4 versioned key must be actively deleted')
    assert.equal(mockRedis.store.has(rk2), true, 'sibling key must remain cached')
    assert.equal(
      mockRedis.store.get(`vm2api:epoch:${deepPrefix}`)?.value,
      epochBefore,
      'extraPrefixes must not bump epoch',
    )
    assert.equal((await client.get(k2, { prefixes })).hit, true)

    // Combining keys + prefixes deletes the pre-bump versioned Redis key AND bumps the prefix epoch.
    await client.invalidate({ keys: [k2], prefixes: [deepPrefix], broadcast: false })
    assert.equal(mockRedis.store.has(rk2), false, 'pre-bump versioned key must be actively deleted')
    assert.equal(mockRedis.store.get(`vm2api:epoch:${deepPrefix}`)?.value, '2')
  } finally {
    client.redis = null
    client.redisReady = false
    await client.close()
  }
})

test('EntityCache OWNER_KEYS_PREFIX stays <= 3 colons and stays coherent with invalidateNames(api_keys)', async () => {
  assert.equal(OWNER_KEYS_PREFIX, 'entity:ownerkeys:')
  assert.ok((OWNER_KEYS_PREFIX.match(/:/g) || []).length <= 3, 'prefix depth must not exceed MAX_AUTO_PREFIX_DEPTH')

  // Guard against reintroducing legacy depth-4 owner-keys prefix in usage-logs-view.mjs.
  const usageLogsSrc = fs.readFileSync(new URL('../../src/lib/db/repos/usage-logs-view.mjs', import.meta.url), 'utf8')
  assert.equal(usageLogsSrc.includes('entity:names:api_keys:owner-keys:'), false)
  assert.equal(usageLogsSrc.includes("'entity:ownerkeys:'"), true)

  const mockRedis = createLiveMockRedis()
  mockRedis.get = async (k) => (await mockRedis.mget(k))[0]
  mockRedis.publish = async () => 1

  const client = new MultiTierCacheClient({ redisConfig: null })
  client.redis = mockRedis
  client.redisReady = true
  const entity = new EntityCache(client)
  const ownerPrefixes = ['entity:', OWNER_KEYS_PREFIX]
  try {
    await client.set(`${OWNER_KEYS_PREFIX}u1`, ['k1'], { ttlMs: 30_000, prefixes: ownerPrefixes })
    await client.set(`${OWNER_KEYS_PREFIX}u2`, ['k2'], { ttlMs: 30_000, prefixes: ownerPrefixes })
    await entity.getEntityNames('api_keys', ['k1'], async () => new Map([['k1', 'Key One']]))

    // Single-owner invalidation evicts only u1 on both L1 and Redis L2.
    await entity.invalidateOwnerKeys('u1')
    assert.equal(client.getL1(`${OWNER_KEYS_PREFIX}u1`).hit, false)
    assert.equal((await client.get(`${OWNER_KEYS_PREFIX}u1`, { prefixes: ownerPrefixes })).hit, false)
    assert.equal((await client.get(`${OWNER_KEYS_PREFIX}u2`, { prefixes: ownerPrefixes })).hit, true)

    // invalidateNames('api_keys') clears BOTH api_keys names and ownerkeys across L1 & L2.
    await client.set(`${OWNER_KEYS_PREFIX}u1`, ['k1'], { ttlMs: 30_000, prefixes: ownerPrefixes })
    await entity.invalidateNames('api_keys')
    assert.equal(client.getL1('entity:names:api_keys:k1').hit, false)
    assert.equal(client.getL1(`${OWNER_KEYS_PREFIX}u1`).hit, false)
    assert.equal(client.getL1(`${OWNER_KEYS_PREFIX}u2`).hit, false)
    assert.equal((await client.get(`${OWNER_KEYS_PREFIX}u1`, { prefixes: ownerPrefixes })).hit, false)
    assert.equal((await client.get(`${OWNER_KEYS_PREFIX}u2`, { prefixes: ownerPrefixes })).hit, false)

    // invalidateNames() (full flush) also clears ownerkeys.
    await client.set(`${OWNER_KEYS_PREFIX}u3`, ['k3'], { ttlMs: 30_000, prefixes: ownerPrefixes })
    await entity.invalidateNames()
    assert.equal(client.getL1(`${OWNER_KEYS_PREFIX}u3`).hit, false)
    assert.equal((await client.get(`${OWNER_KEYS_PREFIX}u3`, { prefixes: ownerPrefixes })).hit, false)
  } finally {
    client.redis = null
    client.redisReady = false
    await client.close()
  }
})

test('resolveRedisStateConfig, isSameRedisConfig, and initCacheRuntime single-Redis fallback', async () => {
  assert.equal(resolveRedisStateConfig({ env: {} }), null)
  assert.equal(resolveRedisStateConfig({ env: { REDIS_STATE_URL: '   ' } }), null)
  // Default docker-compose.yml single-Redis env inherits REDIS_PASSWORD into REDIS_STATE_PASSWORD
  // alongside port/db/tls defaults; without REDIS_STATE_URL or REDIS_STATE_HOST it must stay null.
  assert.equal(
    resolveRedisStateConfig({
      env: {
        REDIS_STATE_URL: '',
        REDIS_STATE_HOST: '',
        REDIS_STATE_PORT: '6380',
        VM2API_REDIS_STATE_PORT: '6380',
        REDIS_STATE_PASSWORD: 'inherited-password',
        VM2API_REDIS_STATE_PASSWORD: 'inherited-password',
        REDIS_STATE_DB: '0',
        REDIS_STATE_ENABLE_TLS: '0',
      },
    }),
    null,
    'REDIS_STATE_PASSWORD alone must NOT trigger dual-Redis when URL and HOST are unset/empty',
  )
  assert.equal(
    resolveRedisStateConfig({ env: { VM2API_REDIS_DISABLED: '1', REDIS_STATE_URL: 'redis://127.0.0.1:6380/0' } }),
    null,
  )

  const fromUrl = resolveRedisStateConfig({
    env: {
      VM2API_REDIS_STATE_URL: 'rediss://:pref@state.internal:6380/2',
      REDIS_STATE_URL: 'redis://127.0.0.1:6380/0',
      VM2API_REDIS_KEY_PREFIX: 'custom:',
    },
  })
  assert.equal(fromUrl.url, 'rediss://:pref@state.internal:6380/2')
  assert.equal(fromUrl.keyPrefix, 'custom:')

  const fromFields = resolveRedisStateConfig({
    env: {
      REDIS_STATE_HOST: '127.0.0.1',
      VM2API_REDIS_STATE_PORT: '6380',
      REDIS_STATE_PASSWORD: 'secret',
      REDIS_STATE_DB: '3',
      REDIS_STATE_ENABLE_TLS: '1',
    },
  })
  assert.equal(fromFields.host, '127.0.0.1')
  assert.equal(fromFields.port, 6380)
  assert.equal(fromFields.password, 'secret')
  assert.equal(fromFields.db, 3)
  assert.deepEqual(fromFields.tls, {})
  assert.equal(fromFields.keyPrefix, 'vm2api:')

  // Canonical endpoint equivalence prevents duplicate connections when REDIS_STATE_URL aliases REDIS_URL
  const cacheUrlA = resolveRedisConfig({ env: { REDIS_URL: 'redis://:pw@127.0.0.1:6379' } })
  const cacheUrlB = resolveRedisStateConfig({ env: { REDIS_STATE_URL: 'redis://:pw@127.0.0.1:6379/0' } })
  const cacheFields = resolveRedisConfig({
    env: { REDIS_HOST: '127.0.0.1', REDIS_PORT: '6379', REDIS_PASSWORD: 'pw', REDIS_DB: '0' },
  })
  assert.equal(isSameRedisConfig(cacheUrlA, cacheUrlB), true)
  assert.equal(isSameRedisConfig(cacheUrlB, cacheFields), true)
  assert.equal(
    isSameRedisConfig(
      { url: 'redis://[::1]:6379/', keyPrefix: 'vm2api:' },
      { host: '::1', port: 6379, db: 0, keyPrefix: 'vm2api:' },
    ),
    true,
  )
  assert.equal(
    isSameRedisConfig(cacheUrlA, resolveRedisStateConfig({ env: { REDIS_STATE_URL: 'redis://:pw@127.0.0.1:6380/0' } })),
    false,
  )
  assert.equal(
    isSameRedisConfig(cacheUrlA, resolveRedisStateConfig({ env: { REDIS_STATE_URL: 'redis://:pw@127.0.0.1:6379/1' } })),
    false,
  )
  assert.equal(
    isSameRedisConfig(
      cacheUrlA,
      resolveRedisStateConfig({ env: { REDIS_STATE_URL: 'rediss://:pw@127.0.0.1:6379/0' } }),
    ),
    false,
  )
  assert.equal(
    isSameRedisConfig(
      { url: 'redis://127.0.0.1:6379/0', keyPrefix: 'a:' },
      { url: 'redis://127.0.0.1:6379/0', keyPrefix: 'b:' },
    ),
    false,
  )

  // Single-Redis / L1-only runtime aliases stateClient === client with dual_redis: false
  await closeCacheRuntime()
  try {
    const rt = await initCacheRuntime({ redisConfig: null, redisStateConfig: null })
    assert.equal(rt.stateClient, rt.client)
    assert.equal(rt.billing.stateCache, rt.client)
    assert.equal(rt.dashboard.stateCache, rt.client)
    assert.equal(rt.liveLogs.stateCache, rt.client)
    assert.equal(rt.concurrency.cache, rt.client)
    assert.equal(rt.stats().dual_redis, false)
  } finally {
    await closeCacheRuntime()
  }
})

test('Dual-Redis split routes stateful keys to stateClient and cache keys to cacheClient (including eviction, duplicates, cross-instance finish, and JEV pause)', async () => {
  const cacheRedis = createLiveMockRedis()
  const stateRedis = createLiveMockRedis()
  // Extend mock eval/set for lock SET NX, Lua release/renew, and BillingCache scripts
  const attachExtraRedis = (r) => {
    const origSet = r.set.bind(r)
    const origEval = r.eval.bind(r)
    r.get = async (k) => {
      const e = r.store.get(k)
      return e && e.type === 'str' ? e.value : null
    }
    r.pttl = async () => 30_000
    r.publish = async () => 1
    r.time = async () => [String(Math.floor(Date.now() / 1000)), '0']
    r.set = async (k, v, ...args) => {
      if (args.some((a) => String(a).toUpperCase() === 'NX') && r.store.has(k)) return null
      return origSet(k, v, ...args)
    }
    r.eval = async (script, numKeys, ...rest) => {
      const keys = rest.slice(0, numKeys)
      const args = rest.slice(numKeys)
      if (script.includes("redis.call('GET', KEYS[1]) == ARGV[1]")) {
        const cur = r.store.get(keys[0])?.value
        if (cur !== args[0]) return 0
        if (script.includes('PEXPIRE')) return r.pexpire(keys[0], Number(args[1]))
        return r.del(keys[0])
      }
      if (script.includes('HINCRBYFLOAT') && script.includes('SADD')) {
        const [hashKey, dirtyKey] = keys
        r.store.set(hashKey, { type: 'hash', value: { requests: args[0], cost: args[6] }, expiresAt: 0 })
        r.store.set(dirtyKey, { type: 'set', value: new Set([args[8]]), expiresAt: 0 })
        return 1
      }
      if (script.includes('local delta = tonumber(ARGV[1])')) {
        const cur = Number(r.store.get(keys[0])?.value || 0)
        const next = cur + Number(args[0])
        await origSet(keys[0], String(next), 'PX', Number(args[1]))
        return String(next)
      }
      return origEval(script, numKeys, ...rest)
    }
  }
  attachExtraRedis(cacheRedis)
  attachExtraRedis(stateRedis)

  const cacheClient = new MultiTierCacheClient({ redisConfig: null })
  cacheClient.redis = cacheRedis
  cacheClient.redisReady = true
  const stateClient = new MultiTierCacheClient({ redisConfig: null, enablePubSub: false })
  stateClient.redis = stateRedis
  stateClient.redisReady = true
  cacheClient.setLockClient(stateClient)

  const liveA = new LiveLogCache(cacheClient, { stateClient, reqTtlMs: 300_000, recentTtlMs: 15_000 })
  const liveB = new LiveLogCache(cacheClient, { stateClient, reqTtlMs: 300_000, recentTtlMs: 15_000 })

  try {
    // 1. LiveLogCache: live:inflight/live:req/live:recent -> cacheRedis; live:sess:conc -> stateRedis
    const t0 = Date.now()
    await liveA.startRequest('split_1', { started_at: t0, session_id: 's_split', model: 'claude' })
    await liveA.flushPending()
    assert.equal(cacheRedis.store.has('vm2api:live:req:split_1'), true)
    assert.equal(cacheRedis.store.has('vm2api:live:inflight'), true)
    assert.equal(cacheRedis.store.has('vm2api:live:sess:conc:s_split'), false)
    assert.equal(stateRedis.store.get('vm2api:live:sess:conc:s_split')?.value, '1')
    assert.equal(stateRedis.store.has('vm2api:live:req:split_1'), false)
    assert.equal((await liveA.getActiveSessionCounts(['s_split'])).get('s_split'), 1)

    // Duplicate pre-flush finishRequest must preserve stateConcFlushed and decrement exactly once
    await liveA.finishRequest('split_1', { status: 200, completed_at: t0 + 10 })
    await liveA.finishRequest('split_1', { status: 200, completed_at: t0 + 11 })
    await liveA.flushPending()
    assert.equal(cacheRedis.store.has('vm2api:live:req:split_1'), false)
    assert.equal(cacheRedis.store.has('vm2api:live:recent:req:split_1'), true)
    assert.equal(cacheRedis.store.has('vm2api:live:sess:conc:s_split'), false)
    assert.equal(stateRedis.store.has('vm2api:live:sess:conc:s_split'), false)

    // Post-flush duplicate finish must stay idempotent even when another request shares the session
    await liveA.startRequest('split_keep', { started_at: t0 + 20, session_id: 's_split', model: 'claude' })
    await liveA.flushPending()
    await liveA.finishRequest('split_1', { status: 200, completed_at: t0 + 21 })
    await liveA.flushPending()
    assert.equal(stateRedis.store.get('vm2api:live:sess:conc:s_split')?.value, '1')

    // Simulated volatile-lru eviction of live:inflight in cacheRedis must NOT leak live:sess:conc in stateRedis
    cacheRedis.store.delete('vm2api:live:inflight')
    await liveA.finishRequest('split_keep', { status: 200, completed_at: t0 + 30 })
    await liveA.flushPending()
    assert.equal(stateRedis.store.has('vm2api:live:sess:conc:s_split'), false)

    // Cross-instance finish (started on A, finished on B) decrements stateRedis once via removed === 1
    await liveA.startRequest('split_xinst', { started_at: t0 + 40, session_id: 's_xinst', model: 'claude' })
    await liveA.flushPending()
    assert.equal(stateRedis.store.get('vm2api:live:sess:conc:s_xinst')?.value, '1')
    await liveB.finishRequest('split_xinst', { session_id: 's_xinst', status: 200, completed_at: t0 + 50 })
    await liveB.flushPending()
    assert.equal(stateRedis.store.has('vm2api:live:sess:conc:s_xinst'), false)

    // Start + finish in same micro-batch (finish_unflushed) writes recent to cacheRedis and 0 keys to stateRedis
    const statePipesBefore = stateRedis.pipelineExecCount
    await liveA.startRequest('split_fast', { started_at: t0 + 60, session_id: 's_fast', model: 'claude' })
    await liveA.finishRequest('split_fast', { status: 200, completed_at: t0 + 61 })
    await liveA.flushPending()
    assert.equal(stateRedis.pipelineExecCount, statePipesBefore)
    assert.equal(cacheRedis.store.has('vm2api:live:recent:req:split_fast'), true)

    // High-concurrency unsampled start/finish touches stateRedis only
    const liveHc = new LiveLogCache(cacheClient, {
      stateClient,
      highConcurrencyMode: true,
      highConcurrencySampleRate: 10,
    })
    await liveHc.startRequest('hc_s1', { started_at: t0 + 70, session_id: 's_hc' }) // sampled (#1)
    await liveHc.startRequest('hc_s2', { started_at: t0 + 71, session_id: 's_hc' }) // unsampled (#2)
    await liveHc.flushPending()
    assert.equal(cacheRedis.store.has('vm2api:live:req:hc_s2'), false)
    assert.equal(stateRedis.store.get('vm2api:live:sess:conc:s_hc')?.value, '2')
    await liveHc.finishRequest('hc_s2', { status: 200, completed_at: t0 + 72 })
    await liveHc.finishRequest('hc_s1', { status: 200, completed_at: t0 + 73 })
    await liveHc.flushPending()
    assert.equal(stateRedis.store.has('vm2api:live:sess:conc:s_hc'), false)
    liveHc.clearLocal()

    // Independent fail-open: cacheRedis errors do NOT block live:sess:conc writes to stateRedis
    cacheRedis.failWrites = true
    try {
      await liveA.startRequest('split_cfail', { started_at: t0 + 80, session_id: 's_cfail', model: 'claude' })
      await liveA.flushPending()
      assert.equal(stateRedis.store.get('vm2api:live:sess:conc:s_cfail')?.value, '1')
      await liveA.finishRequest('split_cfail', { status: 200, completed_at: t0 + 81 })
      await liveA.flushPending()
      assert.equal(stateRedis.store.has('vm2api:live:sess:conc:s_cfail'), false)
    } finally {
      cacheRedis.failWrites = false
    }

    // 2. BillingCache: billing:bal:* -> cacheRedis; billing:keyusage:* & billing:rl:* -> stateRedis; epoch:* -> cacheRedis
    const billing = new BillingCache(cacheClient, { stateClient })
    await billing.setUserBalance('u_split', 50)
    await billing.accumulateKeyUsage('k_split', { requests: 3, cost: 1.5 })
    await billing.recordKeyWindowUsage('k_split', '1h', 2.5, 60_000)
    assert.equal(cacheRedis.store.has('vm2api:billing:bal:u_split'), true)
    assert.equal(stateRedis.store.has('vm2api:billing:bal:u_split'), false)
    assert.equal(stateRedis.store.has('vm2api:billing:keyusage:delta:k_split'), true)
    assert.equal(stateRedis.store.has('vm2api:billing:keyusage:dirty'), true)
    assert.equal(cacheRedis.store.has('vm2api:billing:keyusage:dirty'), false)
    assert.equal(stateRedis.store.has('vm2api:billing:rl:k_split:1h'), true)
    assert.equal(cacheRedis.store.has('vm2api:billing:rl:k_split:1h'), false)

    await billing.invalidateApiKey('k_split')
    assert.equal(cacheRedis.store.has('vm2api:epoch:billing:rl:k_split:'), true)
    assert.equal(
      [...stateRedis.store.keys()].some((k) => k.startsWith('vm2api:epoch:')),
      false,
      'epoch:* must never be written to redis-state',
    )
    const afterInvRl = await billing.recordKeyWindowUsage('k_split', '1h', 1.0, 60_000)
    assert.equal(afterInvRl, 1.0, 'versioned billing:rl:* key must reset after epoch bump on redis-cache')
    assert.equal(
      [...cacheRedis.store.keys()].some((k) => !k.startsWith('vm2api:epoch:') && k.includes('billing:rl:')),
      false,
      'versioned billing:rl:* key must stay on redis-state',
    )
    assert.ok(
      [...stateRedis.store.keys()].some((k) => k.startsWith('vm2api:v:') && k.endsWith(':billing:rl:k_split:1h')),
      'versioned billing:rl:* key must be created in redis-state after epoch bump',
    )

    // 3. DashboardCache (dash:* -> cacheRedis, leader:lock:* -> stateRedis) & delegated lock:* -> stateRedis
    const dash = new DashboardCache(cacheClient, { stateClient })
    await dash.getOrSetSWR('stats', { k: 1 }, async () => ({ ok: true }), { freshTtlMs: 5_000, ttlMs: 15_000 })
    assert.ok([...cacheRedis.store.keys()].some((k) => k.startsWith('vm2api:dash:stats:')))
    assert.equal(
      [...stateRedis.store.keys()].some((k) => k.startsWith('vm2api:dash:')),
      false,
    )
    const leader = await dash.acquireLeaderLock('agg-split', 10_000)
    assert.equal(leader.acquired, true)
    assert.equal(stateRedis.store.has('vm2api:leader:lock:agg-split'), true)
    assert.equal(cacheRedis.store.has('vm2api:leader:lock:agg-split'), false)
    assert.equal(await dash.renewLeaderLock('agg-split', leader.token, 15_000), true)
    assert.equal(await dash.releaseLeaderLock('agg-split', leader.token), true)
    assert.equal(stateRedis.store.has('vm2api:leader:lock:agg-split'), false)

    const oauthLock = await cacheClient.acquireDistributedLock('oauth_refresh:codex:vm1', { ttlMs: 10_000 })
    assert.equal(oauthLock.acquired, true)
    assert.equal(stateRedis.store.has('vm2api:lock:oauth_refresh:codex:vm1'), true)
    assert.equal(cacheRedis.store.has('vm2api:lock:oauth_refresh:codex:vm1'), false)
    assert.equal(await cacheClient.renewDistributedLock('oauth_refresh:codex:vm1', oauthLock, 12_000), true)
    assert.equal(await cacheClient.releaseDistributedLock('oauth_refresh:codex:vm1', oauthLock), true)
    assert.equal(stateRedis.store.has('vm2api:lock:oauth_refresh:codex:vm1'), false)

    // When redis-cache is down/circuit-open while redis-state is healthy, hasLockRedis stays true
    // and withCredentialRefreshLock still acquires the distributed lock on redis-state.
    cacheClient._cbOpenUntil = Date.now() + 60_000
    assert.equal(cacheClient.hasRedis, false)
    assert.equal(cacheClient.hasLockRedis, true)
    let sawLockCacheDown = false
    try {
      await withCredentialRefreshLock(
        'codex:vm-cache-down',
        async () => {
          sawLockCacheDown =
            stateRedis.store.has('vm2api:lock:oauth_refresh:codex:vm-cache-down') &&
            !cacheRedis.store.has('vm2api:lock:oauth_refresh:codex:vm-cache-down')
        },
        { cacheClient, ttlMs: 5_000, waitMs: 100 },
      )
    } finally {
      cacheClient._cbOpenUntil = 0
    }
    assert.equal(sawLockCacheDown, true, 'OAuth lock must stay on redis-state when redis-cache circuit is open')
    assert.equal(stateRedis.store.has('vm2api:lock:oauth_refresh:codex:vm-cache-down'), false)

    // Conversely, when redis-cache is healthy but redis-state is down, hasLockRedis is false (fail-open).
    stateClient.redisReady = false
    assert.equal(cacheClient.hasRedis, true)
    assert.equal(cacheClient.hasLockRedis, false)
    try {
      const res = await withCredentialRefreshLock('codex:vm-state-down', async () => 'local-ok', {
        cacheClient,
        ttlMs: 5_000,
        waitMs: 50,
      })
      assert.equal(res, 'local-ok')
    } finally {
      stateClient.redisReady = true
    }

    // 4. ConcurrencyCache(stateClient) keeps sticky:* on stateRedis
    const conc = new ConcurrencyCache(stateClient)
    await conc.setSticky('sess-sticky-1', { vm: 'vm-1' }, { ttlMs: 60_000 })
    assert.equal(stateRedis.store.has('vm2api:sticky:sess-sticky-1'), true)
    assert.equal(cacheRedis.store.has('vm2api:sticky:sess-sticky-1'), false)

    // 5. JEV intercept: risk:jev:pause:* -> stateRedis, risk:jev:verdict:* -> cacheRedis
    const rtMock = { client: cacheClient, stateClient }
    const jevCfg = {
      enabled: true,
      hard_regex_enabled: false,
      base_url: 'http://127.0.0.1:9',
      api_keys: ['sk-jev-split-1', 'sk-jev-split-2'],
      model: 'jev-latest',
      timeout_ms: 500,
      dedup_sec: 60,
      cache: rtMock,
    }
    let firstHit = true
    const verdict = await classifyJev(
      'dual redis jev routing probe',
      jevCfg,
      async () => {
        if (firstHit) {
          firstHit = false
          return { ok: false, status: 429 }
        }
        return { ok: true, json: async () => ({ answers: { usage_policy: { noul: 0.95 } } }) }
      },
      t0 + 500,
    )
    assert.equal(verdict.action, 'pass')
    await new Promise((r) => setTimeout(r, 10))
    assert.equal(
      [...stateRedis.store.keys()].filter((k) => k.startsWith('vm2api:risk:jev:pause:')).length,
      1,
      'risk:jev:pause:* must be stored in redis-state',
    )
    assert.equal(
      [...cacheRedis.store.keys()].filter((k) => k.startsWith('vm2api:risk:jev:pause:')).length,
      0,
      'risk:jev:pause:* must NOT be stored in redis-cache',
    )
    assert.equal(
      [...cacheRedis.store.keys()].filter((k) => k.includes('risk:jev:verdict:')).length,
      1,
      'risk:jev:verdict:* must be stored in redis-cache',
    )
    assert.equal(
      [...stateRedis.store.keys()].filter((k) => k.includes('risk:jev:verdict:')).length,
      0,
      'risk:jev:verdict:* must NOT be stored in redis-state',
    )
    const invEvents = []
    cacheClient.onInvalidate((ev) => invEvents.push(ev))
    await resumePausedJevKeys(jevCfg, '', t0 + 600, { cache: rtMock })
    await new Promise((r) => setTimeout(r, 10))
    assert.equal([...stateRedis.store.keys()].filter((k) => k.startsWith('vm2api:risk:jev:pause:')).length, 0)
    assert.ok(invEvents.some((ev) => Array.isArray(ev.keys) && ev.keys.some((k) => k.startsWith('risk:jev:pause:'))))
  } finally {
    liveA.clearLocal()
    liveB.clearLocal()
    await cacheClient.close()
    await stateClient.close()
  }
})

test('resolveRedisStateConfig disables loopback fallback when primary Redis is external and honors disabled flag', () => {
  assert.equal(
    resolveRedisStateConfig({
      env: {
        REDIS_URL: 'redis://:secret@redis.example.com:6379/0',
        REDIS_STATE_HOST: '127.0.0.1',
        REDIS_STATE_PORT: '6380',
      },
    }),
    null,
  )

  assert.equal(
    resolveRedisStateConfig({
      env: {
        REDIS_HOST: '10.20.30.40',
        REDIS_STATE_HOST: 'localhost',
        REDIS_STATE_PORT: '6380',
      },
    }),
    null,
  )

  assert.equal(
    resolveRedisStateConfig({
      env: {
        VM2API_REDIS_STATE_DISABLED: '1',
        REDIS_STATE_URL: 'redis://127.0.0.1:6380/0',
      },
    }),
    null,
  )

  const localDual = resolveRedisStateConfig({
    env: {
      REDIS_URL: 'redis://:secret@127.0.0.1:6379/0',
      REDIS_STATE_HOST: '127.0.0.1',
      REDIS_STATE_PORT: '6380',
      REDIS_STATE_PASSWORD: 'secret',
    },
  })
  assert.equal(localDual?.host, '127.0.0.1')
  assert.equal(localDual?.port, 6380)

  const explicitOverride = resolveRedisStateConfig({
    env: {
      REDIS_URL: 'redis://:secret@redis.example.com:6379/0',
      VM2API_REDIS_STATE_HOST: '127.0.0.1',
      REDIS_STATE_PORT: '6380',
    },
  })
  assert.equal(explicitOverride?.host, '127.0.0.1')
  assert.equal(explicitOverride?.port, 6380)
})
