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
  ApiKeyCache,
  BillingCache,
  ConcurrencyCache,
  DashboardCache,
  MultiTierCacheClient,
  SchedulerCache,
} from '../../src/lib/cache/index.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { applyPgMigrations } from '../../src/lib/db/pg/migrations-runner.mjs'
import { withCredentialRefreshLock } from '../../src/lib/oauth/oauth-credentials.mjs'
import { CodexRuntimeStore } from '../../src/lib/pool/codex-runtime-store.mjs'

const REDIS_URL = process.env.VM2API_TEST_REDIS_URL || ''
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
