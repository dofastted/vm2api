/**
 * Live Redis 8 + PostgreSQL multi-tier cache integration test suite (Tier 4).
 *
 * Verifies:
 *   1. L1 + L2 Redis hits, singleflight coalescing, and redis ping metrics
 *   2. 20-way concurrent Redis Lua atomic balance deduction (BillingCache)
 *   3. 20-way concurrent Redis ZSET + server TIME concurrency slots (ConcurrencyCache)
 *   4. Cross-instance invalidation via Redis Pub/Sub (Client A -> Client B < 200ms)
 *   5. Cross-instance invalidation via PG LISTEN/NOTIFY when Redis is disabled
 *   6. Fail-open resilience when Redis disconnects mid-flight + recovery
 *
 * Runs when VM2API_TEST_REDIS_URL (and/or VM2API_TEST_PG_URL) is set; skips cleanly otherwise.
 */
import test from 'node:test'
import assert from 'node:assert/strict'
import {
  ALL_CACHE_PREFIXES,
  ApiKeyCache,
  BillingCache,
  ConcurrencyCache,
  DashboardCache,
  LiveLogCache,
  MultiTierCacheClient,
  SchedulerCache,
  closeCacheRuntime,
  initCacheRuntime,
} from '../../src/lib/cache/index.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { applyPgMigrations } from '../../src/lib/db/pg/migrations-runner.mjs'
import { withCredentialRefreshLock } from '../../src/lib/oauth/oauth-credentials.mjs'
import { CodexRuntimeStore } from '../../src/lib/pool/codex-runtime-store.mjs'
import { classifyJev, resumePausedJevKeys } from '../../src/lib/protocol/jev-intercept.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { StickyRepo } from '../../src/lib/db/repos/sticky-repo.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

const REDIS_URL = process.env.VM2API_TEST_REDIS_URL || ''
const REDIS_STATE_URL = process.env.VM2API_TEST_REDIS_STATE_URL || ''
const PG_URL = process.env.VM2API_TEST_PG_URL || ''

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms))
}

