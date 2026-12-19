import test from 'node:test'
import assert from 'node:assert/strict'
import { LiveLogCache, MultiTierCacheClient } from '../../src/lib/cache/index.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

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
  const reader = url ? new LiveLogCache(client, { listCacheTtlMs: 0 }) : writer
  const view = new UsageLogsView(db, { pgPool, cache: { liveLogs: reader } })
  const start = Date.now() - 280_000
  const now = start + 300_001
  await pgPool.query(
    `INSERT INTO usage_logs (id, request_id, created_at, session_id, outbound_session_id, status)
    VALUES ('zz','H',$1,'C','S',200)`,
    [new Date(start).toISOString()],
  )
  for (const id of ['L1', 'L2', 'stale']) await writer.startRequest(id, { started_at: start, session_id: 'C' })
  await writer.flushPending()
  for (const id of ['L1', 'L2']) writer.updatePhase(id, { phase: 'streaming' })
  await writer.flushPending()
  const filters = { limit: 1, session_id: 'S' }
  for (const id of ['L2', 'L1', 'H']) {
    const page = await view.listBatchAsync(filters, { now })
    assert.deepEqual(
      page.logs.map((r) => r.requestId),
      [id],
    )
    assert.equal(page.hasMore, id !== 'H')
    if (id !== 'H') assert.equal(page.logs[0].durationMs, 300_001)
    filters.cursor_created_at = page.nextCursor?.createdAt
    filters.cursor_id = page.nextCursor?.id
  }
  assert.equal(await reader.getInflightCount({ now: now + 300_001 }), 0)
})
