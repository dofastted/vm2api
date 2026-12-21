import test from 'node:test'
import assert from 'node:assert/strict'
import { LiveLogCache, MultiTierCacheClient } from '../../src/lib/cache/index.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

test('pruning staggered requests keeps both session indexes alive through the last member', {
  skip: !process.env.VM2API_TEST_REDIS_URL,
}, async (t) => {
  const client = new MultiTierCacheClient({
    redisConfig: { url: process.env.VM2API_TEST_REDIS_URL, keyPrefix: `ttl_${process.pid}:` },
  })
  t.after(() => client.close())
  await client.connect()
  const writer = new LiveLogCache(client)
  const reader = new LiveLogCache(client, { sessionConcTtlSec: 3600 })
  const now = Date.now()
  await writer.startRequest('A', { session_id: 'shared', started_at: now - 100_000 })
  await writer.startRequest('B', { session_id: 'shared', started_at: now })
  await writer.flushPending()
  const count = async () => (await reader.getActiveSessionCounts(['shared'])).get('shared')
  assert.equal(await count(), 2)
  await reader.getInflightCount({ now: now + 200_001 })
  assert.equal(await count(), 1)
  const owners = client.redisKey('live:sess:owners')
  const members = `${owners}:v2:${client.redisKey('live:sess:conc:shared')}`
  const deadline = await client.redis.pexpiretime(members)
  assert.ok(deadline > now)
  const checkIndexes = async () => {
    for (const key of [owners, client.redisKey('live:sess:expiry')]) {
      assert.ok((await client.redis.pexpiretime(key)) >= deadline, `${key} expires before its members`)
    }
  }
  await checkIndexes()
  await writer.startRequest('C', { session_id: 'other' })
  await writer.flushPending()
  await checkIndexes()
  await reader.getInflightCount({ now: now + 300_001 })
  assert.equal(await count(), 0)
})

test('session filter joins live and historical ids only within the request tenant', async (t) => {
  const { db, pgPool, close } = await openTestDatabase()
  t.after(close)
  const liveLogs = new LiveLogCache()
  const view = new UsageLogsView(db, { pgPool, cache: { liveLogs } })
  await pgPool.query(`INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status) VALUES
    ('1','H','2025-01-01T00:00:00.000Z','A','C','S',200),
    ('2','other','2025-01-01T00:00:00.000Z','B','C','private',200),
    ('3','partial','2025-01-02T00:00:00.000Z','A',NULL,'new',200)`)
  await liveLogs.startRequest('L', { session_id: 'C', user_id: 'A' })
  await liveLogs.startRequest('foreign', { session_id: 'C', user_id: 'B' })
  const list = async (filters) => (await view.listBatchAsync(filters)).logs.map((row) => [row.requestId, row.inFlight])
  const expected = [
    ['L', true],
    ['H', false],
  ]
  assert.deepEqual(await list({ session_id: 'S' }), expected)
  assert.deepEqual(await list({ owner_user_id: 'A', session_id: 'C' }), expected)
  assert.deepEqual(await list({ owner_user_id: 'A', session_id: 'private' }), [])
  liveLogs.updatePhase('L', { outbound_session_id: 'new' })
  assert.deepEqual(await list({ owner_user_id: 'A', session_id: 'C', status_code: '200' }), [
    ['partial', false],
    ['H', false],
  ])
  assert.deepEqual(
    view.listBatch({ session_id: 'S', _rawRows: true }).rows.map((r) => r.request_id),
    ['H'],
  )
})

