import test from 'node:test'
import assert from 'node:assert/strict'
import { snapshotDatabaseMetricsAsync } from '../../src/lib/db/database-metrics.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'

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

test('createPgPool parses TIMESTAMP WITHOUT TIME ZONE as deterministic UTC regardless of host TZ', async () => {
  const pool = createPgPool({ host: '127.0.0.1', port: 5432, user: 'u', database: 'd' })
  try {
    const customTypes = pool.options.types
    const parseTimestamp = customTypes.getTypeParser(1114, 'text')
    const parseTimestamptz = customTypes.getTypeParser(1184, 'text')
    const parseInt8 = customTypes.getTypeParser(20, 'text')

    assert.equal(parseTimestamp('2026-12-08 04:20:30.125'), '2026-12-08T04:20:30.125Z')
    assert.equal(parseTimestamp('2026-12-08T04:20:30'), '2026-12-08T04:20:30.000Z')
    assert.equal(parseTimestamp(null), null)
    assert.equal(parseTimestamptz('2026-12-08 12:20:30+08'), '2026-12-08T04:20:30.000Z')
    assert.equal(parseInt8('42'), 42)
    assert.equal(parseInt8(null), null)
  } finally {
    await pool.end()
  }
})
