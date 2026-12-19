import test from 'node:test'
import assert from 'node:assert/strict'
import { LiveLogCache } from '../../src/lib/cache/live-log-cache.mjs'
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