test('Redis 8 L1+L2 hits, Lua atomic billing deduction, ZSET TIME concurrency slots, and Pub/Sub cross-instance invalidation', {
  skip: !REDIS_URL,
}, async () => {
  const prefix = `vm2api_t4_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const clientA = new MultiTierCacheClient({
    redisConfig: {
      url: REDIS_URL,
      keyPrefix: prefix,
      connectTimeout: 3000,
      commandTimeout: 2000,
      maxRetriesPerRequest: 1,
    },
  })
  const clientB = new MultiTierCacheClient({
    redisConfig: {
      url: REDIS_URL,
      keyPrefix: prefix,
      connectTimeout: 3000,
      commandTimeout: 2000,
      maxRetriesPerRequest: 1,
    },
  })

  try {
    await clientA.connect()
    await clientB.connect()
    assert.equal(clientA.hasRedis, true)
    assert.equal(clientB.hasRedis, true)

    const ping = await clientA.pingRedis()
    assert.equal(ping.ok, true)
    assert.ok(ping.latencyMs >= 0)

    // 1. Cross-tier L1/L2 hit: A writes -> B reads from L2 Redis -> promotes to B's L1
    await clientA.set('item:shared', { v: 'hello-redis' }, { ttlMs: 30_000 })
    const bFirst = await clientB.get('item:shared')
    assert.equal(bFirst.hit, true)
    assert.equal(bFirst.tier, 'l2')
    assert.deepEqual(bFirst.value, { v: 'hello-redis' })

    const bSecond = await clientB.get('item:shared')
    assert.equal(bSecond.hit, true)
    assert.equal(bSecond.tier, 'l1')

    // 2. Cross-instance Pub/Sub invalidation: A invalidates -> B's L1 is evicted automatically
    const akA = new ApiKeyCache(clientA, { ttlMs: 30_000 })
    const akB = new ApiKeyCache(clientB, { ttlMs: 30_000 })
    akB.putSync('hash_pubsub_1', { id: 'key_ps', status: 'active' })
    assert.equal(akB.getSync('hash_pubsub_1').hit, true)

    await akA.invalidateByHash('hash_pubsub_1', 'rotated')
    let evicted = false
    for (let i = 0; i < 30; i += 1) {
      if (!akB.getSync('hash_pubsub_1').hit) {
        evicted = true
        break
      }
      await sleep(25)
    }
    assert.equal(evicted, true, 'Client B L1 must be evicted via Redis Pub/Sub')

    // 3. 20-way concurrent Redis Lua atomic balance deduction (no race / lost updates!)
    const billingA = new BillingCache(clientA, { ttlMs: 60_000, jitterMs: 1_000 })
    const billingB = new BillingCache(clientB, { ttlMs: 60_000, jitterMs: 1_000 })
    await billingA.setUserBalance('u_lua_1', 100.0)

    await Promise.all(
      Array.from({ length: 20 }, (_, i) => (i % 2 === 0 ? billingA : billingB).deductUserBalance('u_lua_1', 1.5)),
    )
    // Bypass L1 by checking fresh L2 read from a brand-new lookup after clearing B's L1
    clientB.l1.clear()
    const remaining = await billingB.getUserBalance('u_lua_1', async () => -999)
    assert.ok(Math.abs(remaining - 70.0) < 1e-6, `expected exact 70.0 after 20x1.5 Lua deductions, got ${remaining}`)

    // 3b. Real Redis 8 two-phase BillingCache dirty-set claim + ack (validates Lua scripts against Redis 8)
    await billingA.accumulateKeyUsage('e2e_k1', { requests: 2, tokens_in: 120, cost: 2.5 })
    const poppedUsage = await billingB.popDirtyKeyUsage(50)
    assert.equal(poppedUsage.length, 1)
    assert.equal(poppedUsage[0].keyId, 'e2e_k1')
    assert.equal(poppedUsage[0].requests, 2)
    assert.ok(Math.abs(poppedUsage[0].cost - 2.5) < 1e-9)
    assert.equal((await billingA.popDirtyKeyUsage(50)).length, 0)

    // 4. 20-way concurrent Redis ZSET + server TIME concurrency slot cap
    const concA = new ConcurrencyCache(clientA, { slotTtlSec: 30 })
    const concB = new ConcurrencyCache(clientB, { slotTtlSec: 30 })
    const attempts = await Promise.all(
      Array.from({ length: 20 }, (_, i) => (i % 2 === 0 ? concA : concB).acquire('acct:lua-cap', `req-${i}`, 5, 30)),
    )
    const granted = attempts.filter(Boolean).length
    assert.equal(granted, 5, `expected exactly 5 slots granted out of 20 concurrent attempts, got ${granted}`)
    assert.equal(await concA.count('acct:lua-cap', 30), 5)

    // Release 2 granted slots and verify 2 new acquires succeed
    const grantedIds = attempts.map((ok, i) => (ok ? `req-${i}` : null)).filter(Boolean)
    await concA.release('acct:lua-cap', grantedIds[0])
    await concB.release('acct:lua-cap', grantedIds[1])
    assert.equal(await concB.count('acct:lua-cap', 30), 3)
    assert.equal(await concA.acquire('acct:lua-cap', 'req-new-1', 5, 30), true)
    assert.equal(await concB.acquire('acct:lua-cap', 'req-new-2', 5, 30), true)
    assert.equal(await concA.acquire('acct:lua-cap', 'req-over', 5, 30), false)

    // Refresh slot stays valid
    assert.equal(await concA.refresh('acct:lua-cap', 'req-new-1', 30), true)

    // 5. Fail-open resilience: disconnect Redis client mid-flight and confirm cache operations degrade to L1 without throwing
    clientA.redis.disconnect()
    clientA.redisReady = false
    await clientA.set('failopen:k', { ok: true }, { ttlMs: 10_000 })
    const foRes = await clientA.get('failopen:k')
    assert.equal(foRes.hit, true)
    assert.equal(foRes.tier, 'l1')
    assert.deepEqual(foRes.value, { ok: true })
  } finally {
    await clientA.close()
    await clientB.close()
  }
})

test('PG LISTEN/NOTIFY cross-instance invalidation works when Redis is disabled and self-heals on disconnect', {
  skip: !PG_URL,
}, async () => {
  const pool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 6 })
  const clientA = new MultiTierCacheClient({ redisConfig: null })
  const clientB = new MultiTierCacheClient({
    redisConfig: null,
    cacheConfig: { disabled: false, l1MaxItems: 256, defaultTtlMs: 30_000, pgNotifyRetryBaseMs: 50 },
  })
  try {
    await clientA.connect({ pgPool: pool })
    await clientB.connect({ pgPool: pool })
    assert.equal(clientA.stats().mode, 'l1+pg_notify')
    assert.equal(clientB.stats().mode, 'l1+pg_notify')

    clientB.setL1('notify:key1', { v: 1 }, 30_000)
    assert.equal(clientB.getL1('notify:key1').hit, true)

    await clientA.invalidate({ keys: ['notify:key1'] })
    let evicted = false
    for (let i = 0; i < 30; i += 1) {
      if (!clientB.getL1('notify:key1').hit) {
        evicted = true
        break
      }
      await sleep(25)
    }
    assert.equal(evicted, true, 'Client B L1 must be evicted via PG LISTEN/NOTIFY')

    // Cache an entry on Client B BEFORE disconnect to verify missed notifications during disconnect
    // do not leave stale L1 entries after reconnect.
    clientB.setL1('notify:stale_during_disconnect', { status: 'active' }, 30_000)
    assert.equal(clientB.getL1('notify:stale_during_disconnect').hit, true)

    // Terminate Client B's PG backend session and verify automatic release(true) + backoff reconnect
    const pidRes = await clientB.pgNotifyClient.query('SELECT pg_backend_pid() AS pid')
    const oldPid = Number(pidRes.rows?.[0]?.pid)
    assert.ok(oldPid > 0)
    await pool.query('SELECT pg_terminate_backend($1)', [oldPid])

    // While Client B is disconnected, Client A emits an invalidation that B cannot receive over PG NOTIFY
    await clientA.invalidate({ keys: ['notify:stale_during_disconnect'] })

    let reconnected = false
    for (let i = 0; i < 60; i += 1) {
      if (clientB.pgNotifyClient) {
        try {
          const nextPid = Number((await clientB.pgNotifyClient.query('SELECT pg_backend_pid() AS pid')).rows?.[0]?.pid)
          if (nextPid > 0 && nextPid !== oldPid) {
            reconnected = true
            break
          }
        } catch {}
      }
      await sleep(50)
    }
    assert.equal(reconnected, true, 'Client B pgNotifyClient must reconnect with a fresh PG backend after termination')
    assert.equal(
      clientB.getL1('notify:stale_during_disconnect').hit,
      false,
      'Client B must clear L1 entries cached before disconnect once PG LISTEN reconnects',
    )

    // Cross-instance invalidation works again after reconnect
    clientB.setL1('notify:key2', { v: 2 }, 30_000)
    await clientA.invalidate({ keys: ['notify:key2'] })
    let evictedAfterReconnect = false
    for (let i = 0; i < 30; i += 1) {
      if (!clientB.getL1('notify:key2').hit) {
        evictedAfterReconnect = true
        break
      }
      await sleep(25)
    }
    assert.equal(evictedAfterReconnect, true, 'Client B L1 must receive PG NOTIFY again after automatic reconnect')
  } finally {
    await clientA.close()
    await clientB.close()
    await pool.end()
  }
})

test('CodexRuntimeStore propagates critical park from Instance A to Instance B via real PG 18 + Redis 8 Pub/Sub', {
  skip: !PG_URL || !REDIS_URL,
}, async () => {
  const schema = `codex_rt_e2e_${Date.now()}_${Math.floor(Math.random() * 1e5)}`
  const adminPool = createPgPool(resolvePgConfig({ connectionString: PG_URL }), { maxOverride: 4 })
  await adminPool.query(`CREATE SCHEMA "${schema}"`)
  const u = new URL(PG_URL)
  u.searchParams.set('options', `-c search_path=${schema}`)
  const pool = createPgPool(resolvePgConfig({ connectionString: u.toString() }), { maxOverride: 6 })

  const prefix = `vm2api_codex_rt_${Date.now()}_${Math.floor(Math.random() * 1e4)}:`
  const redisCfg = {
    url: REDIS_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }
  const clientA = new MultiTierCacheClient({ redisConfig: redisCfg })
  const clientB = new MultiTierCacheClient({ redisConfig: redisCfg })
  let storeA = null
  let storeB = null

  try {
    await applyPgMigrations(pool)
    await clientA.connect({ pgPool: pool })
    await clientB.connect({ pgPool: pool })
    const schedA = new SchedulerCache(clientA, { pgPool: pool })
    const schedB = new SchedulerCache(clientB, { pgPool: pool })
    storeA = new CodexRuntimeStore({
      pgPool: pool,
      cacheRuntime: { client: clientA, scheduler: schedA },
      flushIntervalMs: 50,
    })
    storeB = new CodexRuntimeStore({
      pgPool: pool,
      cacheRuntime: { client: clientB, scheduler: schedB },
      flushIntervalMs: 50,
    })

    const now = Date.now()
    storeA.put(
      'vm-codex-sync-1',
      {
        vm_id: 'vm-codex-sync-1',
        chatgpt_account_id: 'acct-sync-1',
        email: 'sync@example.com',
        plan_type: 'pro',
        extra: { codex_5h_used_percent: 98 },
        used_5h_pct: 98,
        used_7d_pct: 40,
        limited_until_ms: now + 300_000,
        temp_unschedulable_until_ms: now + 300_000,
        temp_unschedulable_reason: 'quota_5h_local',
        usage_updated_at: new Date(now).toISOString(),
        updated_at: new Date(now).toISOString(),
      },
      { critical: true, now },
    )
    await storeA.flush()

    // Redis L2 key must exist
    const rawRedis = await clientB.getRaw('quota:codex:vm-codex-sync-1')
    assert.ok(rawRedis && JSON.parse(rawRedis).used_5h_pct === 98, 'Redis L2 must contain quota:codex:<vmId>')

    // Instance B L1 must auto-refresh from PG via Redis Pub/Sub `sched:` invalidation
    let synced = null
    for (let i = 0; i < 40; i += 1) {
      const hit = storeB.get('vm-codex-sync-1')
      if (hit?.used_5h_pct === 98 && hit?.temp_unschedulable_reason === 'quota_5h_local') {
        synced = hit
        break
      }
      await sleep(25)
    }
    assert.ok(synced, 'Instance B CodexRuntimeStore must receive Instance A park via PG 18 + Redis 8 Pub/Sub')
    assert.equal(synced.plan_type, 'pro')
    assert.equal(synced.limited_until_ms, now + 300_000)
  } finally {
    await storeA?.close?.()
    await storeB?.close?.()
    await clientA.close()
    await clientB.close()
    await pool.end()
    await adminPool.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`).catch(() => {})
    await adminPool.end()
  }
})

