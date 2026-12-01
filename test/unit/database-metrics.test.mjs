import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { snapshotDatabaseMetrics, snapshotDatabaseMetricsAsync } from '../../src/lib/db/database-metrics.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'

function fakeDb(values = {}, failures = new Set()) {
  const statements = []
  return {
    statements,
    prepare(sql) {
      statements.push(sql)
      if (failures.has(sql)) throw new Error('read failed')
      return {
        get() {
          if (failures.has(`${sql}:get`)) throw new Error('read failed')
          if (sql === 'SELECT 1 AS ok') return { ok: 1 }
          if (sql.startsWith('SELECT COUNT(*)')) return { count: values.migration_count ?? 0 }
          if (sql.startsWith('SELECT version')) return values.latest ?? undefined
          return { value: values[sql] }
        },
      }
    },
  }
}

test('snapshot reports the live SQLite/WAL state without exposing its path', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-db-metrics-'))
  const dbPath = path.join(tmp, 'private-name.db')
  const db = createDatabase({ dbPath })
  try {
    const snapshot = snapshotDatabaseMetrics({
      db,
      dbPath,
      usageCache: { stats: () => ({ requests: 0, hit_rate: null }) },
      now: () => Date.parse('2026-08-31T00:00:00.000Z'),
      clock: (() => {
        const samples = [10, 10.375]
        return () => samples.shift()
      })(),
    })

    assert.equal(snapshot.sampled_at, '2026-08-31T00:00:00.000Z')
    assert.equal(snapshot.database.ok, true)
    assert.equal(snapshot.database.engine, 'sqlite')
    assert.equal(snapshot.database.probe_latency_ms, 0.375)
    assert.equal(snapshot.database.journal_mode, 'wal')
    assert.equal(snapshot.database.synchronous, 1)
    assert.equal(snapshot.database.foreign_keys, true)
    assert.equal(snapshot.database.busy_timeout_ms, 5000)
    assert.ok(snapshot.database.file_size_bytes > 0)
    assert.ok(snapshot.database.page_size_bytes > 0)
    assert.ok(snapshot.database.page_count > 0)
    assert.ok(snapshot.database.migration_count > 0)
    assert.match(snapshot.database.latest_migration, /^\d+$/)
    assert.equal(snapshot.usage_cache.requests, 0)
    assert.equal(JSON.stringify(snapshot).includes(tmp), false)
    assert.equal(JSON.stringify(snapshot).includes('private-name.db'), false)
  } finally {
    db.close()
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('snapshot derives page usage and treats absent database files as real zeroes', () => {
  const db = fakeDb({
    'PRAGMA journal_mode': 'wal',
    'PRAGMA synchronous': 1,
    'PRAGMA foreign_keys': 1,
    'PRAGMA busy_timeout': 5000,
    'PRAGMA page_size': 4096,
    'PRAGMA page_count': 10,
    'PRAGMA freelist_count': 3,
    migration_count: 2,
    latest: { version: '002', applied_at: '2026-08-30T00:00:00.000Z' },
  })
  const missing = path.join(os.tmpdir(), `missing-kin-${process.pid}-${Date.now()}.db`)
  const snapshot = snapshotDatabaseMetrics({ db, dbPath: missing, usageCache: null, clock: () => 1 })

  assert.equal(snapshot.database.used_pages, 7)
  assert.equal(snapshot.database.used_bytes, 28_672)
  assert.equal(snapshot.database.free_ratio, 0.3)
  assert.equal(snapshot.database.file_size_bytes, 0)
  assert.equal(snapshot.database.wal_size_bytes, 0)
  assert.equal(snapshot.database.shm_size_bytes, 0)
  assert.equal(snapshot.usage_cache, null)
  assert.ok(db.statements.every((sql) => /^(SELECT 1|SELECT (COUNT|version)|PRAGMA )/.test(sql)))
  assert.ok(db.statements.every((sql) => !/(checkpoint|vacuum|optimize|integrity|quick_check)/i.test(sql)))
})

test('snapshot preserves partial results when the probe or a metric read fails', () => {
  const db = fakeDb(
    {
      'PRAGMA journal_mode': 'wal',
      'PRAGMA synchronous': 1,
      'PRAGMA foreign_keys': 1,
      'PRAGMA busy_timeout': 5000,
      'PRAGMA page_size': 4096,
      'PRAGMA page_count': 0,
      'PRAGMA freelist_count': 0,
    },
    new Set(['SELECT 1 AS ok', 'PRAGMA synchronous']),
  )
  const snapshot = snapshotDatabaseMetrics({ db, dbPath: null, usageCache: { stats: () => null } })

  assert.equal(snapshot.database.ok, false)
  assert.equal(snapshot.database.probe_latency_ms, null)
  assert.equal(snapshot.database.journal_mode, 'wal')
  assert.equal(snapshot.database.synchronous, null)
  assert.equal(snapshot.database.page_count, 0)
  assert.equal(snapshot.database.used_pages, 0)
  assert.equal(snapshot.database.used_bytes, 0)
  assert.equal(snapshot.database.free_ratio, null)
  assert.equal(snapshot.database.file_size_bytes, null)
})

test('snapshot returns null for unavailable page inputs and cache stats failures', () => {
  const db = new DatabaseSync(':memory:')
  try {
    const snapshot = snapshotDatabaseMetrics({
      db,
      dbPath: null,
      usageCache: {
        stats() {
          throw new Error('cache unavailable')
        },
      },
    })
    assert.equal(snapshot.database.migration_count, null)
    assert.equal(snapshot.database.latest_migration, null)
    assert.equal(snapshot.usage_cache, null)
  } finally {
    db.close()
  }
})

test('resolvePgConfig caps syncPoolMax at 6, allocates remainder to asyncPoolMax, and configures idle tx timeout + keepAlive', async () => {
  const defCfg = resolvePgConfig({ connectionString: 'postgresql://u:p@127.0.0.1:5432/db', env: {} })
  assert.equal(defCfg.max, 25)
  assert.equal(defCfg.syncPoolMax, 6)
  assert.equal(defCfg.asyncPoolMax, 19)
  assert.equal(defCfg.idleInTransactionSessionTimeoutMs, 30_000)

  const bigCfg = resolvePgConfig({
    connectionString: 'postgresql://u:p@127.0.0.1:5432/db',
    env: { VM2API_DB_MAX_OPEN_CONNS: '200', VM2API_DB_IDLE_TX_TIMEOUT_MS: '45000' },
  })
  assert.equal(bigCfg.syncPoolMax, 6)
  assert.equal(bigCfg.asyncPoolMax, 194)
  assert.equal(bigCfg.idleInTransactionSessionTimeoutMs, 45_000)

  const smallCfg = resolvePgConfig({
    connectionString: 'postgresql://u:p@127.0.0.1:5432/db',
    env: { VM2API_DB_MAX_OPEN_CONNS: '8' },
  })
  assert.equal(smallCfg.syncPoolMax, 2)
  assert.equal(smallCfg.asyncPoolMax, 6)

  const minCfg = resolvePgConfig({
    connectionString: 'postgresql://u:p@127.0.0.1:5432/db',
    env: { VM2API_DB_MAX_OPEN_CONNS: '4' },
  })
  assert.equal(minCfg.syncPoolMax, 2)
  assert.equal(minCfg.asyncPoolMax, 2)

  const pool = createPgPool(bigCfg)
  try {
    assert.equal(pool.options.max, 194)
    assert.equal(pool.options.keepAlive, true)
    assert.equal(pool.options.keepAliveInitialDelayMillis, 30_000)
    assert.equal(pool.options.idle_in_transaction_session_timeout, 45_000)
  } finally {
    await pool.end()
  }
})

test('snapshotDatabaseMetricsAsync coalesces PG metadata queries to <= 3 concurrent pool queries', async () => {
  let inflight = 0
  let maxConcurrent = 0
  let queryCount = 0
  const fakePool = {
    totalCount: 3,
    idleCount: 2,
    waitingCount: 0,
    options: { max: 19 },
    async query(sql) {
      const text = String(sql)
      if (text === 'SELECT 1 AS ok') return { rows: [{ ok: 1 }] }
      queryCount += 1
      inflight += 1
      if (inflight > maxConcurrent) maxConcurrent = inflight
      await new Promise((r) => setTimeout(r, 10))
      inflight -= 1
      if (text.includes('pg_stat_database')) {
        return {
          rows: [
            {
              server_version: '18.1',
              db_name: 'vm2api',
              db_size_bytes: 1_048_576,
              max_connections: 100,
              blks_hit: 950,
              blks_read: 50,
              deadlocks: 0,
              conn_total: 8,
              conn_active: 2,
              conn_idle: 6,
            },
          ],
        }
      }
      if (text.includes('schema_migrations')) {
        return {
          rows: [
            {
              migration_count: 16,
              latest_migration: '016',
              latest_migration_at: '2026-12-01T00:00:00.000Z',
              last_aggregated_at: '2026-12-01T12:00:00.000Z',
              last_aggregated_id: 'log-1',
              watermark_updated_at: '2026-12-01T12:00:05.000Z',
            },
          ],
        }
      }
      if (text.includes('vm2api_table_sizes')) {
        return {
          rows: [
            {
              table_name: 'usage_logs',
              total_bytes: 500_000,
              table_bytes: 300_000,
              index_bytes: 200_000,
              est_rows: 1000,
            },
          ],
        }
      }
      return { rows: [] }
    },
  }

  const snap = await snapshotDatabaseMetricsAsync({
    db: { engine: 'postgres', poolStats: () => ({ total: 2, idle: 2, waiting: 0, active: 0, max: 6 }) },
    pgPool: fakePool,
  })
  assert.equal(snap.database.ok, true)
  assert.equal(snap.database.pg_version, '18.1')
  assert.equal(snap.database.pg_cache_hit_ratio, 0.95)
  assert.equal(snap.database.pg_connections_total, 8)
  assert.equal(snap.database.migration_count, 16)
  assert.equal(snap.database.latest_migration, '016')
  assert.equal(snap.database.pg_dashboard_watermark?.last_aggregated_at, '2026-12-01T12:00:00.000Z')
  assert.equal(snap.database.pg_top_tables?.length, 1)
  assert.ok(queryCount <= 3, `expected <= 3 PG metric queries, got ${queryCount}`)
  assert.ok(maxConcurrent <= 3, `expected <= 3 concurrent PG metric queries, got ${maxConcurrent}`)
})
