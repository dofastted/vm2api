import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { closeDatabase, getDb, openDatabase } from '../../src/lib/db/database.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { RequestAttemptsRepo } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { readAll, runSqliteRetentionCleanup, usageRead } from '../../src/lib/db/sqlite-pool.mjs'

test('usage reads run on read-only workers and leave the event loop free', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sqlite-pool-'))
  openDatabase({ dataDir: dir, pooled: true })
  try {
    await readAll('SELECT 1 AS n')
    let ticks = 0
    const timer = setInterval(() => {
      ticks += 1
    }, 5)
    const started = Date.now()
    const rows = await readAll(
      'WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 4000000) SELECT max(x) AS n FROM c',
    )
    const elapsed = Date.now() - started
    clearInterval(timer)
    assert.equal(Number(rows[0].n), 4000000)
    assert.ok(elapsed >= 20, `scan finished too fast to observe the loop: ${elapsed}ms`)
    assert.ok(ticks > 0, `main thread did not tick during a ${elapsed}ms scan`)

    await assert.rejects(readAll('CREATE TABLE forbidden_write (id INTEGER)'), /readonly/)

    const local = new UsageLogsRepo(getDb()).totals()
    const remote = await usageRead({ kind: 'repo', method: 'totals' })
    assert.equal(Number(remote.requests), Number(local.requests))
  } finally {
    closeDatabase()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('pooled SQLite RequestLogStore.cleanup() runs off the main thread and prunes logs, debug, and attempts (#2981)', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sqlite-cleanup-'))
  const db = openDatabase({ dataDir: dir, pooled: true })
  await readAll('SELECT 1 AS n')
  const store = new RequestLogStore({ dataDir: dir, db, mode: 'debug', retainDays: 7, debugRetainDays: 3, maxMb: 1 })
  try {
    const oldTs = new Date(Date.now() - 30 * 86400_000).toISOString()
    const freshTs = new Date().toISOString()
    store.repo.insertSummary({ id: 'log_old_2981', request_id: 'rid-old-2981', ts: oldTs })
    store.repo.insertSummary({ id: 'log_fresh_2981', request_id: 'rid-fresh-2981', ts: freshTs })
    store.repo.insertDebug('rid-old-2981', oldTs, { old: true })
    store.repo.insertDebug('rid-fresh-2981', freshTs, { fresh: true })

    const attempts = new RequestAttemptsRepo(db)
    attempts.record({ requestId: 'rid-old-2981', attemptNo: 1, startedAt: oldTs })
    attempts.record({ requestId: 'rid-fresh-2981', attemptNo: 1, startedAt: freshTs })

    const p1 = store.cleanup()
    const p2 = store.cleanup()
    assert.ok(p1 instanceof Promise, 'pooled SQLite cleanup must run asynchronously')
    assert.equal(p1, p2, 'concurrent SQLite cleanups must deduplicate via _cleanupInFlight')

    const res = await p1
    assert.equal(res.usage_logs, 1)
    assert.equal(res.request_log_debug, 1)
    assert.equal(res.request_attempts, 1)
    assert.equal(store.repo.count(), 1)
    assert.equal(store.getDebug('rid-old-2981'), null)
    assert.ok(store.getDebug('rid-fresh-2981'))
    assert.equal(attempts.list('rid-old-2981').length, 0)
    assert.equal(attempts.list('rid-fresh-2981').length, 1)

    await assert.rejects(runSqliteRetentionCleanup({ dbPath: ':memory:' }), /file-backed/)
  } finally {
    await store.close()
    closeDatabase()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