test('Codex OAuth distributed refresh lock, leader lock delegation, and cluster-wide ConcurrencyCache Codex inflight/rpm across Instance A & B', {
  skip: !REDIS_URL,
}, async () => {
  const prefix = `vm2api_phase_c_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const redisCfg = {
    url: REDIS_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }
  const clientA = new MultiTierCacheClient({ redisConfig: redisCfg })
  const clientB = new MultiTierCacheClient({ redisConfig: redisCfg })

  try {
    await clientA.connect()
    await clientB.connect()
    assert.equal(clientA.hasRedis, true)
    assert.equal(clientB.hasRedis, true)

    // 1. Multi-instance Codex OAuth refresh serialization via Redis SET NX PX + Lua release
    let active = 0
    let maxActive = 0
    const completed = []
    await Promise.all(
      [
        ['A-1', clientA],
        ['B-1', clientB],
        ['A-2', clientA],
        ['B-2', clientB],
      ].map(([label, client]) =>
        withCredentialRefreshLock(
          'codex:vm-lock-e2e',
          async () => {
            active += 1
            if (active > maxActive) maxActive = active
            await sleep(75)
            completed.push(label)
            active -= 1
            return label
          },
          { cacheClient: client, ttlMs: 5_000, waitMs: 4_000, retryDelayMs: 20 },
        ),
      ),
    )
    assert.equal(maxActive, 1, `expected strict cross-instance serialization (maxActive=1), got ${maxActive}`)
    assert.equal(completed.length, 4)

    // 2. Owner-checked Lua release & renew prevent wrong-owner unlock
    const lockA = await clientA.acquireDistributedLock('oauth_refresh:codex:vm-owner-test', { ttlMs: 5_000 })
    assert.equal(lockA.acquired, true)
    assert.equal(lockA.backend, 'redis')
    const lockBContended = await clientB.acquireDistributedLock('oauth_refresh:codex:vm-owner-test', {
      ttlMs: 5_000,
      waitMs: 0,
    })
    assert.equal(lockBContended.acquired, false)
    assert.equal(
      await clientB.releaseDistributedLock('oauth_refresh:codex:vm-owner-test', 'forged:token'),
      false,
      'non-owner must not release another instance lock',
    )
    assert.equal(await clientA.renewDistributedLock('oauth_refresh:codex:vm-owner-test', lockA, 8_000), true)
    assert.equal(await clientA.releaseDistributedLock('oauth_refresh:codex:vm-owner-test', lockA), true)
    const lockBAfter = await clientB.acquireDistributedLock('oauth_refresh:codex:vm-owner-test', { ttlMs: 5_000 })
    assert.equal(lockBAfter.acquired, true)
    assert.equal(await clientB.releaseDistributedLock('oauth_refresh:codex:vm-owner-test', lockBAfter), true)

    // 2b. Fail-closed on Redis-confirmed active lock contention (never double-spend single-use RT)
    const heldLock = await clientA.acquireDistributedLock('oauth_refresh:codex:vm-contended', { ttlMs: 5_000 })
    assert.equal(heldLock.acquired, true)
    let contendedFnRan = 0
    await assert.rejects(
      () =>
        withCredentialRefreshLock(
          'codex:vm-contended',
          async () => {
            contendedFnRan += 1
            return 'must-not-run'
          },
          { cacheClient: clientB, ttlMs: 5_000, waitMs: 120, retryDelayMs: 25 },
        ),
      (err) => err?.code === 'oauth_refresh_lock_busy' && err?.retryable === true,
    )
    assert.equal(contendedFnRan, 0, 'contended waiter must NOT execute refresh fn while peer holds Redis lock')

    // 2c. Transient Redis error AFTER observing contention must remain fail-closed (never fail-open mid-wait)
    const origSet = clientB.redis.set.bind(clientB.redis)
    let setCalls = 0
    clientB.redis.set = async (...args) => {
      setCalls += 1
      if (setCalls === 1) return origSet(...args) // returns null (contended)
      throw new Error('Command timed out')
    }
    try {
      await assert.rejects(
        () =>
          withCredentialRefreshLock(
            'codex:vm-contended',
            async () => {
              contendedFnRan += 1
              return 'must-not-run'
            },
            { cacheClient: clientB, ttlMs: 5_000, waitMs: 500, retryDelayMs: 15 },
          ),
        (err) => err?.code === 'oauth_refresh_lock_busy' && err?.retryable === true,
      )
      assert.equal(contendedFnRan, 0, 'mid-wait Redis error after contention must NOT fail-open')
    } finally {
      clientB.redis.set = origSet
    }
    assert.equal(await clientA.releaseDistributedLock('oauth_refresh:codex:vm-contended', heldLock), true)

    // 3. DashboardCache leader lock delegation shares the same SSOT primitive
    const dashA = new DashboardCache(clientA)
    const dashB = new DashboardCache(clientB)
    const leaderA = await dashA.acquireLeaderLock('codex-rollup', 10_000)
    assert.equal(leaderA.acquired, true)
    const leaderB = await dashB.acquireLeaderLock('codex-rollup', 10_000)
    assert.equal(leaderB.acquired, false)
    assert.equal(await dashA.renewLeaderLock('codex-rollup', leaderA.token, 15_000), true)
    assert.equal(await dashA.releaseLeaderLock('codex-rollup', leaderA.token), true)
    const leaderBAfter = await dashB.acquireLeaderLock('codex-rollup', 10_000)
    assert.equal(leaderBAfter.acquired, true)
    assert.equal(await dashB.releaseLeaderLock('codex-rollup', leaderBAfter.token), true)

    // 4. Cluster-wide ConcurrencyCache Codex inflight + RPM aggregation across Instance A & B
    const concA = new ConcurrencyCache(clientA, { slotTtlSec: 60 })
    const concB = new ConcurrencyCache(clientB, { slotTtlSec: 60 })
    assert.equal(await concA.acquire('codex:vm-obs-1', 'hop-a1', 10_000, 60), true)
    assert.equal(await concA.acquire('codex:vm-obs-1', 'hop-a2', 10_000, 60), true)
    assert.equal(await concB.acquire('codex:vm-obs-1', 'hop-b1', 10_000, 60), true)
    // RPM is counted in 60s buckets of Redis time. Start this block at least 10s before a bucket
    // ends, so the three observations and both reads land in one bucket; otherwise a read just past
    // the boundary sees 0.
    const intoMinute = Number((await clientA.redis.time())[0]) % 60
    if (intoMinute >= 50) await new Promise((resolve) => setTimeout(resolve, (61 - intoMinute) * 1000))
    await concA.recordRpmObservation('codex', 'vm-obs-1')
    await concA.recordRpmObservation('codex', 'vm-obs-1')
    await concB.recordRpmObservation('codex', 'vm-obs-1')

    const inflightMap = await concB.getBatchConcurrency('codex', ['vm-obs-1', 'vm-obs-idle'], { fresh: true })
    assert.equal(inflightMap.get('vm-obs-1'), 3)
    assert.equal(inflightMap.get('vm-obs-idle'), 0)
    const rpmMap = await concA.getBatchRpmCounts('codex', ['vm-obs-1', 'vm-obs-idle'])
    assert.equal(rpmMap.get('vm-obs-1'), 3)
    assert.equal(rpmMap.get('vm-obs-idle'), 0)

    await concA.release('codex:vm-obs-1', 'hop-a1')
    await concA.release('codex:vm-obs-1', 'hop-a2')
    await concB.release('codex:vm-obs-1', 'hop-b1')
    const afterRelease = await concA.getBatchConcurrency('codex', ['vm-obs-1'], { fresh: true })
    assert.equal(afterRelease.get('vm-obs-1'), 0)
    const rpmAfterRelease = await concB.getBatchRpmCounts('codex', ['vm-obs-1'])
    assert.equal(rpmAfterRelease.get('vm-obs-1'), 3)

    // 5. Fail-open when Redis disconnects mid-flight
    clientA.redis.disconnect()
    clientA.redisReady = false
    const failOpenResult = await withCredentialRefreshLock('codex:vm-failopen', async () => 'ok-failopen', {
      cacheClient: clientA,
      ttlMs: 2_000,
      waitMs: 500,
    })
    assert.equal(failOpenResult, 'ok-failopen')
  } finally {
    await clientA.close()
    await clientB.close()
  }
})

test('Phase 4 Redis 8 hardening: quota prefix, billing PERSIST (TTL=-1), circuit breaker, SWR withMeta ETag, INFO, logs-summary alias, and EVALSHA NOSCRIPT', {
  skip: !REDIS_URL,
}, async () => {
  assert.ok(ALL_CACHE_PREFIXES.includes('quota:'), 'ALL_CACHE_PREFIXES must include quota:')
  const prefix = `vm2api_p4_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const redisCfg = {
    url: REDIS_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }
  const clientA = new MultiTierCacheClient({
    redisConfig: redisCfg,
    cacheConfig: {
      disabled: false,
      l1MaxItems: 256,
      defaultTtlMs: 30_000,
      circuitFailureThreshold: 3,
      circuitCooldownsMs: [80, 160, 320],
    },
  })
  const clientB = new MultiTierCacheClient({ redisConfig: redisCfg })

  try {
    await clientA.connect()
    await clientB.connect()
    const rawRedis = clientA.redis

    // 1. BillingCache PERSIST strips pre-existing 86400s TTL on accumulate, claim (inflight), and reclaim
    const billing = new BillingCache(clientA, { inflightLeaseMs: 5_000 })
    const deltaKey = clientA.redisKey('billing:keyusage:delta:p4_k1')
    const inflightKey = clientA.redisKey('billing:keyusage:inflight:p4_k1')
    const dirtyKey = clientA.redisKey('billing:keyusage:dirty')
    const inflightZset = clientA.redisKey('billing:keyusage:inflight_zset')
    await rawRedis.hset(deltaKey, 'requests', '1')
    await rawRedis.expire(deltaKey, 86_400)
    await rawRedis.sadd(dirtyKey, 'p4_k1')
    await rawRedis.expire(dirtyKey, 86_400)

    await billing.accumulateKeyUsage('p4_k1', { requests: 2, cost: 1.25 })
    assert.equal(await rawRedis.ttl(deltaKey), -1, 'delta hash must have TTL=-1 (PERSIST)')
    assert.equal(await rawRedis.ttl(dirtyKey), -1, 'dirty set must have TTL=-1 (PERSIST)')

    // Keep inflight keys un-acked once by failing the ack pipeline, verifying CLAIM_KEY_USAGE_LUA PERSIST
    await rawRedis.hset(inflightKey, 'requests', '0')
    await rawRedis.expire(inflightKey, 86_400)
    const origPipe = rawRedis.pipeline.bind(rawRedis)
    let pipeCall = 0
    rawRedis.pipeline = (...args) => {
      pipeCall += 1
      const p = origPipe(...args)
      if (pipeCall === 2) {
        p.exec = async () => {
          throw new Error('simulated ack failure')
        }
      }
      return p
    }
    try {
      const claimed = await billing.popDirtyKeyUsage(10)
      assert.equal(claimed.length, 1)
      assert.equal(claimed[0].requests, 3)
    } finally {
      rawRedis.pipeline = origPipe
    }
    assert.equal(await rawRedis.ttl(inflightKey), -1, 'inflight hash must have TTL=-1 after CLAIM')
    assert.equal(await rawRedis.ttl(inflightZset), -1, 'inflight zset must have TTL=-1 after CLAIM')

    // Reclaim strips any legacy TTL on delta & dirty
    await rawRedis.hset(deltaKey, 'requests', '1')
    await rawRedis.expire(deltaKey, 86_400)
    await billing._reclaimInflightKeys(rawRedis, dirtyKey, inflightZset, ['p4_k1'])
    assert.equal(await rawRedis.ttl(deltaKey), -1, 'delta hash must have TTL=-1 after RECLAIM')
    assert.equal(await rawRedis.ttl(dirtyKey), -1, 'dirty set must have TTL=-1 after RECLAIM')
    const drained = await billing.popDirtyKeyUsage(10)
    assert.equal(drained.length, 1)
    assert.equal(drained[0].requests, 4)

    // 2. SWR withMeta caches ETag in L1+L2 and upgrades legacy { v, ts } envelopes
    const dashA = new DashboardCache(clientA)
    const dashB = new DashboardCache(clientB)
    let loads = 0
    const m1 = await dashA.getOrSetSWRWithMeta(
      'stats',
      { q: 'meta' },
      async () => {
        loads += 1
        return { total: 42 }
      },
      { freshTtlMs: 10_000, ttlMs: 30_000 },
    )
    assert.equal(loads, 1)
    assert.equal(m1.cacheStatus, 'miss')
    assert.ok(typeof m1.etag === 'string' && m1.etag.length > 8)
    const m2 = await dashA.getOrSetSWRWithMeta('stats', { q: 'meta' }, async () => ({ total: 99 }), {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
    })
    assert.equal(m2.cacheStatus, 'hit')
    assert.equal(m2.etag, m1.etag)
    const mB = await dashB.getOrSetSWRWithMeta('stats', { q: 'meta' }, async () => ({ total: 99 }), {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
    })
    assert.equal(mB.cacheStatus, 'hit')
    assert.equal(mB.etag, m1.etag)

    // Legacy { v, ts } envelope (no etag) written directly in L1 upgrades lazily on read
    clientA.setL1('dash:legacy:1', { v: { legacy: true }, ts: Date.now() }, 30_000)
    const leg = await clientA.getOrSetSWR('dash:legacy:1', async () => ({ legacy: false }), {
      freshTtlMs: 10_000,
      ttlMs: 30_000,
      withMeta: true,
    })
    assert.deepEqual(leg.value, { legacy: true })
    assert.ok(typeof leg.etag === 'string' && leg.etag.length > 8)
    assert.equal(clientA.getL1('dash:legacy:1').value.etag, leg.etag)

    // 3. logs-summary namespace alias evicts snapshotCache and bumps dash:logs-summary: epoch
    const snapKey = dashA.snapshotCache.buildKey('logs-summary', { range: '1h' })
    dashA.snapshotCache.set(snapKey, { count: 7 }, 30_000)
    assert.equal(dashA.snapshotCache.get(snapKey).hit, true)
    await dashA.invalidateNamespace('logs-summary')
    assert.equal(dashA.snapshotCache.get(snapKey).hit, false)

    // 4. getRedisInfo parses memory/stats/clients via 1-RTT single-section pipeline
    const info = await clientA.getRedisInfo()
    assert.ok(info && typeof info === 'object')
    assert.ok(info.used_memory > 0)
    assert.ok(info.connected_clients >= 1)
    assert.equal(typeof info.maxmemory_policy, 'string')
    assert.ok(info.evicted_keys >= 0)
    assert.ok(info.keyspace_hits >= 0)
    assert.ok(info.keyspace_misses >= 0)

    // 5. Real Redis 8 SCRIPT FLUSH + LiveLogCache EVALSHA NOSCRIPT recovery
    const live = new LiveLogCache(clientA, { reqTtlMs: 60_000, recentTtlMs: 15_000 })
    await live.startRequest('req_sha_1', {
      started_at: Date.now(),
      session_id: 'sess_sha_1',
      model: 'claude-sonnet-4-6',
    })
    await live.flushPending()
    await rawRedis.script('FLUSH')
    await live.finishRequest('req_sha_1', { status: 200, duration_ms: 55 })
    await live.flushPending()
    assert.equal(await rawRedis.exists(clientA.redisKey('live:req:req_sha_1')), 0)
    assert.equal(await rawRedis.exists(clientA.redisKey('live:sess:conc:sess_sha_1')), 0)
    assert.ok(await rawRedis.exists(clientA.redisKey('live:recent:req:req_sha_1')))

    // 6. Circuit breaker: corrupted JSON does NOT trip; 3 consecutive Redis errors trip; recovery invalidates L1
    const rBad = await clientA.resolveRedisKey('corrupt:k')
    await rawRedis.set(rBad, '{not-valid-json', 'PX', 10_000)
    const errBefore = clientA.l2Errors
    const badRes = await clientA.get('corrupt:k')
    assert.equal(badRes.hit, false)
    assert.equal(clientA.l2Errors, errBefore + 1)
    assert.equal(clientA.isCircuitOpen(), false, 'corrupted JSON must not trip circuit breaker')

    const origGet = rawRedis.get.bind(rawRedis)
    const origEval = rawRedis.eval.bind(rawRedis)
    rawRedis.get = async () => {
      throw new Error('ECONNRESET')
    }
    rawRedis.eval = async () => {
      throw new Error('ECONNRESET')
    }
    try {
      await clientA.getRaw('cb:probe1')
      await clientA.getRaw('cb:probe2')
      assert.equal(clientA.isCircuitOpen(), false)
      await clientA.getRaw('cb:probe3')
      assert.equal(clientA.isCircuitOpen(), true, '3 consecutive Redis failures must open circuit')
      assert.equal(clientA.hasRedis, false)
      assert.equal(clientA.stats().l2_redis.circuit_open, true)
      assert.equal(clientA.stats().l2_redis.circuit_trips, 1)
      // Trailing in-flight failures while circuit is already open must NOT double-trip or escalate cooldown
      const openUntilBefore = clientA._cbOpenUntil
      clientA._recordRedisFailure(openUntilBefore - 10)
      clientA._recordRedisFailure(openUntilBefore - 5)
      assert.equal(clientA.stats().l2_redis.circuit_trips, 1, 'already-open circuit must not double-trip')
      assert.equal(clientA._cbOpenUntil, openUntilBefore, 'already-open circuit must not escalate cooldown')
    } finally {
      rawRedis.get = origGet
      rawRedis.eval = origEval
    }

    const reasons = []
    clientA.onInvalidate((ev) => reasons.push(ev?.reason || ''))
    clientA.setL1('apikey:auth:stale_cb', { id: 'k' }, 30_000)
    await sleep(110)
    // stats() must stay passive (must not mutate _cbOpenUntil when reporting post-cooldown status)
    assert.equal(clientA.stats().l2_redis.circuit_open, false)
    assert.ok(clientA._cbOpenUntil > 0, 'stats() must not mutate _cbOpenUntil')
    assert.equal(clientA.isCircuitOpen(), false, 'circuit must transition half-open after cooldown')
    await clientA.getRaw('cb:probe_ok')
    assert.equal(clientA.hasRedis, true)
    assert.equal(clientA.getL1('apikey:auth:stale_cb').hit, false, 'recovery must invalidate local L1')
    assert.ok(reasons.includes('redis_circuit_recovered'))

    // 7. getRedisInfo must not issue 3 redundant redis.info() calls when pipeline.exec returns errors,
    //    and execPipeline must count all-error replies toward circuit failures.
    let directInfoCalls = 0
    const origPipeInfo = rawRedis.pipeline.bind(rawRedis)
    const origInfo = rawRedis.info.bind(rawRedis)
    rawRedis.info = async (...a) => {
      directInfoCalls += 1
      return origInfo(...a)
    }
    rawRedis.pipeline = () => ({
      info() {
        return this
      },
      get() {
        return this
      },
      async exec() {
        return [
          [new Error('LOADING Redis is loading the dataset'), null],
          [new Error('LOADING Redis is loading the dataset'), null],
          [new Error('LOADING Redis is loading the dataset'), null],
        ]
      },
    })
    try {
      const failsBefore = clientA._cbConsecutiveFailures
      assert.equal(await clientA.getRedisInfo(), null)
      assert.equal(directInfoCalls, 0, 'pipeline command error must not fall back to 3 extra redis.info calls')
      assert.equal(clientA._cbConsecutiveFailures, failsBefore + 1)
      await clientA.execPipeline((p, rk) => p.get(rk('x')))
      assert.equal(clientA._cbConsecutiveFailures, failsBefore + 2)
    } finally {
      rawRedis.pipeline = origPipeInfo
      rawRedis.info = origInfo
    }
  } finally {
    await clientA.close()
    await clientB.close()
  }
})

