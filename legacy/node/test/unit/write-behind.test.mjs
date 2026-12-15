import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { withTransaction } from '../../src/lib/db/database.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  armWriteBehind,
  configureWriteBehind,
  enqueueWrite,
  flushWrites,
  pendingWrites,
  resetWriteBehindStats,
  writeBehindArmed,
  writeBehindStats,
} from '../../src/lib/db/write-behind.mjs'

test('finish returns before the usage row is written, and flush commits it', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-write-behind-'))
  const { db, close } = await openTestDatabase({ prefix: 'wb_finish' })
  const store = new RequestLogStore({ dataDir: dir, db, mode: 'normal' })
  resetWriteBehindStats()
  armWriteBehind(db)
  try {
    const ctx = store.start({ headers: {}, socket: {} }, { protocol: 'anthropic.messages', pathName: '/v1/messages' })
    const summary = store.finish(ctx, { status: 200, model: 'claude-haiku-4-5', input_tokens: 3, output_tokens: 1 })
    assert.equal(pendingWrites() > 0, true)
    assert.equal(store.repo.getByRequestId(summary.request_id), null)
    flushWrites()
    assert.equal(pendingWrites(), 0)
    assert.equal(store.repo.getByRequestId(summary.request_id)?.status, 200)
    assert.equal(writeBehindArmed(), true)

    const stats = writeBehindStats()
    assert.equal(stats.armed, true)
    assert.equal(stats.queued, 0)
    assert.equal(stats.maxQueueSize, 10_000)
    assert.equal(stats.batchSize, 32)
    assert.ok(stats.enqueued >= 1)
    assert.ok(stats.flushed >= 1)
    assert.ok(stats.batches >= 1)
    assert.equal(stats.errors, 0)
    assert.equal(stats.dropped, 0)
  } finally {
    armWriteBehind(null)
    flushWrites()
    await close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('write-behind enforces bounded maxQueueSize by draining a batch synchronously on overflow without data loss', async () => {
  const { db, close } = await openTestDatabase({ prefix: 'wb_cap' })
  resetWriteBehindStats()
  armWriteBehind(db, { maxQueueSize: 5, batchSize: 3 })
  try {
    const stmt = db.prepare('INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)')
    const ts = new Date().toISOString()
    for (let i = 1; i <= 10; i += 1) {
      enqueueWrite(() => stmt.run(`wb_k_${i}`, JSON.stringify(i), ts))
      assert.ok(pendingWrites() <= 5, `queue length ${pendingWrites()} must not exceed maxQueueSize=5`)
    }

    const beforeFlush = writeBehindStats()
    assert.ok(beforeFlush.overflows >= 1)
    assert.ok(beforeFlush.overflowDrains >= 1)
    assert.ok(beforeFlush.flushed >= 3)
    assert.equal(beforeFlush.dropped, 0)
    assert.ok(beforeFlush.highWaterMark <= 5)

    flushWrites()
    assert.equal(pendingWrites(), 0)
    const afterFlush = writeBehindStats()
    assert.equal(afterFlush.enqueued, 10)
    assert.equal(afterFlush.flushed, 10)
    assert.equal(afterFlush.dropped, 0)
    assert.equal(afterFlush.errors, 0)

    const count = db.prepare("SELECT COUNT(*) AS c FROM settings WHERE key LIKE 'wb_k_%'").get().c
    assert.equal(count, 10)
  } finally {
    configureWriteBehind({ maxQueueSize: 10_000, batchSize: 32 })
    armWriteBehind(null)
    flushWrites()
    await close()
  }
})

test('write-behind isolates per-callback errors, avoids idle spin, and bounds unarmed queues', async () => {
  const { db, close } = await openTestDatabase({ prefix: 'wb_err' })
  resetWriteBehindStats()
  armWriteBehind(db, { maxQueueSize: 4, batchSize: 4 })
  try {
    const ran = []
    enqueueWrite(() => ran.push('a'))
    enqueueWrite(() => {
      throw new Error('boom')
    })
    enqueueWrite(() => ran.push('b'))

    // Wait for automatic setImmediate drain (no manual flushWrites)
    await new Promise((r) => setTimeout(r, 30))
    assert.equal(pendingWrites(), 0)
    assert.deepEqual(ran, ['a', 'b'])

    const st = writeBehindStats()
    assert.equal(st.draining, false)
    assert.equal(st.flushed, 2)
    assert.equal(st.errors, 1)
    assert.equal(st.dropped, 1)

    // Unarmed overflow still enforces maxQueueSize to prevent OOM
    armWriteBehind(null)
    resetWriteBehindStats()
    const order = []
    for (let i = 1; i <= 6; i += 1) {
      enqueueWrite(() => order.push(i))
    }
    assert.equal(pendingWrites(), 4)
    assert.equal(writeBehindStats().dropped, 2)

    // Re-arming drains the retained 4 newest callbacks without dropping them
    armWriteBehind(db)
    flushWrites()
    assert.deepEqual(order, [3, 4, 5, 6])
    assert.equal(pendingWrites(), 0)
  } finally {
    configureWriteBehind({ maxQueueSize: 10_000, batchSize: 32 })
    armWriteBehind(null)
    flushWrites()
    await close()
  }
})

test('write-behind uses savepoint inside active outer transaction without issuing COMMIT/ROLLBACK', async () => {
  const sqlLog = []
  const mockDb = {
    engine: 'postgres',
    isTransaction: true,
    exec(sql) {
      sqlLog.push(sql)
      if (sql === 'BEGIN' || sql === 'COMMIT' || sql === 'ROLLBACK') {
        throw new Error(`unexpected top-level transaction statement while isTransaction=true: ${sql}`)
      }
    },
  }

  resetWriteBehindStats()
  armWriteBehind(mockDb, { maxQueueSize: 2, batchSize: 2 })
  try {
    const executed = []
    enqueueWrite(() => executed.push('w1'))
    enqueueWrite(() => {
      throw new Error('item-boom')
    })
    enqueueWrite(() => executed.push('w3'))
    flushWrites()

    assert.equal(pendingWrites(), 0)
    assert.deepEqual(executed, ['w1', 'w3'])
    assert.equal(mockDb.isTransaction, true)
    assert.ok(sqlLog.includes('SAVEPOINT wb_outer_batch'))
    assert.ok(sqlLog.includes('RELEASE SAVEPOINT wb_outer_batch'))
    assert.ok(sqlLog.includes('ROLLBACK TO SAVEPOINT wb_1'))
    assert.ok(!sqlLog.includes('COMMIT'))
    assert.ok(!sqlLog.includes('ROLLBACK'))

    const stats = writeBehindStats()
    assert.equal(stats.flushed, 2)
    assert.equal(stats.dropped, 1)
    assert.equal(stats.errors, 1)
  } finally {
    configureWriteBehind({ maxQueueSize: 10_000, batchSize: 32 })
    armWriteBehind(null)
    flushWrites()
  }
})

test('write-behind inside real PG18 withTransaction does not prematurely commit outer transaction on rollback', async () => {
  const { db, close } = await openTestDatabase({ prefix: 'wb_outer_tx' })
  resetWriteBehindStats()
  armWriteBehind(db, { maxQueueSize: 4, batchSize: 2 })
  try {
    const ts = new Date().toISOString()
    const stmt = db.prepare('INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)')
    assert.throws(() => {
      withTransaction(db, () => {
        stmt.run('outer_uncommitted_key', JSON.stringify('secret'), ts)
        enqueueWrite(() => stmt.run('wb_nested_key', JSON.stringify('nested'), ts))
        flushWrites()
        throw new Error('abort_outer_tx')
      })
    }, /abort_outer_tx/)

    const outerRow = db.prepare("SELECT value FROM settings WHERE key = 'outer_uncommitted_key'").get()
    const nestedRow = db.prepare("SELECT value FROM settings WHERE key = 'wb_nested_key'").get()
    assert.equal(outerRow, undefined, 'outer uncommitted write must roll back when outer tx aborts')
    assert.equal(nestedRow, undefined, 'nested write-behind savepoint must roll back with outer tx')
  } finally {
    configureWriteBehind({ maxQueueSize: 10_000, batchSize: 32 })
    armWriteBehind(null)
    flushWrites()
    await close()
  }
})

test('flushWrites reschedules background drain when drainBatch temporarily fails to begin', async () => {
  let failBegin = true
  const mockDb = {
    engine: 'postgres',
    inTransaction: false,
    exec(sql) {
      if (sql === 'BEGIN' && failBegin) {
        throw new Error('temporary_tx_busy')
      }
    },
  }

  resetWriteBehindStats()
  armWriteBehind(mockDb, { maxQueueSize: 16, batchSize: 4 })
  try {
    const ran = []
    enqueueWrite(() => ran.push('deferred-1'))
    flushWrites()
    assert.equal(pendingWrites(), 1)

    failBegin = false
    await new Promise((r) => setTimeout(r, 30))
    assert.equal(pendingWrites(), 0)
    assert.deepEqual(ran, ['deferred-1'])
  } finally {
    configureWriteBehind({ maxQueueSize: 10_000, batchSize: 32 })
    armWriteBehind(null)
    flushWrites()
  }
})