test('heartbeats preserve long streams across live and historical cursor pages', async (t) => {
  const { db, pgPool, close } = await openTestDatabase()
  t.after(close)
  const url = process.env.VM2API_TEST_REDIS_URL
  const client = new MultiTierCacheClient({ redisConfig: url ? { url, keyPrefix: `logs_${process.pid}:` } : null })
  t.after(() => client.close())
  if (url) {
    await client.connect()
    assert.equal(client.hasRedis, true)
  }
  const writer = new LiveLogCache(client)
  const reader = url ? new LiveLogCache(client) : writer
  const view = new UsageLogsView(db, { pgPool, cache: { liveLogs: reader } })
  const start = Date.now() - 280_000
  const now = start + 300_001
  await pgPool.query(
    `INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status)
    VALUES ('zz','H',$1,'A','C','S',200)`,
    [new Date(start).toISOString()],
  )
  if (url) {
    await client.redis.set(client.redisKey('live:sess:conc:C'), '1')
    assert.equal((await reader.getActiveSessionCounts(['C'])).get('C'), 0)
  }
  for (const id of ['L1', 'L2', 'stale']) {
    await writer.startRequest(id, { started_at: start, session_id: 'C', user_id: 'A' })
  }
  await writer.flushPending()
  for (const id of ['L1', 'L2']) writer.updatePhase(id, { phase: 'streaming' })
  const clock = t.mock.method(Date, 'now', () => now)
  await writer.flushPending()
  if (url) {
    assert.equal(await client.redis.zcard(client.redisKey('live:inflight')), 2)
    assert.equal(await client.redis.get(client.redisKey('live:sess:conc:C')), '2')
  }
  clock.mock.restore()
  const filters = { limit: 1, session_id: 'S', owner_user_id: 'A' }
  for (const id of ['L2', 'L1', 'H']) {
    const page = await view.listBatchAsync(filters, { now })
    assert.deepEqual(
      page.logs.map((r) => r.requestId),
      [id],
    )
    assert.equal(page.hasMore, id !== 'H')
    filters.cursor_created_at = page.nextCursor?.createdAt
    filters.cursor_id = page.nextCursor?.id
    if (id === 'L2') {
      assert.equal(page.logs[0].durationMs, 300_001)
      assert.equal((await reader.listLiveAndRecent({ now })).length, 2)
      if (url) {
        const redis = client.redis
        const recent = client.redisKey('live:recent:req:L1')
        const mget = redis.mget.bind(redis)
        const hook = t.mock.method(redis, 'mget', async (...keys) => {
          if (keys.includes(client.redisKey('live:req:L1'))) {
            hook.mock.restore()
            await writer.finishRequest('L1', { status: 200, completed_at: now })
            await writer.flushPending()
          }
          return mget(...keys)
        })
        const resumed = await view.listBatchAsync(filters, { now })
        assert.deepEqual(
          resumed.logs.map((row) => [row.requestId, row.inFlight]),
          [['L1', false]],
        )
        await redis.zrem(client.redisKey('live:recent'), 'L1')
        assert.equal((await view.listBatchAsync(filters, { now })).logs[0].requestId, 'L1')
        const foreign = { ...JSON.parse(await redis.get(recent)), user_id: 'B' }
        await redis.set(recent, JSON.stringify(foreign))
        await assert.rejects(view.listBatchAsync(filters, { now }), { code: 'cursor_expired' })
        await redis.del(recent)
      } else {
        await writer.finishRequest('L1')
      }
      await assert.rejects(view.listBatchAsync(filters, { now }), { code: 'cursor_expired' })
      await pgPool.query(
        `INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, status)
        VALUES ('done1','L1',$1,'A','C',200), ('done2','L2',$1,'A','C',200)`,
        [new Date(now).toISOString()],
      )
      if (url) assert.equal((await reader.getActiveSessionCounts(['C'])).get('C'), 1)
    } else assert.equal(page.logs[0].inFlight, false)
  }
  assert.equal(
    (await reader.listLiveAndRecent({ now })).some((row) => row.request_id === 'L1'),
    false,
  )
  // A fresh walk sees PG completion order, including L2 whose live key is still present.
  const fresh = { limit: 1, session_id: 'S' }
  for (const id of ['L2', 'L1', 'H']) {
    const page = await view.listBatchAsync(fresh, { now })
    assert.deepEqual(
      page.logs.map((r) => [r.requestId, r.inFlight]),
      [[id, false]],
    )
    assert.equal(page.hasMore, id !== 'H')
    fresh.cursor_created_at = page.nextCursor?.createdAt
    fresh.cursor_id = page.nextCursor?.id
  }
  assert.equal(await reader.getInflightCount({ now: now + 300_001 }), 0)
  assert.equal((await reader.getActiveSessionCounts(['C'])).get('C'), 0)
  if (url) assert.equal(await client.redis.get(client.redisKey('live:sess:conc:C')), null)
})