test('Phase 7 Plan A live dual-Redis isolation: fallback alias, strict keyspace split, EVALSHA NOSCRIPT, and volatile-lru eviction safety', {
  skip: !REDIS_URL || !REDIS_STATE_URL,
}, async () => {
  const prefix = `vm2api_p7_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const cacheCfg = {
    url: REDIS_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }
  const stateCfg = {
    url: REDIS_STATE_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }

  // 1. Single-Redis fallback: null or identical redisStateConfig aliases stateClient === client (0 extra connections)
  await closeCacheRuntime()
  const singleNull = await initCacheRuntime({ redisConfig: cacheCfg, redisStateConfig: null })
  assert.equal(singleNull.stateClient, singleNull.client)
  assert.equal(singleNull.stats().dual_redis, false)
  assert.equal(singleNull.stats().l2_redis_state, undefined)
  await closeCacheRuntime()

  const singleSame = await initCacheRuntime({ redisConfig: cacheCfg, redisStateConfig: { ...cacheCfg } })
  assert.equal(singleSame.stateClient, singleSame.client)
  assert.equal(singleSame.stats().dual_redis, false)
  await closeCacheRuntime()

  // 2. Live dual-Redis runtime: verify separate instances, no duplicate Pub/Sub on redis-state, and stats
  const rt = await initCacheRuntime({ redisConfig: cacheCfg, redisStateConfig: stateCfg })
  assert.notEqual(rt.stateClient, rt.client)
  assert.equal(rt.client.hasRedis, true)
  assert.equal(rt.stateClient.hasRedis, true)
  assert.equal(rt.stateClient.redisSub, null, 'redis-state must not open a duplicate Pub/Sub subscriber')
  const stats = rt.stats()
  assert.equal(stats.dual_redis, true)
  assert.equal(stats.l2_redis.connected, true)
  assert.equal(stats.l2_redis_state.connected, true)

  const cacheRedis = rt.client.redis
  const stateRedis = rt.stateClient.redis
  const scanPrefix = async (redis) => {
    const found = []
    let cursor = '0'
    do {
      const [next, batch] = await redis.scan(cursor, 'MATCH', `${prefix}*`, 'COUNT', 200)
      cursor = next
      if (Array.isArray(batch)) found.push(...batch)
    } while (cursor !== '0')
    return found.map((k) => k.slice(prefix.length)).sort()
  }

  let origMaxMemory = null
  let origPolicy = null
  try {
    // Write cache-tier keys -> MUST land ONLY in redis-cache
    await rt.apiKeys.getOrLoad('hash_p7_1', async () => ({ id: 'k_p7_1', status: 'active' }))
    await rt.billing.setUserBalance('u_p7_1', 88.5)
    await rt.dashboard.getOrSetSWR('stats', { p7: true }, async () => ({ count: 7 }), {
      freshTtlMs: 30_000,
      ttlMs: 60_000,
    })
    await rt.client.set('entity:user:id:u_p7_1', { id: 'u_p7_1' }, { ttlMs: 60_000 })
    await rt.client.setRaw('quota:acct:a_p7_1', JSON.stringify({ pct: 12 }), 60_000)
    await rt.client.setRaw('sched:rev', '1') // TTL-less version marker protected by volatile-lru
    await rt.client.invalidate({ prefixes: ['dash:overview:'] }) // creates TTL-less epoch:dash:overview:

    // Write state-tier keys -> MUST land ONLY in redis-state
    await rt.billing.accumulateKeyUsage('k_p7_1', { requests: 4, tokens_in: 500, cost: 3.25 })
    assert.equal(await stateRedis.ttl(`${prefix}billing:keyusage:delta:k_p7_1`), -1)
    assert.equal(await stateRedis.ttl(`${prefix}billing:keyusage:dirty`), -1)
    await rt.billing.recordKeyWindowUsage('k_p7_1', '1h', 1.5, 60_000)
    assert.equal(await rt.concurrency.acquire('acct:p7', 'req-c1', 5, 60), true)
    await rt.concurrency.checkAndIncrRpm('key', 'k_p7_1', 100, 60)
    await rt.concurrency.setSticky('sess-p7-sticky', { vm: 'vm-p7' }, { ttlMs: 60_000 })
    const leader = await rt.dashboard.acquireLeaderLock('p7-agg', 60_000)
    assert.equal(leader.acquired, true)
    const oauthLock = await rt.client.acquireDistributedLock('oauth_refresh:codex:p7', { ttlMs: 60_000 })
    assert.equal(oauthLock.acquired, true)
    await rt.liveLogs.startRequest('req_p7_live', {
      started_at: Date.now(),
      session_id: 'sess_p7_live',
      model: 'claude-sonnet-4-6',
    })
    await rt.liveLogs.flushPending()

    // JEV pause -> redis-state, JEV verdict -> redis-cache
    const jevCfg = {
      enabled: true,
      hard_regex_enabled: false,
      base_url: 'http://127.0.0.1:9',
      api_keys: ['sk-p7-e2e-1', 'sk-p7-e2e-2'],
      model: 'jev-latest',
      timeout_ms: 500,
      dedup_sec: 60,
      cache: rt,
    }
    let hit429 = false
    const jevRes = await classifyJev(
      'live dual redis jev e2e',
      jevCfg,
      async () => {
        if (!hit429) {
          hit429 = true
          return { ok: false, status: 429 }
        }
        return { ok: true, json: async () => ({ answers: { usage_policy: { noul: 0.99 } } }) }
      },
      Date.now(),
    )
    assert.equal(jevRes.action, 'pass')
    await sleep(50)

    const cacheKeys = await scanPrefix(cacheRedis)
    const stateKeys = await scanPrefix(stateRedis)

    const stateOnlyPrefixes = [
      'billing:keyusage:',
      'billing:rl:',
      'conc:slot:',
      'conc:active:scopes',
      'rpm:',
      'sticky:',
      'leader:lock:',
      'lock:',
      'live:sess:conc:',
      'risk:jev:pause:',
    ]
    const cacheOnlyPrefixes = [
      'epoch:',
      'sched:rev',
      'apikey:auth:',
      'billing:bal:',
      'dash:',
      'entity:',
      'quota:',
      'live:inflight',
      'live:req:',
      'risk:jev:verdict:',
    ]

    for (const p of stateOnlyPrefixes) {
      assert.ok(
        stateKeys.some((k) => k.startsWith(p)),
        `expected ${p}* in redis-state, got stateKeys=${JSON.stringify(stateKeys)}`,
      )
      assert.equal(
        cacheKeys.some((k) => k.startsWith(p)),
        false,
        `stateful key ${p}* must NOT exist in redis-cache`,
      )
    }
    for (const p of cacheOnlyPrefixes) {
      assert.ok(
        cacheKeys.some((k) => k.startsWith(p)),
        `expected ${p}* in redis-cache, got cacheKeys=${JSON.stringify(cacheKeys)}`,
      )
      assert.equal(
        stateKeys.some((k) => k.startsWith(p)),
        false,
        `cache key ${p}* must NOT exist in redis-state`,
      )
    }

    // Verify withCredentialRefreshLock delegates through rt.client to redis-state
    let sawLockInState = false
    await withCredentialRefreshLock(
      'codex:p7-delegated',
      async () => {
        sawLockInState =
          (await stateRedis.exists(`${prefix}lock:oauth_refresh:codex:p7-delegated`)) === 1 &&
          (await cacheRedis.exists(`${prefix}lock:oauth_refresh:codex:p7-delegated`)) === 0
      },
      { cacheClient: rt.client, ttlMs: 5_000, waitMs: 500 },
    )
    assert.equal(sawLockInState, true, 'withCredentialRefreshLock must acquire lock on redis-state only')

    // Verify withCredentialRefreshLock still enforces redis-state distributed locks when redis-cache is circuit-open
    // (both via default getCacheRuntime() -> stateClient AND via explicit delegated { cacheClient: rt.client }).
    rt.client._cbOpenUntil = Date.now() + 60_000
    assert.equal(rt.client.hasRedis, false)
    assert.equal(rt.client.hasLockRedis, true)
    try {
      let sawDefaultRuntimeLock = false
      await withCredentialRefreshLock(
        'codex:p7-cache-down-default',
        async () => {
          sawDefaultRuntimeLock =
            (await stateRedis.exists(`${prefix}lock:oauth_refresh:codex:p7-cache-down-default`)) === 1
        },
        { ttlMs: 5_000, waitMs: 200 },
      )
      assert.equal(
        sawDefaultRuntimeLock,
        true,
        'default getCacheRuntime() path must lock on redis-state when cache is open',
      )

      const held = await rt.stateClient.acquireDistributedLock('oauth_refresh:codex:p7-cache-down-busy', {
        ttlMs: 5_000,
      })
      assert.equal(held.acquired, true)
      try {
        await assert.rejects(
          () =>
            withCredentialRefreshLock('codex:p7-cache-down-busy', async () => 'must-not-run', {
              cacheClient: rt.client,
              ttlMs: 5_000,
              waitMs: 80,
              retryDelayMs: 20,
            }),
          (err) => err?.code === 'oauth_refresh_lock_busy' && err?.retryable === true,
          'delegated { cacheClient: rt.client } must stay fail-closed on redis-state contention while redis-cache is open',
        )
      } finally {
        await rt.stateClient.releaseDistributedLock('oauth_refresh:codex:p7-cache-down-busy', held)
      }
    } finally {
      rt.client._cbOpenUntil = 0
    }

    // 3. Verify volatile-lru eviction pressure on redis-cache never evicts epoch:*/sched:rev OR any redis-state key
    const mmRes = await cacheRedis.config('GET', 'maxmemory')
    const polRes = await cacheRedis.config('GET', 'maxmemory-policy')
    origMaxMemory = Array.isArray(mmRes) ? mmRes[1] : null
    origPolicy = Array.isArray(polRes) ? polRes[1] : null
    const infoBefore = await rt.client.getRedisInfo()
    const stateInfoBefore = await rt.stateClient.getRedisInfo()
    const capBytes = Math.max(2 * 1024 * 1024, (infoBefore?.used_memory || 1024 * 1024) + 512 * 1024)
    await cacheRedis.config('SET', 'maxmemory-policy', 'volatile-lru')
    await cacheRedis.config('SET', 'maxmemory', String(capBytes))
    const blob = 'x'.repeat(16_384)
    const pipe = cacheRedis.pipeline()
    for (let i = 0; i < 120; i += 1) {
      pipe.set(`${prefix}dash:evict:${i}`, blob, 'PX', 60_000)
    }
    await pipe.exec()
    const infoAfter = await rt.client.getRedisInfo()
    const stateInfoAfter = await rt.stateClient.getRedisInfo()
    assert.ok(
      (infoAfter?.evicted_keys || 0) > (infoBefore?.evicted_keys || 0),
      `expected redis-cache volatile-lru eviction under pressure (${infoBefore?.evicted_keys} -> ${infoAfter?.evicted_keys})`,
    )
    assert.equal(
      stateInfoAfter?.evicted_keys || 0,
      stateInfoBefore?.evicted_keys || 0,
      'redis-state must never evict any keys during redis-cache pressure',
    )
    // TTL-less epoch:* and sched:rev survived volatile-lru on redis-cache
    assert.equal(await cacheRedis.get(`${prefix}sched:rev`), '1')
    assert.equal(await cacheRedis.get(`${prefix}epoch:dash:overview:`), '1')
    // Stateful keys survived 100% untouched on redis-state
    assert.equal(await stateRedis.exists(`${prefix}billing:keyusage:delta:k_p7_1`), 1)
    assert.equal(await stateRedis.exists(`${prefix}billing:keyusage:dirty`), 1)
    assert.equal(await stateRedis.exists(`${prefix}conc:slot:acct:p7`), 1)
    assert.equal(await stateRedis.exists(`${prefix}leader:lock:p7-agg`), 1)
    assert.equal(await stateRedis.exists(`${prefix}lock:oauth_refresh:codex:p7`), 1)
    assert.equal(await stateRedis.get(`${prefix}live:sess:conc:sess_p7_live`), '1')

    // Restore cache maxmemory before finishRequest checks
    if (origMaxMemory !== null) await cacheRedis.config('SET', 'maxmemory', String(origMaxMemory))
    if (origPolicy !== null) await cacheRedis.config('SET', 'maxmemory-policy', String(origPolicy))
    origMaxMemory = null
    origPolicy = null

    // 4. SCRIPT FLUSH + LiveLogCache finishRequest verifies EVALSHA NOSCRIPT recovery on BOTH redis-cache & redis-state
    await cacheRedis.script('FLUSH')
    await stateRedis.script('FLUSH')
    await rt.liveLogs.finishRequest('req_p7_live', { status: 200, duration_ms: 44 })
    await rt.liveLogs.flushPending()
    assert.equal(await stateRedis.exists(`${prefix}live:sess:conc:sess_p7_live`), 0)
    assert.equal(await cacheRedis.exists(`${prefix}live:req:req_p7_live`), 0)
    assert.equal(await cacheRedis.exists(`${prefix}live:recent:req:req_p7_live`), 1)
    assert.equal(await stateRedis.exists(`${prefix}live:recent:req:req_p7_live`), 0)

    // Pop dirty billing usage from redis-state
    const drained = await rt.billing.popDirtyKeyUsage(50)
    assert.equal(drained.length, 1)
    assert.equal(drained[0].keyId, 'k_p7_1')
    assert.equal(drained[0].requests, 4)

    // Clean up leader lock, oauth lock, and JEV pause
    assert.equal(await rt.dashboard.releaseLeaderLock('p7-agg', leader.token), true)
    assert.equal(await rt.client.releaseDistributedLock('oauth_refresh:codex:p7', oauthLock), true)
    await resumePausedJevKeys(jevCfg, '', Date.now() + 100, { cache: rt })
    await sleep(50)
    const remainingState = await scanPrefix(stateRedis)
    assert.equal(
      remainingState.some((k) => k.startsWith('risk:jev:pause:')),
      false,
    )
  } finally {
    if (origMaxMemory !== null) await cacheRedis.config('SET', 'maxmemory', String(origMaxMemory)).catch(() => {})
    if (origPolicy !== null) await cacheRedis.config('SET', 'maxmemory-policy', String(origPolicy)).catch(() => {})
    const cleanup = async (redis) => {
      const keys = await scanPrefix(redis).catch(() => [])
      if (keys.length) {
        await redis.del(...keys.map((k) => `${prefix}${k}`)).catch(() => {})
      }
    }
    await cleanup(cacheRedis)
    await cleanup(stateRedis)
    const cacheClientRef = rt.client
    const stateClientRef = rt.stateClient
    await closeCacheRuntime()
    assert.equal(cacheClientRef.redis, null, 'closeCacheRuntime must close redis-cache client')
    assert.equal(stateClientRef.redis, null, 'closeCacheRuntime must close redis-state client')
    assert.equal(cacheClientRef.redisReady, false)
    assert.equal(stateClientRef.redisReady, false)
  }
})

test('StickyRepo removeByAccount* avoids empty-string collateral deletes and removeByFilterAsync escapes LIKE wildcards across sessionId, machineId, and anyId', {
  skip: !PG_URL && 'VM2API_TEST_PG_URL not set',
}, async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_sticky_escape' })
  try {
    const repo = new StickyRepo(tdb.db, { pgPool: tdb.pgPool })
    const now = Date.now()

    // 1. Sync removeByAccount with single criterion must not match empty '' account_id / vm_id rows.
    repo.upsert('k-empty-acct', { account_id: '', vm_id: 'vm-bystander', bound_at: now })
    repo.upsert('k-empty-vm', { account_id: 'acct-bystander', vm_id: '', bound_at: now })
    repo.upsert('k-sync-vm', { account_id: 'acct-1', vm_id: 'vm-del-sync', bound_at: now })
    repo.upsert('k-sync-acct', { account_id: 'acct-del-sync', vm_id: 'vm-1', bound_at: now })

    assert.equal(repo.removeByAccount({ vmId: 'vm-del-sync' }), 1)
    assert.notEqual(repo.get('k-empty-acct'), null, 'sync vmId-only delete must preserve empty account_id rows')
    assert.equal(repo.removeByAccount({ accountId: 'acct-del-sync' }), 1)
    assert.notEqual(repo.get('k-empty-vm'), null, 'sync accountId-only delete must preserve empty vm_id rows')

    // 2. Async removeByAccountAsync with single criterion must not match empty '' account_id / vm_id rows.
    await repo.upsertAsync('k-async-vm', { account_id: 'acct-2', vm_id: 'vm-del-async', bound_at: now })
    await repo.upsertAsync('k-async-acct', { account_id: 'acct-del-async', vm_id: 'vm-2', bound_at: now })

    assert.equal(await repo.removeByAccountAsync({ vmId: 'vm-del-async' }), 1)
    assert.notEqual(await repo.getAsync('k-empty-acct'), null)
    assert.equal(await repo.removeByAccountAsync({ accountId: 'acct-del-async' }), 1)
    assert.notEqual(await repo.getAsync('k-empty-vm'), null)

    // 3. removeByFilterAsync escapes `%`, `_`, and `\` in sessionId, machineId (dev2), and anyId (unscoped identityId).
    const seeds = [
      'p1:sess:s_1%a\\b',
      'p1:family:s_1%a\\b',
      'p1:sess:sX1zzzab',
      'p1:family:sY1qqqab',
      'p1:dev2:m_1%c\\d',
      'p1:dev2:mZ1999cd',
      'p1:sess:u_1%e',
      'p1:family:u_1%e',
      'p1:dev2:u_1%e',
      'p1:sess:uA1xxxe',
      'p1:family:uB1yyye',
      'p1:dev2:uC1zzze',
    ]
    for (const k of seeds) {
      await repo.upsertAsync(k, { account_id: 'acct-f', vm_id: 'vm-f', bound_at: now })
    }

    const delSid = await repo.removeByFilterAsync({ sessionId: 's_1%a\\b' })
    assert.deepEqual(delSid.keys.sort(), ['p1:family:s_1%a\\b', 'p1:sess:s_1%a\\b'])
    assert.notEqual(await repo.getAsync('p1:sess:sX1zzzab'), null)
    assert.notEqual(await repo.getAsync('p1:family:sY1qqqab'), null)

    const delMid = await repo.removeByFilterAsync({ machineId: 'm_1%c\\d' })
    assert.deepEqual(delMid.keys, ['p1:dev2:m_1%c\\d'])
    assert.notEqual(await repo.getAsync('p1:dev2:mZ1999cd'), null)

    const delAny = await repo.removeByFilterAsync({ identityId: 'u_1%e' })
    assert.deepEqual(delAny.keys.sort(), ['p1:dev2:u_1%e', 'p1:family:u_1%e', 'p1:sess:u_1%e'])
    assert.notEqual(await repo.getAsync('p1:sess:uA1xxxe'), null, 'anyId sess LIKE must escape _ and %')
    assert.notEqual(await repo.getAsync('p1:family:uB1yyye'), null, 'anyId family LIKE must escape _ and %')
    assert.notEqual(await repo.getAsync('p1:dev2:uC1zzze'), null, 'anyId dev2 LIKE must escape _ and %')
  } finally {
    await tdb.close()
  }
})

test('F05 BillingCache + ApiKeyStore post-commit leaseGen ACK, stale ACK rejection, and PG failure reclaim on real Redis 8 + PG 18', {
  skip: (!REDIS_URL || !PG_URL) && 'VM2API_TEST_REDIS_URL and VM2API_TEST_PG_URL required',
}, async () => {
  const prefix = `vm2api_f05_node_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const tdb = await openTestDatabase({ prefix: 'vm2api_f05_node', global: true })
  await closeCacheRuntime().catch(() => {})
  const rt = await initCacheRuntime({
    redisConfig: { url: REDIS_URL, keyPrefix: prefix },
    redisStateConfig: null,
    pgPool: tdb.pgPool,
  })
  const rawRedis = rt.client.redis
  const billingA = new BillingCache(rt.client, { stateClient: rt.stateClient, inflightLeaseMs: 250 })
  const billingB = new BillingCache(rt.client, { stateClient: rt.stateClient, inflightLeaseMs: 5_000 })
  const store = new ApiKeyStore({
    db: tdb.db,
    writeBehindUsage: true,
    usageFlushIntervalMs: 60_000,
    pgPool: tdb.pgPool,
  })

  try {
    const key1 = store.create({ name: 'f05-crash' })
    const key2 = store.create({ name: 'f05-stale' })

    // 1. claimDirtyKeyUsage keeps inflight hash alive (TTL=-1) until ACK; expired lease recovers losslessly
    await billingA.accumulateKeyUsage(key1.id, { requests: 2, tokens_in: 100, cost: 1.5 })
    const claimA = await billingA.claimDirtyKeyUsage(50)
    assert.equal(claimA.entries.length, 1)
    assert.equal(claimA.redisClaims.length, 1)
    const inflightKey1 = rt.client.redisKey(`billing:keyusage:inflight:${key1.id}`)
    assert.equal(await rawRedis.exists(inflightKey1), 1, 'inflight hash must stay alive before commit')
    assert.equal(await rawRedis.ttl(inflightKey1), -1, 'inflight hash must have TTL=-1')

    await sleep(320)
    const claimB = await billingB.claimDirtyKeyUsage(50)
    assert.equal(claimB.entries.length, 1)
    assert.equal(claimB.entries[0].requests, 2)
    assert.notEqual(claimA.redisClaims[0].leaseGen, claimB.redisClaims[0].leaseGen)

    // Stale worker A wakes up -> ACK & reclaim return 0 and do NOT destroy worker B's lease
    assert.equal(await billingA.ackDirtyKeyUsage(claimA.redisClaims), 0)
    await billingA.reclaimDirtyKeyUsage(claimA.redisClaims)
    assert.equal(await rawRedis.hget(inflightKey1, '_lease_gen'), claimB.redisClaims[0].leaseGen)

    // Worker B persists via store._applyUsageBatchToPg then ACKs
    await store._applyUsageBatchToPg(tdb.pgPool, claimB.entries, new Date().toISOString())
    assert.equal(await billingB.ackDirtyKeyUsage(claimB.redisClaims), 1)
    assert.equal(await rawRedis.exists(inflightKey1), 0)
    const persisted = (await tdb.pgPool.query('SELECT requests, quota_used FROM api_keys WHERE id = $1', [key1.id]))
      .rows[0]
    assert.equal(Number(persisted.requests), 2)
    assert.ok(Math.abs(Number(persisted.quota_used) - 1.5) < 1e-6)

    // 2. ApiKeyStore.flushPendingUsage uses claim -> PG write -> post-commit ACK, and reclaims on PG error
    await billingB.accumulateKeyUsage(key2.id, { requests: 3, tokens_in: 300, cost: 2.25 })
    const origApply = store._applyUsageBatchToPg.bind(store)
    let sawInflightDuringPgWrite = false
    store._applyUsageBatchToPg = async (pgPoolArg, entriesArg, nowIsoArg) => {
      const iKey2 = rt.client.redisKey(`billing:keyusage:inflight:${key2.id}`)
      sawInflightDuringPgWrite = (await rawRedis.exists(iKey2)) === 1
      throw new Error('simulated PG18 commit failure')
    }
    const failRes = await store.flushPendingUsage(50)
    assert.equal(failRes.failed, 1)
    assert.equal(sawInflightDuringPgWrite, true, 'inflight hash must remain present during PG write')
    const deltaKey2 = rt.client.redisKey(`billing:keyusage:delta:${key2.id}`)
    assert.equal(await rawRedis.exists(deltaKey2), 1, 'PG failure must reclaim inflight back to delta hash')

    store._applyUsageBatchToPg = origApply
    const okRes = await store.flushPendingUsage(50)
    assert.equal(okRes.flushed, 1)
    assert.equal(await rawRedis.exists(deltaKey2), 0)
    assert.equal(await rawRedis.exists(rt.client.redisKey(`billing:keyusage:inflight:${key2.id}`)), 0)
    const persisted2 = (await tdb.pgPool.query('SELECT requests, quota_used FROM api_keys WHERE id = $1', [key2.id]))
      .rows[0]
    assert.equal(Number(persisted2.requests), 3)
    assert.ok(Math.abs(Number(persisted2.quota_used) - 2.25) < 1e-6)

    // 3. Cross-runtime _op:<id> parity: Node flushes Redis _op:<id> into billing_applied_ops and ignores replay
    const key3 = store.create({ name: 'f05-op-parity' })
    await billingA.accumulateKeyUsage(key3.id, { op_id: 'rust-op-shared-1', requests: 2, tokens_in: 50, cost: 1.25 })
    await billingA.accumulateKeyUsage(key3.id, { op_id: 'rust-op-shared-1', requests: 2, tokens_in: 50, cost: 1.25 })
    const claimOp = await billingB.claimDirtyKeyUsage(50)
    assert.equal(claimOp.entries.length, 1)
    assert.equal(claimOp.entries[0].requests, 2, 'duplicate op_id in Redis must not accumulate twice')
    assert.equal(claimOp.entries[0].ops?.length, 1)
    await store._applyUsageBatchToPg(tdb.pgPool, claimOp.entries, new Date().toISOString())
    await billingB.ackDirtyKeyUsage(claimOp.redisClaims)
    // Replay the exact same op via readdDirtyKeyUsage -> billing_applied_ops ON CONFLICT DO NOTHING prevents double-charge
    await billingB.readdDirtyKeyUsage(claimOp.entries)
    await store.flushPendingUsage(50)
    const persisted3 = (await tdb.pgPool.query('SELECT requests, quota_used FROM api_keys WHERE id = $1', [key3.id]))
      .rows[0]
    assert.equal(Number(persisted3.requests), 2, 'replayed op_id must not double-charge PG')
    assert.ok(Math.abs(Number(persisted3.quota_used) - 1.25) < 1e-6)

    // 4. Duplicate opIds inside a single _applyUsageBatchToPg call must charge strictly once
    const key4 = store.create({ name: 'f05-single-batch-dedup' })
    await store._applyUsageBatchToPg(
      tdb.pgPool,
      [
        {
          keyId: key4.id,
          ops: [
            { opId: 'dup-in-batch-1', requests: 2, quota_requests_used: 0, tokens_in: 50, tokens_out: 10, cost: 1.25 },
            { opId: 'dup-in-batch-1', requests: 2, quota_requests_used: 0, tokens_in: 50, tokens_out: 10, cost: 1.25 },
          ],
        },
        {
          keyId: key4.id,
          ops: [
            { opId: 'dup-in-batch-1', requests: 2, quota_requests_used: 0, tokens_in: 50, tokens_out: 10, cost: 1.25 },
          ],
        },
      ],
      new Date().toISOString(),
    )
    const persisted4 = (await tdb.pgPool.query('SELECT requests, quota_used FROM api_keys WHERE id = $1', [key4.id]))
      .rows[0]
    assert.equal(Number(persisted4.requests), 2, 'duplicate opId within one PG batch must charge only once')
    assert.ok(Math.abs(Number(persisted4.quota_used) - 1.25) < 1e-6)
  } finally {
    store.stopUsageFlusher()
    const leftover = await rawRedis.keys(`${prefix}*`).catch(() => [])
    if (leftover.length) await rawRedis.del(...leftover).catch(() => {})
    await closeCacheRuntime().catch(() => {})
    await tdb.close()
  }
})

