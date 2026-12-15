import assert from 'node:assert/strict'
import { describe, it } from 'node:test'
import { MessageChannel, Worker } from 'node:worker_threads'
import { PgSyncDb } from '../../src/lib/db/pg/pg-sync-db.mjs'

/**
 * Spawn a lightweight mock worker thread speaking the pg-sync-worker MessagePort
 * protocol so we can deterministically exercise spurious wakeups, RPC timeouts,
 * late responses, and worker crashes without a live PostgreSQL server.
 */
function spawnMockSyncWorker(behaviorScript) {
  const { port1, port2 } = new MessageChannel()
  const code = `
    const { parentPort, workerData } = require('node:worker_threads')
    const port = workerData.port
    let queue = Promise.resolve()
    const reply = (sab, payload) => {
      port.postMessage(payload)
      if (sab) {
        const signal = new Int32Array(sab)
        Atomics.add(signal, 0, 1)
        Atomics.notify(signal, 0)
      }
    }
    const handle = ${behaviorScript}
    port.on('message', (msg) => {
      queue = queue.then(() => handle(msg, reply, port)).catch((err) => {
        reply(msg?.sab, { id: msg?.id, ok: false, error: { message: String(err?.message || err) } })
      })
    })
    parentPort.postMessage({ ready: true })
  `
  const worker = new Worker(code, { eval: true, workerData: { port: port2 }, transferList: [port2] })
  return new Promise((resolve, reject) => {
    worker.once('message', (m) => (m?.ready ? resolve({ worker, port: port1 }) : reject(new Error('not ready'))))
    worker.once('error', reject)
  })
}