test('Ambiguous Redis EVAL failure evicts superseded pre-write warm L1 while preserving newer local writes', {
  skip: !REDIS_URL && 'VM2API_TEST_REDIS_URL not set',
}, async () => {
  const prefix = `vm2api_amb_${Date.now()}_${Math.floor(Math.random() * 1e5)}:`
  const redisConfig = {
    url: REDIS_URL,
    keyPrefix: prefix,
    connectTimeout: 3000,
    commandTimeout: 2000,
    maxRetriesPerRequest: 1,
  }
  const client = new MultiTierCacheClient({ redisConfig })
  await client.connect()
  assert.equal(client.hasRedis, true)
  try {
    const origEval = client.redis.eval.bind(client.redis)

    // 1. Redis committed the write but the client observed a failure (ambiguous ack):
    //    the stale pre-write warm L1 entry must be evicted so readers never serve `warm_v0`.
    const ambKey = 'dash:amb_warm_l1'
    const ambRKey = await client.resolveRedisKey(ambKey, ['dash:'])
    assert.equal(await client.set(ambKey, { v: 'warm_v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
    assert.deepEqual(client.getL1(ambKey).value, { v: 'warm_v0' })

    client.redis.eval = async (script, numKeys, ...rest) => {
      if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === ambRKey) {
        client.redis.eval = origEval
        await origEval(script, numKeys, ...rest)
        throw new Error('simulated lost Redis ack')
      }
      return origEval(script, numKeys, ...rest)
    }
    assert.equal(await client.set(ambKey, { v: 'committed_v1' }, { prefixes: ['dash:'], ttlMs: 30_000 }), false)
    assert.equal(
      client.getL1(ambKey).hit,
      false,
      'stale warm_v0 L1 entry must be evicted after an ambiguous Redis write failure',
    )
    assert.deepEqual((await client.get(ambKey, { prefixes: ['dash:'] })).value, { v: 'committed_v1' })

    // 2. A newer local write published while the EVAL was in flight must survive the catch branch,
    //    i.e. eviction is strictly bounded by `seq <= my_seq`.
    const newerKey = 'dash:amb_preserve_newer'
    const newerRKey = await client.resolveRedisKey(newerKey, ['dash:'])
    assert.equal(await client.set(newerKey, { v: 'warm_v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
    client.redis.eval = async (script, numKeys, ...rest) => {
      if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === newerRKey) {
        client.redis.eval = origEval
        client.setL1(newerKey, { v: 'newer_local_v2' }, 30_000)
        throw new Error('simulated lost Redis ack after newer local write')
      }
      return origEval(script, numKeys, ...rest)
    }
    assert.equal(await client.set(newerKey, { v: 'stale_v1' }, { prefixes: ['dash:'], ttlMs: 30_000 }), false)
    assert.deepEqual(
      client.getL1(newerKey).value,
      { v: 'newer_local_v2' },
      'ambiguous Redis catch must NOT evict a newer local L1 entry',
    )
    client.redis.eval = origEval
  } finally {
    const leftover = await client.redis?.keys(`${prefix}*`).catch(() => [])
    if (leftover?.length) {
      await client.redis.del(...leftover.map((k) => k.slice(prefix.length))).catch(() => {})
    }
    await client.close().catch(() => {})
  }
})