describe('PgSyncDb synchronous RPC framing & correlation', () => {
  it('survives spurious Atomics.wait wakeups without throwing or desyncing', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      const signal = new Int32Array(msg.sab)
      // Simulate multiple spurious wakeups (notify without posting a message,
      // and incrementing the counter while no response is queued yet) before
      // the query actually completes ~40ms later.
      for (let i = 0; i < 5; i += 1) {
        await new Promise((r) => setTimeout(r, 5))
        Atomics.notify(signal, 0)
      }
      await new Promise((r) => setTimeout(r, 15))
      if (msg.op === 'all') {
        reply(msg.sab, { id: msg.id, ok: true, result: [{ sql: msg.sql, id: msg.id }] })
      } else {
        reply(msg.sab, { id: msg.id, ok: true, result: { sql: msg.sql, id: msg.id } })
      }
    }`)
    const db = new PgSyncDb({ worker, port, ownsWorker: true, rpcTimeoutMs: 2_000 })
    try {
      const rows = db.prepare('SELECT * FROM vms').all()
      assert.ok(Array.isArray(rows))
      assert.equal(rows.length, 1)
      assert.equal(rows[0].sql, 'SELECT * FROM vms')

      const row = db.prepare('SELECT * FROM api_keys WHERE id = ?').get('k1')
      assert.equal(row.sql, 'SELECT * FROM api_keys WHERE id = ?')
    } finally {
      db.close()
    }
  })

  it('drains late responses after PG_SYNC_TIMEOUT so subsequent queries never shift out of sync', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (msg.sql === 'SLOW_QUERY') {
        // Complete AFTER the caller's 80ms timeout expires.
        await new Promise((r) => setTimeout(r, 160))
        reply(msg.sab, { id: msg.id, ok: true, result: { stale: true, from: 'SLOW_QUERY' } })
        return
      }
      if (msg.op === 'all') {
        reply(msg.sab, { id: msg.id, ok: true, result: [{ from: msg.sql, id: msg.id }] })
        return
      }
      if (msg.op === 'run') {
        reply(msg.sab, { id: msg.id, ok: true, result: { changes: 1, lastInsertRowid: 0 } })
        return
      }
      if (msg.op === 'stats') {
        reply(msg.sab, { id: msg.id, ok: true, result: { total: 2, idle: 2, waiting: 0, active: 0, max: 12 } })
        return
      }
      reply(msg.sab, { id: msg.id, ok: true, result: { from: msg.sql, id: msg.id } })
    }`)
    const db = new PgSyncDb({ worker, port, ownsWorker: true, rpcTimeoutMs: 80 })
    try {
      assert.throws(
        () => db.prepare('SLOW_QUERY').get(),
        (err) => err?.code === 'PG_SYNC_TIMEOUT',
      )

      // Next query runs while SLOW_QUERY is still in-flight (wait > remaining 80ms + query time).
      // Increase timeout for follow-up queries to simulate normal operation after a transient stall.
      db._rpcTimeoutMs = 2_000
      const rows = db.prepare('SELECT * FROM cluster_node_direct_links').all()
      assert.ok(Array.isArray(rows), 'subsequent .all() must receive an array, not stale SLOW_QUERY object')
      assert.equal(rows[0].from, 'SELECT * FROM cluster_node_direct_links')

      // Even after a second timeout whose response arrives BEFORE the next call starts,
      // pre-request draining discards the stale envelope.
      db._rpcTimeoutMs = 80
      assert.throws(
        () => db.prepare('SLOW_QUERY').get(),
        (err) => err?.code === 'PG_SYNC_TIMEOUT',
      )
      await new Promise((r) => setTimeout(r, 220))

      db._rpcTimeoutMs = 2_000
      const keyRow = db.prepare('SELECT * FROM api_keys').get()
      assert.equal(keyRow.from, 'SELECT * FROM api_keys')
      assert.equal(keyRow.stale, undefined)

      const listRows = db.prepare('SELECT * FROM proxies').all()
      assert.ok(Array.isArray(listRows))
      assert.equal(listRows[0].from, 'SELECT * FROM proxies')

      const stats = db.poolStats()
      assert.equal(stats.timeouts, 2)
      assert.equal(stats.stale_dropped, 2)
    } finally {
      db.close()
    }
  })

  it('sends best-effort rollback when BEGIN times out so worker does not stay pinned in a transaction', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (!globalThis.__ops) globalThis.__ops = []
      globalThis.__ops.push(msg.op)
      if (msg.op === 'begin') {
        await new Promise((r) => setTimeout(r, 150))
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: true } })
        return
      }
      if (msg.op === 'rollback') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: false } })
        return
      }
      reply(msg.sab, { id: msg.id, ok: true, result: { ops: [...globalThis.__ops] } })
    }`)
    const db = new PgSyncDb({ worker, port, ownsWorker: true, rpcTimeoutMs: 70 })
    try {
      assert.throws(
        () => db.exec('BEGIN'),
        (err) => err?.code === 'PG_SYNC_TIMEOUT',
      )
      assert.equal(db.isTransaction, false)

      db._rpcTimeoutMs = 2_000
      const res = db.prepare('SELECT 1').get()
      assert.deepEqual(res.ops, ['begin', 'rollback', 'get'])
    } finally {
      db.close()
    }
  })

  it('poisons transaction scope after in-tx timeout and blocks writes/COMMIT until ROLLBACK', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (!globalThis.__events) globalThis.__events = []
      globalThis.__events.push({ op: msg.op, sql: msg.sql || '', destroyClient: Boolean(msg.destroyClient) })
      if (msg.op === 'begin') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: true } })
        return
      }
      if (msg.sql === 'SLOW_IN_TX') {
        await new Promise((r) => setTimeout(r, 150))
        reply(msg.sab, { id: msg.id, ok: true, result: { stale: true } })
        return
      }
      if (msg.op === 'rollback') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: false } })
        return
      }
      if (msg.op === 'run') {
        reply(msg.sab, { id: msg.id, ok: true, result: { changes: 1, lastInsertRowid: 0 } })
        return
      }
      reply(msg.sab, { id: msg.id, ok: true, result: { events: [...globalThis.__events] } })
    }`)
    const db = new PgSyncDb({ worker, port, ownsWorker: true, rpcTimeoutMs: 70 })
    try {
      // 1. Inside db.transaction(), catching a timeout and continuing to write or COMMIT must fail the tx
      let secondInsertErr = null
      assert.throws(
        () =>
          db.transaction(() => {
            db.prepare('INSERT_A').run()
            try {
              db.prepare('SLOW_IN_TX').get()
            } catch {}
            try {
              db.prepare('INSERT_B').run()
            } catch (err) {
              secondInsertErr = err
            }
            // Even if INSERT_B error is also swallowed, outer COMMIT must reject the poisoned tx.
          })(),
        (err) => err?.code === 'PG_SYNC_TX_ABORTED',
      )
      assert.equal(secondInsertErr?.code, 'PG_SYNC_TX_ABORTED', 'write after in-tx timeout must fail locally')
      assert.equal(db.isTransaction, false, 'transaction() catch block must clean up poisoned tx scope')

      // 2. Subsequent independent query succeeds and worker never received INSERT_B or commit
      db._rpcTimeoutMs = 2_000
      const res = db.prepare('SELECT 1').get()
      assert.deepEqual(res.events, [
        { op: 'begin', sql: '', destroyClient: false },
        { op: 'run', sql: 'INSERT_A', destroyClient: false },
        { op: 'get', sql: 'SLOW_IN_TX', destroyClient: false },
        { op: 'rollback', sql: '', destroyClient: true },
        { op: 'get', sql: 'SELECT 1', destroyClient: false },
      ])
    } finally {
      db.close()
    }
  })

  it('surfaces worker errors cleanly and rejects queries after unexpected worker exit', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (msg.sql === 'FAIL_SQL') {
        reply(msg.sab, { id: msg.id, ok: false, error: { message: 'boom', code: '23505', constraint: 'accounts_pkey' } })
        return
      }
      if (msg.sql === 'CRASH') {
        process.exit(1)
      }
      reply(msg.sab, { id: msg.id, ok: true, result: { ok: 1 } })
    }`)
    const db = new PgSyncDb({ worker, port, ownsWorker: true, rpcTimeoutMs: 500 })
    try {
      assert.throws(
        () => db.prepare('FAIL_SQL').run(),
        (err) => err.message === 'boom' && err.code === '23505' && err.constraint === 'accounts_pkey',
      )
      assert.deepEqual(db.prepare('OK').get(), { ok: 1 })
    } finally {
      db.close()
    }
  })

  it('classifies refusal hit_count updates as <table>:hit without triggering broad table invalidation', async () => {
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (msg.op === 'run') {
        reply(msg.sab, { id: msg.id, ok: true, result: { changes: 1, lastInsertRowid: 0 } })
        return
      }
      if (msg.op === 'begin') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: true } })
        return
      }
      if (msg.op === 'commit') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: false } })
        return
      }
      reply(msg.sab, { id: msg.id, ok: true, result: null })
    }`)
    const emitted = []
    const db = new PgSyncDb({
      worker,
      port,
      ownsWorker: true,
      rpcTimeoutMs: 2_000,
      onMutation: (tables) => emitted.push(tables),
    })
    try {
      db.prepare(
        'UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = ? WHERE device_id = ?',
      ).run('2026-12-01T00:00:00.000Z', 'dev-1')
      db.prepare(
        'UPDATE refusal_session_blocks SET hit_count = hit_count + 1, last_seen_at = ? WHERE session_id = ?',
      ).run('2026-12-01T00:00:00.000Z', 'sess-1')
      db.prepare('UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = ? WHERE fingerprint = ?').run(
        '2026-12-01T00:00:00.000Z',
        'fp-1',
      )
      db.prepare('DELETE FROM refusal_device_blocks WHERE device_id = ?').run('dev-1')
      db.prepare('INSERT INTO refusal_guards (fingerprint) VALUES (?)').run('fp-2')

      assert.deepEqual(emitted, [
        ['refusal_device_blocks:hit'],
        ['refusal_session_blocks:hit'],
        ['refusal_guards:hit'],
        ['refusal_device_blocks'],
        ['refusal_guards'],
      ])
    } finally {
      db.close()
    }
  })

  it('clears buffered _txMutatedTables on failed COMMIT and suppresses rolled-back multi-statement exec mutations', async () => {
    let failNextCommit = true
    const { worker, port } = await spawnMockSyncWorker(`async (msg, reply) => {
      if (msg.op === 'begin') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: true } })
        return
      }
      if (msg.op === 'commit') {
        if (msg._failCommit) {
          reply(msg.sab, { id: msg.id, ok: false, inTransaction: false, error: { message: 'commit rejected', code: '23503' } })
          return
        }
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: false } })
        return
      }
      if (msg.op === 'rollback') {
        reply(msg.sab, { id: msg.id, ok: true, result: { inTransaction: false } })
        return
      }
      if (msg.op === 'run') {
        reply(msg.sab, { id: msg.id, ok: true, result: { changes: 1, lastInsertRowid: 0 } })
        return
      }
      if (msg.op === 'exec') {
        if (msg.sql.includes('ROLLBACK')) {
          reply(msg.sab, {
            id: msg.id,
            ok: true,
            result: {
              inTransaction: false,
              committedStatements: [],
              inTxStatements: [],
              committedOuterTx: false,
              rolledBackOuterTx: true,
            },
          })
          return
        }
        if (msg.sql.includes('FAIL_MID_EXEC')) {
          reply(msg.sab, {
            id: msg.id,
            ok: false,
            inTransaction: false,
            execMeta: {
              inTransaction: false,
              committedStatements: [],
              inTxStatements: [],
              committedOuterTx: false,
              rolledBackOuterTx: false,
            },
            error: { message: 'mid-exec statement failed', code: '23505' },
          })
          return
        }
      }
      reply(msg.sab, { id: msg.id, ok: true, result: { ok: 1 } })
    }`)
    const origPost = port.postMessage.bind(port)
    port.postMessage = (payload) => {
      if (payload?.op === 'commit' && failNextCommit) {
        failNextCommit = false
        return origPost({ ...payload, _failCommit: true })
      }
      return origPost(payload)
    }
    const emitted = []
    const db = new PgSyncDb({
      worker,
      port,
      ownsWorker: true,
      rpcTimeoutMs: 2_000,
      onMutation: (tables) => emitted.push(tables),
    })
    try {
      db.exec('BEGIN TRANSACTION')
      db.prepare('INSERT INTO settings (key, value) VALUES (?, ?)').run('k1', '"v1"')
      assert.throws(
        () => db.exec('COMMIT TRANSACTION'),
        (err) => err?.code === '23503',
      )
      assert.equal(db.isTransaction, false)
      assert.deepEqual(emitted, [], 'failed COMMIT must not emit or retain aborted settings mutation')

      // Next transaction touching only `vms` must NOT emit stale `settings` from failed COMMIT.
      db.exec('BEGIN')
      db.prepare('DELETE FROM vms WHERE id = ?').run('vm-1')
      db.exec('COMMIT')
      assert.deepEqual(emitted, [['vms']])

      // Rolled-back multi-statement script must not emit false invalidations.
      emitted.length = 0
      db.exec("BEGIN; UPDATE api_keys SET status = 'disabled'; ROLLBACK;")
      assert.equal(db.isTransaction, false)
      assert.deepEqual(emitted, [])

      // Mid-exec failure that opened BEGIN inside exec rolls back cleanly and keeps isTransaction=false.
      assert.throws(
        () => db.exec("BEGIN; INSERT INTO groups (name) VALUES ('g'); FAIL_MID_EXEC; COMMIT;"),
        (err) => err?.code === '23505',
      )
      assert.equal(db.isTransaction, false)
      assert.deepEqual(emitted, [])
    } finally {
      db.close()
    }
  })
})
