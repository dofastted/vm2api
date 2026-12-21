/**
 * Live PostgreSQL integration test suite.
 * Runs automatically when `VM2API_TEST_PG_URL` is provided; skips cleanly in SQLite-only runs.
 */
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import pg from 'pg'
import {
  closeDatabaseAsync,
  getDb,
  getDbEngine,
  getPgPool,
  openDatabaseAsync,
  withTransaction,
} from '../../src/lib/db/database.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { UsersRepo } from '../../src/lib/db/repos/users-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { AccountsRepo } from '../../src/lib/db/repos/accounts-repo.mjs'
import { DailySessionGateRepo } from '../../src/lib/db/repos/daily-session-gate-repo.mjs'
import { JevUsageRepo } from '../../src/lib/db/repos/jev-usage-repo.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { RefusalSessionBlocksRepo } from '../../src/lib/db/repos/refusal-session-blocks-repo.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { snapshotDatabaseMetricsAsync } from '../../src/lib/db/database-metrics.mjs'
import { applyPgMigrations, PG_MIGRATIONS_DIR } from '../../src/lib/db/pg/migrations-runner.mjs'
import {
  DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY,
  DASHBOARD_ROLLUP_SCHEMA_VERSION,
  DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY,
  _resetAggregatorIdleState,
  markDashboardUsageDirty,
  readDashboardRollupStateAsync,
  resetWatermarkBefore,
  runDashboardAggregation,
} from '../../src/lib/db/pg/dashboard-aggregator.mjs'
import { readAll, selectLeastInflightReader, usagePoolEnabled, usageRead } from '../../src/lib/db/sqlite-pool.mjs'
import { ownerPred, ownerPredPg } from '../../src/lib/db/repos/usage-log-preds.mjs'
import { PANEL_STATUS_SYM, createSendCachedJson, deriveEtag } from '../../src/lib/http/respond.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { buildDashboard } from '../../src/lib/admin/panel-api.mjs'
import { enqueueWrite, flushWrites } from '../../src/lib/db/write-behind.mjs'
import { buildPgToolInvocation } from '../../src/lib/admin/backup-core.mjs'
import { MultiTierCacheClient, getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { readPoolRows } from '../../../../scripts/verify-oauth-egress.mjs'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'

const PG_URL = getTestPgUrl()

/**
 * Record every statement a pool runs, through `pool.query` and through checked-out clients
 * (the billing reads run `BEGIN READ ONLY; SET LOCAL jit = off; ...` on their own client).
 * Returns `{ sql, clients, restore }`: `sql` = all texts, `clients` = per-client text lists.
 */
function spyPoolSql(pool) {
  const text = (a) => (typeof a === 'string' ? a : a?.text || '')
  const sql = []
  const clients = []
  const origQuery = pool.query
  const origConnect = pool.connect
  pool.query = function (...args) {
    sql.push(text(args[0]))
    return origQuery.apply(this, args)
  }
  pool.connect = function (...args) {
    // `pool.query` checks out through `connect(callback)`: already recorded above.
    if (typeof args[0] === 'function') return origConnect.apply(this, args)
    return origConnect.apply(this, args).then((client) => wrapClient(client))
  }
  const wrapClient = (client) => {
    const seen = []
    clients.push(seen)
    const clientQuery = client.query
    client.query = function (...qa) {
      seen.push(text(qa[0]))
      sql.push(text(qa[0]))
      return clientQuery.apply(this, qa)
    }
    const release = client.release
    client.release = function (...ra) {
      client.query = clientQuery
      client.release = release
      return release.apply(this, ra)
    }
    return client
  }
  return {
    sql,
    clients,
    restore() {
      pool.query = origQuery
      pool.connect = origConnect
    },
  }
}

async function withTestSchema(baseUrl, fn) {
  return withPgTestSchema(fn, { baseUrl, prefix: 'vm2api_it' })
}

test('PostgreSQL end-to-end engine, repos, read pool, metrics, aggregation, and cache', { skip: !PG_URL }, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-pg-it-'))
    try {
      await openDatabaseAsync({
        dataDir: tmpDir,
        driver: 'postgres',
        connectionString: schemaUrl,
        pooled: true,
        enableAggregator: false,
      })

      assert.equal(getDbEngine(), 'postgres')
      assert.equal(usagePoolEnabled(), true)
      const db = getDb()
      const pool = getPgPool()

      // 1. Settings + Transactions + Rollback
      const settings = new SettingsRepo(db)
      settings.set('pg_test_key', { hello: 'world' })
      assert.deepEqual(settings.get('pg_test_key'), { hello: 'world' })

      assert.throws(() => {
        withTransaction(db, () => {
          settings.set('rolled_back_key', 'should_not_exist')
          throw new Error('force rollback')
        })
      }, /force rollback/)
      assert.equal(settings.get('rolled_back_key', null), null)

      // 2. Users (case-insensitive username) + ApiKeyStore (with ApiKeyCache)
      const users = new UsersRepo(db)
      users.insert({
        id: 'u_pg_1',
        username: 'AlicePG',
        email: 'alice@example.com',
        password_hash: 'hash',
        role: 'admin',
        balance: 50,
      })
      assert.equal(users.getByUsername('alicepg')?.id, 'u_pg_1')

      const keyStore = new ApiKeyStore({ db })
      const created = keyStore.create({ name: 'pg-key', user_id: 'u_pg_1', quota: 100 })
      const auth1 = keyStore.authenticate(created.key)
      assert.equal(auth1.ok, true)
      assert.equal(auth1.record.id, created.id)
      // Second call hits L1 ApiKeyCache
      const auth2 = keyStore.authenticate(created.key)
      assert.equal(auth2.ok, true)
      assert.ok(getCacheRuntime().stats().l1.hits >= 1)

      // 3. VmPools unique constraint (PG 23505 -> vm_pool_name_taken)
      const pools = new VmPoolsRepo(db)
      pools.insert({ name: 'AlphaPool' })
      assert.throws(
        () => pools.insert({ name: 'alphapool' }),
        (e) => e.code === 'vm_pool_name_taken',
      )

      // 4. AccountRuntimeRepo (json_each + GREATEST + INSERT OR IGNORE)
      const rtRepo = new AccountRuntimeRepo(db)
      rtRepo.writeHeartbeat({
        account_id: 'acct_1',
        vm_id: 'vm_1',
        status: 'healthy',
        credential_generation: 3,
        worker_heartbeat_at: Date.now(),
        worker_status: { ok: true },
        refresh_status: 'ok',
      })
      rtRepo.writeHeartbeat({
        account_id: 'acct_1',
        vm_id: 'vm_1',
        status: 'healthy',
        credential_generation: 1,
        worker_heartbeat_at: Date.now() + 10,
        worker_status: { ok: true },
        refresh_status: 'ok',
      })
      const snaps = rtRepo.schedulingSnapshot(['acct_1'])
      assert.equal(snaps.size, 1)
      assert.equal(snaps.get('acct_1').state.credential_generation, 3)

      // 5. ThinkingOwnerStore (BIGINT created_at + json_each + INSERT OR IGNORE)
      const thinking = new ThinkingOwnerStore({ db })
      thinking.record(['sig_key_1', 'sig_key_2'], 'acct_1', Date.now())
      const owners = thinking.ownersOf(['sig_key_1', 'sig_key_2'])
      assert.equal(owners.get('sig_key_1'), 'acct_1')

      // 6. UsageLogsRepo + UsageLogsView + StatisticsRepo + off-thread pg-read-worker
      const logs = new UsageLogsRepo(db)
      const now = new Date().toISOString()
      logs.insertSummary({
        id: 'log_pg_1',
        request_id: 'req_pg_1',
        ts: now,
        model: 'claude-sonnet-4-5',
        status: 200,
        duration_ms: 420,
        first_token_ms: 120,
        input_tokens: 1000,
        output_tokens: 250,
        cache_read_tokens: 500,
        total_cost: 0.015,
        actual_cost: 0.015,
        user_id: 'u_pg_1',
        api_key_id: created.id,
        vm_id: 'vm_1',
        account_id: 'acct_1',
      })

      const viewRes = await usageRead({ kind: 'view', method: 'listBatch', args: [{ limit: 10 }] })
      assert.equal(viewRes.logs.length, 1)
      assert.equal(viewRes.logs[0].requestId, 'req_pg_1')

      const statsRes = await usageRead({
        kind: 'stats',
        method: 'statistics',
        args: [{ range: 'today', dimension: 'model', tz: 'UTC' }],
      })
      assert.equal(statsRes.totals.requests, 1)

      const asyncRows = await readAll('SELECT COUNT(*) AS c FROM usage_logs')
      assert.equal(Number(asyncRows[0].c), 1)

      // 7. Write-behind savepoint isolation: a failing callback must NOT poison the batch (25P02)
      enqueueWrite(() => {
        // Trigger a PG SQL error (duplicate PK on settings with invalid syntax / constraint violation)
        db.prepare('INSERT INTO users (id, email, username, password_hash) VALUES (?, ?, ?, ?)').run(
          'u_pg_1',
          'dup@example.com',
          'AlicePG',
          'h',
        )
      })
      enqueueWrite(() => {
        settings.set('write_behind_survived', { ok: true })
      })
      flushWrites()
      assert.deepEqual(settings.get('write_behind_survived'), { ok: true })

      // 8. Case-insensitive LIKE search parity across UsageLogsRepo and UsageLogsView
      logs.insertSummary({
        id: 'log_pg_case',
        request_id: 'REQ_UPPER_CASE_99',
        ts: now,
        path: '/v1/Messages',
        model: 'claude-sonnet-4-5',
        status: 500,
        error_code: 'UPSTREAM_ERROR',
        error_message: 'Anthropic Overload Notice',
        user_id: 'u_pg_1',
        api_key_id: created.id,
      })
      logs.insertSummary({
        id: 'log_pg_cancel',
        request_id: 'req_pg_cancel_1',
        ts: now,
        model: 'claude-sonnet-4-5',
        status: 200,
        error_code: 'client_aborted',
        user_id: 'u_pg_1',
        api_key_id: created.id,
      })
      assert.equal(logs.query({ q: 'anthropic overload' }).items.length, 1)
      assert.equal(logs.query({ q: 'req_upper_case' }).items.length, 1)
      const viewSearch = new UsageLogsView(db).listBatch({ q: 'ANTHROPIC OVERLOAD' })
      assert.equal(viewSearch.logs.length, 1)
      assert.equal(viewSearch.logs[0].requestId, 'REQ_UPPER_CASE_99')

      // 9. Dashboard aggregation rollup (ignores client_aborted in error_requests & prunes stale outbox >24h)
      await pool.query(
        "INSERT INTO scheduler_outbox (event_type, created_at) VALUES ('stale_ev', NOW() - INTERVAL '48 hours')",
      )
      await pool.query(
        "INSERT INTO auth_cache_invalidation_outbox (key_hash, reason, created_at) VALUES ('old_hash', 'rotated', NOW() - INTERVAL '48 hours')",
      )
      const agg = await runDashboardAggregation(pool, { fullBackfill: true })
      assert.equal(agg.skipped, false)
      assert.ok(agg.hourlyBuckets >= 1)
      assert.ok(agg.dailyBuckets >= 1)
      assert.ok(agg.outboxPruned >= 2)
      const hourlyErrors = Number(
        (await pool.query('SELECT COALESCE(SUM(error_requests), 0)::bigint AS e FROM usage_dashboard_hourly')).rows[0]
          ?.e || 0,
      )
      assert.equal(hourlyErrors, 1, 'client_aborted must not be counted as an error in dashboard rollup')

      // 9b. Verify 015/016 migrations (idempotent re-run, indexes, dropped redundant indexes, new agg cols),
      //     boundary `:00:00.001Z` zero-drop incremental aggregation, actual_cost NULL parity, and resetWatermarkBefore.
      const reapplied = await applyPgMigrations(pool)
      assert.deepEqual(reapplied, [], 'applyPgMigrations must be idempotent on second run')
      const idxRows = (
        await pool.query(
          `SELECT c.relname AS indexname, i.indisvalid
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_index i ON i.indexrelid = c.oid
           WHERE n.nspname = current_schema()
             AND c.relname IN (
               'idx_usage_logs_session_created',
               'idx_request_attempts_started_at',
               'idx_udh_users_bucket',
               'idx_udd_users_bucket',
               'idx_udh_models_bucket'
             )`,
        )
      ).rows
      const idxMap = new Map(idxRows.map((r) => [r.indexname, Boolean(r.indisvalid)]))
      assert.equal(
        idxMap.get('idx_usage_logs_session_created'),
        true,
        '015 must create valid idx_usage_logs_session_created (indisvalid=true)',
      )
      assert.equal(
        idxMap.get('idx_request_attempts_started_at'),
        true,
        '015 must create valid idx_request_attempts_started_at (indisvalid=true)',
      )
      assert.equal(idxMap.has('idx_udh_users_bucket'), false, '015 must drop redundant idx_udh_users_bucket')
      assert.equal(idxMap.has('idx_udd_users_bucket'), false, '015 must drop redundant idx_udd_users_bucket')
      assert.equal(idxMap.has('idx_udh_models_bucket'), false, '015 must drop redundant idx_udh_models_bucket')

      // Insert a boundary row at :00:00.001Z in a historical UTC hour with 5m/1h cache tokens, TTFT, and actual_cost=NULL
      const boundaryHour = '2026-05-10T10:00:00.000Z'
      const boundaryTs = '2026-05-10T10:00:00.001Z'
      const laterTs = '2026-05-10T11:30:00.000Z'
      logs.insertSummary({
        id: 'log_pg_boundary_1',
        request_id: 'req_pg_boundary_1',
        ts: boundaryTs,
        model: 'claude-sonnet-4-5',
        status: 200,
        duration_ms: 350,
        first_token_ms: 85,
        input_tokens: 100,
        output_tokens: 50,
        cache_creation_tokens: 300,
        cache_creation_5m_tokens: 200,
        cache_creation_1h_tokens: 100,
        total_cost: 1.25,
        actual_cost: null,
        user_id: 'u_pg_1',
        api_key_id: created.id,
      })
      logs.insertSummary({
        id: 'log_pg_boundary_2',
        request_id: 'req_pg_boundary_2',
        ts: laterTs,
        model: 'claude-sonnet-4-5',
        status: 200,
        duration_ms: 250,
        first_token_ms: 65,
        input_tokens: 50,
        output_tokens: 25,
        cache_creation_tokens: 60,
        cache_creation_5m_tokens: 40,
        cache_creation_1h_tokens: 20,
        total_cost: 0.75,
        actual_cost: 0.5,
        user_id: 'u_pg_1',
        api_key_id: created.id,
      })
      await resetWatermarkBefore(pool, '2026-05-10T12:15:00.000Z')
      const incAgg = await runDashboardAggregation(pool, { fullBackfill: false })
      assert.equal(incAgg.skipped, false)

      const hBoundary = (
        await pool.query(
          `SELECT total_requests, cache_creation_5m_tokens, cache_creation_1h_tokens,
                  total_ttft_ms, ttft_count, total_cost, actual_cost
           FROM usage_dashboard_hourly
           WHERE bucket_start = $1::timestamptz`,
          [boundaryHour],
        )
      ).rows[0]
      assert.ok(hBoundary, ':00:00.001Z boundary row must not be dropped by incremental aggregation')
      assert.equal(Number(hBoundary.total_requests), 1)
      assert.equal(Number(hBoundary.cache_creation_5m_tokens), 200)
      assert.equal(Number(hBoundary.cache_creation_1h_tokens), 100)
      assert.equal(Number(hBoundary.total_ttft_ms), 85)
      assert.equal(Number(hBoundary.ttft_count), 1)
      assert.equal(Number(hBoundary.total_cost), 1.25)
      assert.equal(Number(hBoundary.actual_cost), 0, 'actual_cost NULL must sum to 0 (aligned with StatisticsRepo)')

      const mBoundary = (
        await pool.query(
          `SELECT total_requests, cache_creation_5m_tokens, cache_creation_1h_tokens,
                  total_ttft_ms, ttft_count, total_duration_ms, duration_count, actual_cost
           FROM usage_dashboard_hourly_models
           WHERE bucket_start = $1::timestamptz AND model = 'claude-sonnet-4-5'`,
          [boundaryHour],
        )
      ).rows[0]
      assert.equal(Number(mBoundary.total_requests), 1)
      assert.equal(Number(mBoundary.cache_creation_5m_tokens), 200)
      assert.equal(Number(mBoundary.cache_creation_1h_tokens), 100)
      assert.equal(Number(mBoundary.total_ttft_ms), 85)
      assert.equal(Number(mBoundary.ttft_count), 1)
      assert.equal(Number(mBoundary.total_duration_ms), 350)
      assert.equal(Number(mBoundary.duration_count), 1)
      assert.equal(Number(mBoundary.actual_cost), 0)

      // Invalid date input must NOT clear watermark
      const wmBeforeInvalid = (
        await pool.query('SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1')
      ).rows[0]?.last_aggregated_at
      const badRewind = await resetWatermarkBefore(pool, 'not-a-date')
      assert.deepEqual(badRewind, { reset: false, watermark: '' })
      const wmAfterInvalid = (
        await pool.query('SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1')
      ).rows[0]?.last_aggregated_at
      assert.equal(wmAfterInvalid, wmBeforeInvalid, 'invalid timestamp must not reset watermark')

      // Concurrent serialization: resetWatermarkBefore waits for the aggregator advisory lock
      // so an in-flight aggregation pass cannot clobber the rewind.
      const lockHolder = await pool.connect()
      try {
        await lockHolder.query("SELECT pg_advisory_lock(hashtext('vm2api_dashboard_aggregator_v1'))")
        let rewindResolved = false
        const concurrentRewind = resetWatermarkBefore(pool, boundaryTs).then((r) => {
          rewindResolved = true
          return r
        })
        await new Promise((r) => setTimeout(r, 60))
        assert.equal(rewindResolved, false, 'resetWatermarkBefore must wait while aggregator holds advisory lock')
        // Simulate in-flight aggregator finishing and advancing watermark before releasing lock
        await lockHolder.query(
          "UPDATE usage_dashboard_aggregation_watermark SET last_aggregated_at = '2026-06-20T00:00:00.000Z', last_aggregated_id = 'late-row' WHERE id = 1",
        )
        await lockHolder.query("SELECT pg_advisory_unlock(hashtext('vm2api_dashboard_aggregator_v1'))")
        const rwDone = await concurrentRewind
        assert.equal(rwDone.reset, true)
        const wmAfterConcurrent = (
          await pool.query('SELECT last_aggregated_at FROM usage_dashboard_aggregation_watermark WHERE id = 1')
        ).rows[0]?.last_aggregated_at
        assert.equal(wmAfterConcurrent, boundaryTs, 'rewind must win after in-flight aggregation releases lock')
      } finally {
        await lockHolder.query("SELECT pg_advisory_unlock(hashtext('vm2api_dashboard_aggregator_v1'))").catch(() => {})
        lockHolder.release()
      }

      // Simulate reprice of historical boundary row -> resetWatermarkBefore -> incremental re-agg picks up new cost
      await pool.query("UPDATE usage_logs SET total_cost = 9.99 WHERE id = 'log_pg_boundary_1'")
      await runDashboardAggregation(pool, { fullBackfill: false })
      const hRepriced = (
        await pool.query('SELECT total_cost FROM usage_dashboard_hourly WHERE bucket_start = $1::timestamptz', [
          boundaryHour,
        ])
      ).rows[0]
      assert.ok(
        Math.abs(Number(hRepriced.total_cost) - 9.99) < 1e-6,
        'resetWatermarkBefore must refresh repriced bucket',
      )

      // 10. CacheClient falls back to PG LISTEN/NOTIFY when configured Redis is unreachable
      const fallbackCache = new MultiTierCacheClient({
        redisConfig: {
          url: 'redis://127.0.0.1:1',
          connectTimeout: 300,
          commandTimeout: 300,
          maxRetriesPerRequest: 0,
        },
      })
      try {
        await fallbackCache.connect({ pgPool: pool })
        assert.equal(fallbackCache.stats().mode, 'l1+pg_notify')
      } finally {
        await fallbackCache.close()
      }

      // 11. Database metrics async snapshot includes vm2api_table_sizes() and aggregation watermark
      const metrics = await snapshotDatabaseMetricsAsync({
        db,
        pgPool: pool,
        cacheRuntime: getCacheRuntime(),
      })
      assert.equal(metrics.database.ok, true)
      assert.equal(metrics.database.engine, 'postgres')
      assert.ok(metrics.database.file_size_bytes > 0)
      assert.ok(metrics.database.migration_count >= 4)
      assert.ok(metrics.database.pg_version)
      assert.ok(Array.isArray(metrics.database.pg_top_tables) && metrics.database.pg_top_tables.length >= 1)
      assert.ok(metrics.database.pg_dashboard_watermark?.last_aggregated_at)
      assert.ok(metrics.cache)

      // 12. PG tool invocation helper strips password from URI and encodes query spaces as %20 for libpq
      const inv = buildPgToolInvocation(
        'postgresql://vm2api:s%40cret%2Fpw@127.0.0.1:5432/vm2api?sslmode=disable&options=-c+search_path%3Dtest_s',
      )
      assert.equal(inv.env.PGPASSWORD, 's@cret/pw')
      assert.doesNotMatch(inv.uri, /s%40cret/)
      assert.doesNotMatch(inv.uri, /s@cret/)
      assert.match(inv.uri, /options=-c%20search_path%3Dtest_s/)
      assert.doesNotMatch(inv.uri, /\+search_path/)
    } finally {
      try {
        fs.rmSync(tmpDir, { recursive: true, force: true, maxRetries: 3 })
      } catch {}
    }
  })
})

test('proxy migration preserves historical timestamps and rejects ambiguous ledger repairs', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 2 })
    try {
      await applyPgMigrations(pool)
      const original = (await pool.query("SELECT * FROM schema_migrations WHERE version='058'")).rows
      assert.equal(original.length, 1)
      for (const version of ['042', '043', '049', '056']) {
        if (version === '056') await pool.query('DROP TABLE IF EXISTS scheduler_admission_state')
        // The oldest branch predates the image policy columns as well as its ledger entry.
        if (version === '042') await pool.query('ALTER TABLE api_keys DROP COLUMN key_mode, DROP COLUMN image_billing')
        await pool.query('DELETE FROM schema_migrations WHERE version = $1', [version])
        await pool.query("UPDATE schema_migrations SET name=$1, version=$2 WHERE version='058'", [
          `${version}_proxies_retired_for.sql`,
          version,
        ])
        await applyPgMigrations(pool)
        assert.deepEqual((await pool.query("SELECT * FROM schema_migrations WHERE version='058'")).rows, original)
        assert.deepEqual(await applyPgMigrations(pool), [])
      }
      await pool.query("DELETE FROM schema_migrations WHERE version='043'")
      await pool.query(`INSERT INTO schema_migrations(version,name,checksum)
        SELECT '043','043_proxies_retired_for.sql',checksum FROM schema_migrations WHERE version='058'`)
      await assert.rejects(applyPgMigrations(pool), { code: '23505' })
      await pool.query("DELETE FROM schema_migrations WHERE version='058'")
      await pool.query('ALTER TABLE proxies DROP COLUMN retired_for')
      await assert.rejects(applyPgMigrations(pool), /inconsistent proxies/)
      await pool.query('ALTER TABLE proxies ADD COLUMN retired_for TEXT')
      for (const checksum of ['', 'unknown', null]) {
        await pool.query("UPDATE schema_migrations SET checksum=$1 WHERE version='043'", [checksum])
        await assert.rejects(applyPgMigrations(pool), /inconsistent proxies/)
      }
      assert.equal((await pool.query("SELECT 1 FROM schema_migrations WHERE version='043'")).rowCount, 1)
    } finally {
      await pool.end()
    }
  })
})

test('applyPgMigrations detects and rebuilds an INVALID concurrent index left by an interrupted _notx migration', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const tmpMigDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-pg-invalid-idx-'))
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 3 })
    try {
      // 1. Copy migrations 001..014 and apply them first
      for (const f of fs.readdirSync(PG_MIGRATIONS_DIR).sort()) {
        if (/^\d+.*\.sql$/.test(f) && Number(f.split('_')[0]) < 15) {
          fs.copyFileSync(path.join(PG_MIGRATIONS_DIR, f), path.join(tmpMigDir, f))
        }
      }
      await applyPgMigrations(pool, { migrationsDir: tmpMigDir })

      // 2. Insert duplicate (session_id, created_at) rows and run a failing CREATE UNIQUE INDEX CONCURRENTLY
      //    so PostgreSQL natively leaves behind an INVALID index named idx_usage_logs_session_created.
      await pool.query(
        `INSERT INTO usage_logs (id, request_id, session_id, created_at)
         VALUES ('dup_1', 'r_dup_1', 'sess_dup', '2026-06-01T00:00:00.000Z'),
                ('dup_2', 'r_dup_2', 'sess_dup', '2026-06-01T00:00:00.000Z')`,
      )
      await assert.rejects(
        pool.query(
          `CREATE UNIQUE INDEX CONCURRENTLY idx_usage_logs_session_created
           ON usage_logs (session_id, created_at) WHERE session_id IS NOT NULL`,
        ),
        /unique/i,
      )

      const invalidRow = (
        await pool.query(
          `SELECT i.indisvalid
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_index i ON i.indexrelid = c.oid
           WHERE n.nspname = current_schema() AND c.relname = 'idx_usage_logs_session_created'`,
        )
      ).rows[0]
      assert.equal(invalidRow?.indisvalid, false, 'precondition: PG must leave an INVALID index after failure')

      // 3. Running applyPgMigrations with full migrations (015 + 016) must drop the INVALID index,
      //    rebuild it validly, and record 015 in schema_migrations.
      const newlyApplied = await applyPgMigrations(pool)
      assert.ok(newlyApplied.includes('015_pg_perf_indexes_notx.sql'))

      const validRow = (
        await pool.query(
          `SELECT i.indisvalid
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_index i ON i.indexrelid = c.oid
           WHERE n.nspname = current_schema() AND c.relname = 'idx_usage_logs_session_created'`,
        )
      ).rows[0]
      assert.equal(validRow?.indisvalid, true, '015 runner must rebuild INVALID concurrent index to indisvalid=true')
    } finally {
      await pool.end()
      fs.rmSync(tmpMigDir, { recursive: true, force: true })
    }
  })
})

test('PostgreSQL active sessions: scheduler history follows outbound changes and respects tenant scope', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 3 })
    try {
      await applyPgMigrations(pool)
      const now = Date.now()
      const iso = (ago) => new Date(now - ago).toISOString()
      const rows = [
        // [ago, scheduler_session_id, outbound_session_id, has_tools, user_id, api_key_id]
        [20 * 60_000, 'sched-history', 'out-a', 1, 'u1', 'k1'],
        [10 * 60_000, 'sched-history', 'out-a', 1, 'u1', 'k1'],
        [60_000, 'sched-history', 'out-b', 0, 'u1', 'k1'],
        [50_000, 'new-sched', 'new-out', 0, 'u1', 'k1'],
        [20 * 60_000, 'shared-sched', 'other-out', 1, 'u2', 'k2'],
        [40_000, 'shared-sched', 'my-out', 0, 'u1', 'k1'],
      ]
      for (const [i, [ago, schedulerId, outbound, hasTools, userId, keyId]] of rows.entries()) {
        await pool.query(
          `INSERT INTO usage_logs (id, request_id, created_at, scheduler_session_id, outbound_session_id, has_tools, user_id, api_key_id, status)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 200)`,
          [`log_sched_${i}`, `req_sched_${i}`, iso(ago), schedulerId, outbound, hasTools, userId, keyId],
        )
      }
      const view = new UsageLogsView(null)
      const all = await view._activeSessionsPgAsync(pool, { now })
      assert.equal(all.total, 3)
      assert.equal(all.oneOffTotal, 1)
      assert.deepEqual(
        all.rows.map((r) => [r.sid, r.one_off]),
        [
          ['my-out', 0],
          ['new-out', 1],
          ['out-b', 0],
        ],
      )
      for (const ownerKeyIds of [[], ['k1']]) {
        const { sql, params } = view._buildActiveSessionsSql({
          sinceIso: iso(5 * 60_000),
          ownerId: 'u1',
          ownerKeyIds,
          pg: true,
        })
        const owned = (await pool.query(sql, [...params, 50])).rows
        assert.equal(Number(owned[0]._one_off_total), 2)
        assert.deepEqual(
          owned.map((r) => [r.sid, r.one_off]),
          [
            ['my-out', 1],
            ['new-out', 1],
            ['out-b', 0],
          ],
        )
      }
    } finally {
      await pool.end()
    }
  })
})

test('PostgreSQL active sessions: one-off needs no history before the window, rows stay newest first', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 3 })
    try {
      await applyPgMigrations(pool)
      const now = Date.now()
      const iso = (ago) => new Date(now - ago).toISOString()
      const min = 60_000
      const rows = [
        // [ago, session_id, outbound_session_id, has_tools, api_key_id]
        [20 * min, 'conv-cs', 'out-a', 1, 'k1'],
        [10 * min, 'conv-cs', 'out-b', 1, 'k1'],
        [1 * min, 'conv-cs', 'out-c', 0, 'k1'],
        [12 * min, null, 'conv-out', 1, 'k1'],
        [50_000, null, 'conv-out', 0, 'k1'],
        [15 * min, '第三方', 'conv-3p', 0, 'k1'],
        [40_000, '第三方', 'conv-3p', 0, 'k1'],
        [30_000, null, 'side-1', 0, 'k1'],
        [9 * min, 'other-conv', 'side-2', 1, 'k1'],
        [20_000, null, 'side-2', 0, 'k1'],
      ]
      for (const [i, [ago, sessionId, outbound, hasTools, keyId]] of rows.entries()) {
        await pool.query(
          `INSERT INTO usage_logs (id, request_id, created_at, session_id, outbound_session_id, has_tools, api_key_id, status)
           VALUES ($1, $2, $3, $4, $5, $6, $7, 200)`,
          [`log_os_${i}`, `req_os_${i}`, iso(ago), sessionId, outbound, hasTools, keyId],
        )
      }
      const expected = [
        ['side-2', 1],
        ['side-1', 1],
        ['conv-3p', 0],
        ['conv-out', 0],
        ['conv-cs', 0],
      ]
      const view = new UsageLogsView(null)
      const all = await view._activeSessionsPgAsync(pool, { now })
      assert.equal(all.total, 5)
      assert.equal(all.oneOffTotal, 2)
      assert.deepEqual(
        all.rows.map((r) => [r.sid, r.one_off]),
        expected,
      )
      const top2 = await view._activeSessionsPgAsync(pool, { now, limit: 2 })
      assert.deepEqual(
        top2.rows.map((r) => r.sid),
        ['side-2', 'side-1'],
      )

      // Tenant UNION branch numbers its placeholders differently; the window start is still $1.
      const { sql, params } = view._buildActiveSessionsSql({
        sinceIso: iso(5 * min),
        ownerId: 'u-none',
        ownerKeyIds: ['k1'],
        pg: true,
      })
      const owned = (await pool.query(sql, [...params, 50])).rows
      assert.equal(Number(owned[0]._total), 5)
      assert.equal(Number(owned[0]._one_off_total), 2)
      assert.deepEqual(
        owned.map((r) => [r.sid, r.one_off]),
        expected,
      )

      // Another tenant's older rows under the same keys are not this tenant's history.
      await pool.query(
        `INSERT INTO usage_logs (id, request_id, created_at, session_id, outbound_session_id, has_tools, api_key_id, user_id, status)
         VALUES ('log_os_x', 'req_os_x', $1, NULL, 'side-1', 1, 'k2', 'u-other', 200)`,
        [iso(20 * min)],
      )
      assert.equal(Number((await pool.query(sql, [...params, 50])).rows[0]._one_off_total), 2)
      for (const ownerKeyIds of [[], ['k2']]) {
        const other = view._buildActiveSessionsSql({
          sinceIso: iso(5 * min),
          ownerId: 'u-other',
          ownerKeyIds,
          pg: true,
        })
        assert.equal((await pool.query(other.sql, [...other.params, 50])).rows.length, 0)
      }
      assert.equal((await view._activeSessionsPgAsync(pool, { now })).oneOffTotal, 1)
    } finally {
      await pool.end()
    }
  })
})

test('applyPgMigrations enforces lock_timeout and retries on 55P03 without blocking indefinitely', {
  skip: !PG_URL,
}, async (t) => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-pg-lock-'))
    t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
    fs.writeFileSync(path.join(tmpDir, '001_base.sql'), 'CREATE TABLE lock_test_tbl (id TEXT PRIMARY KEY);\n')

    const pool = new pg.Pool({ connectionString: schemaUrl, max: 4 })
    try {
      await applyPgMigrations(pool, { migrationsDir: tmpDir })
      fs.writeFileSync(
        path.join(tmpDir, '002_add_col.sql'),
        "ALTER TABLE lock_test_tbl ADD COLUMN note TEXT NOT NULL DEFAULT 'ok';\n",
      )

      // Hold an ACCESS SHARE lock in another transaction long enough to force 55P03 on ALTER TABLE.
      const blocker = await pool.connect()
      await blocker.query('BEGIN')
      await blocker.query('SELECT * FROM lock_test_tbl')
      try {
        await assert.rejects(
          () =>
            applyPgMigrations(pool, {
              migrationsDir: tmpDir,
              lockTimeoutMs: 120,
              maxLockRetries: 1,
              lockRetryDelayMs: 50,
            }),
          /lock timeout/i,
        )
      } finally {
        await blocker.query('ROLLBACK')
        blocker.release()
      }

      // Now hold the lock briefly and release mid-retry so applyPgMigrations recovers cleanly on retry.
      const briefBlocker = await pool.connect()
      await briefBlocker.query('BEGIN')
      await briefBlocker.query('SELECT * FROM lock_test_tbl')
      let briefReleased = false
      const releaseBrief = () => {
        if (briefReleased) return Promise.resolve()
        briefReleased = true
        return briefBlocker
          .query('ROLLBACK')
          .catch(() => {})
          .finally(() => briefBlocker.release())
      }
      const releaseTimer = setTimeout(() => {
        void releaseBrief()
      }, 220)
      try {
        const applied = await applyPgMigrations(pool, {
          migrationsDir: tmpDir,
          lockTimeoutMs: 120,
          maxLockRetries: 5,
          lockRetryDelayMs: 80,
        })
        assert.deepEqual(applied, ['002_add_col.sql'])
      } finally {
        clearTimeout(releaseTimer)
        await releaseBrief()
      }
    } finally {
      await pool.end()
    }
  })
})

test('a schema-scoped migration ignores the global lock, serializes its own schema and builds indexes without waiting', {
  skip: !PG_URL,
}, async (t) => {
  await withTestSchema(PG_URL, async (schemaUrl, schema) => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-pg-scope-'))
    t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
    fs.writeFileSync(path.join(tmpDir, '001_base.sql'), 'CREATE TABLE scope_tbl (id TEXT PRIMARY KEY);\n')
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 4 })
    const holder = await pool.connect()
    try {
      // Another migrator holds the database-wide lock: a schema-scoped run does not wait for it.
      // Try, never wait: a statement queued on an advisory lock is a transaction that other tests'
      // CREATE INDEX CONCURRENTLY would wait for in turn.
      const take = async (key) => {
        while (!(await holder.query('SELECT pg_try_advisory_lock(hashtext($1)) AS ok', [key])).rows[0].ok) {
          await new Promise((resolve) => setTimeout(resolve, 50))
        }
      }
      await take('vm2api_schema_migrations_v1')
      assert.deepEqual(await applyPgMigrations(pool, { migrationsDir: tmpDir, lockScope: 'schema' }), ['001_base.sql'])
      await holder.query("SELECT pg_advisory_unlock(hashtext('vm2api_schema_migrations_v1'))")

      // A second migrator on the same schema does wait.
      fs.writeFileSync(path.join(tmpDir, '002_col.sql'), 'ALTER TABLE scope_tbl ADD COLUMN note TEXT;\n')
      await take(`vm2api_schema_migrations_v1:${schema}`)
      let done = false
      const run = applyPgMigrations(pool, { migrationsDir: tmpDir, lockScope: 'schema' }).finally(() => {
        done = true
      })
      await new Promise((resolve) => setTimeout(resolve, 600))
      assert.equal(done, false)
      await holder.query('SELECT pg_advisory_unlock(hashtext($1))', [`vm2api_schema_migrations_v1:${schema}`])
      assert.deepEqual(await run, ['002_col.sql'])

      // An index build does not wait for transactions elsewhere in the database, as
      // CREATE INDEX CONCURRENTLY would: nobody else can see this schema.
      fs.writeFileSync(
        path.join(tmpDir, '003_idx_notx.sql'),
        // A leading comment that names CONCURRENTLY too, as 024 and 026 have.
        '-- Built CONCURRENTLY so writes go on.\nCREATE INDEX CONCURRENTLY IF NOT EXISTS idx_scope_tbl_note ON scope_tbl (note);\n',
      )
      await holder.query('BEGIN')
      await holder.query('SELECT txid_current()')
      try {
        const applied = await Promise.race([
          applyPgMigrations(pool, { migrationsDir: tmpDir, lockScope: 'schema' }),
          new Promise((_, reject) =>
            setTimeout(() => reject(new Error('index build waited on another transaction')), 5000),
          ),
        ])
        assert.deepEqual(applied, ['003_idx_notx.sql'])
      } finally {
        await holder.query('ROLLBACK')
      }
    } finally {
      holder.release()
      await pool.end()
    }
  })
})

test('verify-oauth-egress rejects SQLite and returns no rows when PG is unconfigured', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-egress-db-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await assert.rejects(readPoolRows({ root, env: { VM2API_DB_DRIVER: 'sqlite' } }), { code: 'sqlite_removed' })
  assert.equal(await readPoolRows({ root, env: {} }), null)
})

test('verify-oauth-egress readPoolRows queries PostgreSQL proxies table instead of returning null', {
  skip: !PG_URL,
}, async (t) => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-oauth-egress-pg-'))
    t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
    const pool = new pg.Pool({ connectionString: schemaUrl, max: 2 })
    try {
      await applyPgMigrations(pool)
      await pool.query(
        `INSERT INTO proxies (id, name, protocol, host, port, username, password, status, enabled, bound_vm_id)
         VALUES ('px-pg-1', 'pg-exit', 'socks5', '10.0.0.5', 1080, 'u', 'p', 'ok', 1, 'vm-10')`,
      )
      const rows = await readPoolRows({
        root: tmpDir,
        env: { VM2API_DB_DRIVER: 'postgres', DATABASE_URL: schemaUrl },
      })
      assert.ok(Array.isArray(rows))
      assert.equal(rows.length, 1)
      assert.equal(rows[0].id, 'px-pg-1')
      assert.equal(rows[0].bound_vm_id, 'vm-10')
    } finally {
      await pool.end()
    }
  })
})

test('Phase 3 fail-closed: resolveDbDriver and openDatabase/openDatabaseAsync reject SQLite runtime', async () => {
  const { resolveDbDriver } = await import('../../src/lib/db/pg/config.mjs')
  const { openDatabase } = await import('../../src/lib/db/database.mjs')
  await closeDatabaseAsync().catch(() => {})

  assert.equal(resolveDbDriver({ env: {} }), 'postgres')
  assert.equal(resolveDbDriver({ driver: 'auto', env: {} }), 'postgres')
  assert.equal(resolveDbDriver({ driver: 'postgres', env: {} }), 'postgres')
  assert.throws(
    () => resolveDbDriver({ driver: 'sqlite', env: {} }),
    (err) => err?.code === 'sqlite_removed' && /SQLite runtime was removed/i.test(err.message),
  )
  assert.throws(
    () => resolveDbDriver({ env: { VM2API_DB_DRIVER: 'sqlite3' } }),
    (err) => err?.code === 'sqlite_removed',
  )
  await assert.rejects(
    () => openDatabaseAsync({ driver: 'sqlite' }),
    (err) => err?.code === 'sqlite_removed',
  )
  assert.throws(
    () => openDatabase(),
    (err) => err?.code === 'sqlite_removed',
  )
})

test('Phase 4 PG18 regressions: SQL health buckets, coverageMetaCache, aggregateAsync TRUNC parity, ownerPred without COALESCE, aggregator idle/outbox/rollup, bypass write-back, least-inflight, sendCachedJson 304', {
  skip: !PG_URL,
}, async () => {
  // 1. ownerPred / ownerPredPg omit COALESCE(api_key_id, '') so idx_reqlog_key is usable
  assert.ok(!ownerPred('u1').sql.includes('COALESCE(api_key_id'))
  assert.ok(!ownerPredPg('u1', 1).sql.includes('COALESCE(api_key_id'))

  // 2. selectLeastInflightReader avoids busy reader and tie-breaks round-robin
  const fakeReaders = [
    { id: 'r0', inflight: 3 },
    { id: 'r1', inflight: 1 },
    { id: 'r2', inflight: 1 },
  ]
  const p1 = selectLeastInflightReader(fakeReaders, 0)
  assert.equal(p1.reader.id, 'r1')
  const p2 = selectLeastInflightReader(fakeReaders, p1.nextCursor)
  assert.equal(p2.reader.id, 'r2')
  fakeReaders[0].inflight = 0
  assert.equal(selectLeastInflightReader(fakeReaders, 1).reader.id, 'r0')

  // 3. createSendCachedJson stamps PANEL_STATUS_SYM = 304 on If-None-Match hit
  const written = []
  const sendCachedJson = createSendCachedJson({
    json: (res, status, body, headers) => {
      res[PANEL_STATUS_SYM] = status
      written.push({ status, body, headers })
      return true
    },
  })
  const res1 = {
    _headers: {},
    setHeader(k, v) {
      this._headers[k] = v
    },
    writeHead(code, headers) {
      this._code = code
      this._headers = headers
    },
    end() {
      this._ended = true
    },
  }
  sendCachedJson({ headers: {} }, res1, 200, { hello: 'world' }, { etag: 'W/"abc-123"', cacheStatus: 'hit' })
  assert.equal(res1[PANEL_STATUS_SYM], 200)
  assert.equal(res1._headers.ETag, 'W/"abc-123"')

  const res304 = {
    _headers: {},
    setHeader(k, v) {
      this._headers[k] = v
    },
    writeHead(code, headers) {
      this._code = code
      this._headers = headers
    },
    end() {
      this._ended = true
    },
  }
  sendCachedJson(
    { headers: { 'if-none-match': 'W/"abc-123"' } },
    res304,
    200,
    { hello: 'world' },
    { etag: 'W/"abc-123"', cacheStatus: 'hit' },
  )
  assert.equal(res304._code, 304)
  assert.equal(res304._ended, true)
  assert.equal(res304[PANEL_STATUS_SYM], 304)

  await withTestSchema(PG_URL, async (schemaUrl) => {
    await closeDatabaseAsync().catch(() => {})
    await openDatabaseAsync({ connectionString: schemaUrl, enableAggregator: false })
    try {
      const db = getDb()
      const pool = getPgPool()
      const users = new UsersRepo(db)
      const keys = new ApiKeyStore({ db })
      const logs = new UsageLogsRepo(db)
      const view = new UsageLogsView(db)
      const reqLog = new RequestLogStore({ db, dataDir: os.tmpdir(), pgPool: pool })

      users.insert({ id: 'u_p4_a', username: 'p4_a', email: 'p4a@example.com', password_hash: 'h', role: 'user' })
      users.insert({ id: 'u_p4_b', username: 'p4_b', email: 'p4b@example.com', password_hash: 'h', role: 'user' })
      const keyA = keys.create({ name: 'p4-key-a', user_id: 'u_p4_a' })
      const keyB = keys.create({ name: 'p4-key-b', user_id: 'u_p4_b' })

      const fixedNow = Date.parse('2026-07-01T12:15:00.000Z')
      const h1 = '2026-07-01T10:10:00.000Z'
      const h2 = '2026-07-01T11:40:00.000Z'
      const h3 = '2026-07-01T11:55:00.000Z'
      logs.insertSummary({
        id: 'p4_l1',
        request_id: 'p4_r1',
        ts: h1,
        model: 'claude-sonnet-4-6',
        status: 200,
        duration_ms: 100,
        first_token_ms: 50,
        input_tokens: 100,
        output_tokens: 50,
        total_cost: 0.4,
        actual_cost: 0.4,
        account_id: 'acct_p4_1',
        vm_id: 'vm_p4_1',
        user_id: 'u_p4_a',
        api_key_id: keyA.id,
      })
      logs.insertSummary({
        id: 'p4_l2',
        request_id: 'p4_r2',
        ts: h2,
        model: 'claude-sonnet-4-6',
        status: 500,
        error_code: 'upstream_500',
        duration_ms: 101,
        first_token_ms: 51,
        input_tokens: 200,
        output_tokens: 80,
        total_cost: 0.6,
        actual_cost: 0.6,
        account_id: 'acct_p4_1',
        vm_id: 'vm_p4_1',
        user_id: 'u_p4_a',
        api_key_id: keyA.id,
      })
      logs.insertSummary({
        id: 'p4_l3',
        request_id: 'p4_r3',
        ts: h3,
        model: 'claude-opus-4-6',
        status: 429,
        error_code: 'rate_limit',
        duration_ms: 200,
        first_token_ms: 80,
        input_tokens: 50,
        output_tokens: 10,
        total_cost: 0.25,
        actual_cost: 0.25,
        account_id: 'acct_p4_2',
        vm_id: 'vm_p4_2',
        user_id: 'u_p4_b',
        api_key_id: keyB.id,
      })

      // 4. aggregateAsync truncation parity across sync, repo async, production RequestLogStore (no explicit pgPool),
      //    and explicit-pgPool RequestLogStore for both day and hour buckets: (100 + 101) / 2 -> 100 (TRUNC, not 101).
      const prodReqLog = new RequestLogStore({ db, dataDir: os.tmpdir() })
      const syncAgg = logs.aggregate({ since: '2026-07-01T00:00:00.000Z', bucket: 'day', owner_user_id: 'u_p4_a' })
      const asyncAgg = await logs.aggregateAsync({
        since: '2026-07-01T00:00:00.000Z',
        bucket: 'day',
        owner_user_id: 'u_p4_a',
      })
      const prodRlAgg = await prodReqLog.aggregateAsync({
        since: '2026-07-01T00:00:00.000Z',
        bucket: 'day',
        owner_user_id: 'u_p4_a',
      })
      const rlAgg = await reqLog.aggregateAsync({
        since: '2026-07-01T00:00:00.000Z',
        bucket: 'day',
        owner_user_id: 'u_p4_a',
      })
      assert.deepEqual(asyncAgg, syncAgg)
      assert.deepEqual(prodRlAgg, syncAgg)
      assert.deepEqual(rlAgg, syncAgg)
      assert.equal(rlAgg.length, 1)
      assert.equal(rlAgg[0].requests, 2)
      assert.equal(rlAgg[0].avg_duration_ms, 100, 'TRUNC(AVG(100,101)) must be 100, matching SQLite')
      assert.equal(prodRlAgg[0].avg_duration_ms, 100, 'production RequestLogStore must also truncate AVG to 100')
      const hourSync = logs.aggregate({ since: '2026-07-01T00:00:00.000Z', bucket: 'hour', owner_user_id: 'u_p4_a' })
      const hourAsync = await prodReqLog.aggregateAsync({
        since: '2026-07-01T00:00:00.000Z',
        bucket: 'hour',
        owner_user_id: 'u_p4_a',
      })
      assert.deepEqual(hourAsync, hourSync)
      assert.equal(hourAsync.length, 2)

      // 5. PG18 SQL GROUP BY healthBuckets (upstream #3229 SSOT) exact parity between sync and async paths.
      const healthQuery = logs._healthBucketsGroupedQuery({ now: fixedNow, slots: 48, slotMin: 30, vmId: null })
      const syncHealth = logs.healthBuckets({ now: fixedNow })
      const asyncHealthRows = await logs._readRowsAsync(healthQuery.sql, healthQuery.params)
      assert.ok(
        asyncHealthRows.length > 0 && 'slot_idx' in asyncHealthRows[0],
        'PG18 must return pre-aggregated slot_idx rows',
      )
      const asyncHealth = logs._formatHealthBuckets(asyncHealthRows, {
        now: fixedNow,
        slots: 48,
        slotMs: healthQuery.slotMs,
        start: healthQuery.start,
        vmId: null,
      })
      assert.deepEqual([...asyncHealth.entries()].sort(), [...syncHealth.entries()].sort())

      // 5b. The heavy billing reads run with jit off on their own client; the pool keeps its default.
      {
        const defaultJit = (await pool.query('SHOW jit')).rows[0].jit
        const spy = spyPoolSql(pool)
        try {
          logs.invalidateBillingCache()
          await logs._computeBillingStatsAsync({ now: fixedNow })
        } finally {
          spy.restore()
        }
        const jitOff = spy.clients.filter((seen) => seen.includes('SET LOCAL jit = off'))
        assert.equal(jitOff.length, 2, 'main rollup + health each on a jit-off client')
        assert.ok(
          jitOff.some((seen) => seen.some((t) => /AS slot_idx/.test(t))),
          'health query runs with jit off',
        )
        for (const seen of jitOff) {
          assert.deepEqual(seen.slice(0, 2), ['BEGIN READ ONLY', 'SET LOCAL jit = off'])
          assert.equal(seen.at(-1), 'COMMIT')
        }
        assert.equal((await pool.query('SHOW jit')).rows[0].jit, defaultJit, 'SET LOCAL must not leak into the pool')
      }

      // 6. _coverageMetaCache avoids redundant schema_migrations / settings queries on repeated _computeBillingStatsAsync
      const origQuery = pool.query.bind(pool)
      let metaQueries = 0
      pool.query = (...args) => {
        const sql = typeof args[0] === 'string' ? args[0] : args[0]?.text || ''
        if (/FROM\s+schema_migrations|DB_CREATED_AT|db_created_at|pruned_through/i.test(sql)) {
          metaQueries += 1
        }
        return origQuery(...args)
      }
      try {
        logs.invalidateBillingCache()
        await logs._computeBillingStatsAsync({ now: fixedNow })
        const firstCount = metaQueries
        assert.ok(firstCount >= 1)
        await logs._computeBillingStatsAsync({ now: fixedNow })
        assert.equal(metaQueries, firstCount, 'second call within TTL must reuse _coverageMetaCache')
        // bypass: true must refresh cached metadata
        await logs._computeBillingStatsAsync({ now: fixedNow, bypass: true })
        assert.ok(metaQueries > firstCount, 'bypass: true must re-query coverage metadata')
        // Missing schema_migrations('001') must NOT extend fetchedAt of un-refetched origin/pruned rows
        const savedMig = (await pool.query("SELECT * FROM schema_migrations WHERE version = '001'")).rows[0]
        await pool.query("DELETE FROM schema_migrations WHERE version = '001'")
        try {
          logs.invalidateBillingCache()
          await logs._computeBillingStatsAsync({ now: fixedNow })
          const fetchedAt1 = logs._coverageMetaCache.fetchedAt
          await new Promise((r) => setTimeout(r, 20))
          await logs._computeBillingStatsAsync({ now: fixedNow })
          assert.equal(
            logs._coverageMetaCache.fetchedAt,
            fetchedAt1,
            'missing schema_migrations row must not extend TTL of cached origin/pruned rows',
          )
        } finally {
          if (savedMig) {
            await pool.query(
              'INSERT INTO schema_migrations (version, applied_at) VALUES ($1, $2) ON CONFLICT DO NOTHING',
              [savedMig.version, savedMig.applied_at],
            )
          }
        }
        logs.invalidateBillingCache()
        await logs._computeBillingStatsAsync({ now: fixedNow })
        assert.ok(metaQueries > firstCount, 'invalidateBillingCache must reset _coverageMetaCache')
      } finally {
        pool.query = origQuery
      }

      // 7. Tenant windowStatsAsync executes without COALESCE and with padded request_attempts bounds
      const capturedSql = []
      const origPoolQueryWin = pool.query.bind(pool)
      pool.query = (...args) => {
        capturedSql.push(typeof args[0] === 'string' ? args[0] : args[0]?.text || '')
        return origPoolQueryWin(...args)
      }
      let tenantWin
      try {
        tenantWin = await reqLog.windowStatsAsync({
          since: '2026-07-01T09:00:00.000Z',
          until: '2026-07-01T13:00:00.000Z',
          owner_user_id: 'u_p4_a',
          useCache: false,
        })
      } finally {
        pool.query = origPoolQueryWin
      }
      assert.equal(tenantWin.requests, 2)
      assert.ok(
        capturedSql.every((s) => !s.includes('COALESCE(api_key_id')),
        'windowStatsAsync must not use COALESCE(api_key_id) on PG18',
      )
      const attSql = capturedSql.find((s) => s.includes('FROM request_attempts')) || ''
      assert.match(
        attSql,
        /EXISTS\s*\([\s\S]*created_at\s*>=|IN\s*\([\s\S]*created_at\s*>=/i,
        'tenant request_attempts subquery must include padded created_at bounds',
      )

      // 7b. onDbTablesMutated with skipDashboard: true keeps dashboard.snapshotCache intact
      const rtSkip = getCacheRuntime()
      const sk = rtSkip.dashboard.snapshotCache.buildKey('stats', { keep: 1 })
      rtSkip.dashboard.snapshotCache.set(sk, { ok: true }, 30_000)
      rtSkip.onDbTablesMutated(['vm_pools'], { skipDashboard: true })
      assert.equal(rtSkip.dashboard.snapshotCache.get(sk).hit, true)

      // 8. UsageLogsView bypass:true writes refreshed result back into DashboardCache SWR
      const cacheRt = getCacheRuntime()
      await cacheRt.dashboard.invalidateAll()
      const fo1 = await view.filterOptionsAsync({ owner_user_id: 'u_p4_a' })
      assert.deepEqual(fo1.models, ['claude-sonnet-4-6'])
      logs.insertSummary({
        id: 'p4_l4',
        request_id: 'p4_r4',
        ts: '2026-07-01T12:05:00.000Z',
        model: 'claude-haiku-4-5',
        status: 200,
        duration_ms: 40,
        user_id: 'u_p4_a',
        api_key_id: keyA.id,
      })
      // Cached hit still sees old model list
      const foStale = await view.filterOptionsAsync({ owner_user_id: 'u_p4_a' })
      assert.deepEqual(foStale.models, ['claude-sonnet-4-6'])
      // bypass: true reloads AND writes fresh value back into SWR cache
      const foFresh = await view.filterOptionsAsync({ owner_user_id: 'u_p4_a', bypass: true })
      assert.ok(foFresh.models.includes('claude-haiku-4-5'))
      const foAfterBypass = await view.filterOptionsAsync({ owner_user_id: 'u_p4_a' })
      assert.ok(
        foAfterBypass.models.includes('claude-haiku-4-5'),
        'bypass: true must write fresh result back into SWR cache',
      )

      // 9. dashboard-aggregator: daily rollup distinct users parity across overlapping hours,
      //    outbox skipped on incremental tick when disabled, pruned when enabled,
      //    and allowIdleSkip respects dirty flag + markDashboardUsageDirty.
      _resetAggregatorIdleState({ dirty: true, lastReconciledMs: 0 })
      await runDashboardAggregation(pool, { fullBackfill: true })
      const dailyRow = (
        await pool.query(
          "SELECT total_requests, error_requests, active_users, total_cost FROM usage_dashboard_daily WHERE bucket_date = '2026-07-01'",
        )
      ).rows[0]
      assert.equal(Number(dailyRow.total_requests), 4)
      assert.equal(Number(dailyRow.error_requests), 2)
      assert.equal(
        Number(dailyRow.active_users),
        2,
        'daily active_users rolled up from hourly_users must deduplicate u_p4_a across 3 hours',
      )
      assert.ok(Math.abs(Number(dailyRow.total_cost) - 1.25) < 1e-6)

      // Idle fast-path skips when clean & within reconcile window
      const idleSkip = await runDashboardAggregation(pool, {
        allowIdleSkip: true,
        reconcileIntervalMs: 300_000,
      })
      assert.equal(idleSkip.skipped, true)
      assert.equal(idleSkip.reason, 'idle_clean')

      // Stale outbox rows are NOT pruned on incremental pass when outbox is disabled
      await pool.query(
        "INSERT INTO scheduler_outbox (event_type, created_at) VALUES ('p4_stale', NOW() - INTERVAL '48 hours')",
      )
      await pool.query(
        "INSERT INTO auth_cache_invalidation_outbox (key_hash, reason, created_at) VALUES ('p4_h', 'rot', NOW() - INTERVAL '48 hours')",
      )
      markDashboardUsageDirty()
      const incDisabled = await runDashboardAggregation(pool, {
        allowIdleSkip: true,
        reconcileIntervalMs: 300_000,
      })
      assert.equal(incDisabled.skipped, false, 'markDashboardUsageDirty must bypass idle skip')
      assert.equal(incDisabled.outboxPruned, 0, 'incremental pass must skip outbox DELETE when disabled')

      // Enabled outbox flag prunes both stale rows
      const incEnabled = await runDashboardAggregation(pool, {
        cacheRuntime: { scheduler: { enableOutbox: true }, apiKeys: { enableOutbox: true } },
      })
      assert.ok(incEnabled.outboxPruned >= 2)

      // Rollback inside runDashboardAggregation must re-arm Redis dirty key for peer instances
      const redisOps = []
      const fakePool = {
        async connect() {
          const real = await pool.connect()
          const origQ = real.query.bind(real)
          return {
            query(sql, params) {
              if (typeof sql === 'string' && sql.includes('WITH base AS MATERIALIZED')) {
                return Promise.reject(new Error('simulated_agg_failure'))
              }
              return origQ(sql, params)
            },
            release: () => real.release(),
          }
        },
      }
      await assert.rejects(
        () =>
          runDashboardAggregation(fakePool, {
            cacheRuntime: {
              client: {
                hasRedis: true,
                delRaw: async (k) => {
                  redisOps.push(['del', k])
                  return 1
                },
                setRaw: async (k, v) => {
                  redisOps.push(['set', k, v])
                  return true
                },
              },
            },
          }),
        /simulated_agg_failure/,
      )
      assert.ok(
        redisOps.some(([op, k]) => op === 'set' && k === 'dash:agg:dirty'),
        'rollback must restore Redis dash:agg:dirty for peer instances',
      )

      // 10. HTTP route-layer Phase 4 contracts: pools derived ETag + 304 + filter-options invalidation,
      //     deriveEtag non-collision & bounded length, leaderboard Top-100 slice, request-logs/stats 304,
      //     active-sessions native PG + 304, requireAuthAsync, and buildDashboard muted_error_classes semantics.
      assert.notEqual(
        deriveEtag('"abc"', 'f', ['', '', '', 'a|1', 'b']),
        deriveEtag('"abc"', 'f', ['', '', '', 'a', '1|b']),
      )
      const hugeTag = deriveEtag('"abc"', 'f', ['x'.repeat(4096)])
      assert.ok(hugeTag && hugeTag.length < 64, 'derived ETag must stay compact regardless of query size')

      const makeMockRes = () => ({
        status: null,
        body: null,
        headers: {},
        ended: false,
        setHeader(k, v) {
          this.headers[k] = v
        },
        writeHead(code, hdrs = {}) {
          this.status = code
          Object.assign(this.headers, hdrs)
        },
        end() {
          this.ended = true
        },
      })
      const mockJson = (res, status, body) => {
        res.status = status
        res.body = body
        res[PANEL_STATUS_SYM] = status
        return true
      }

      const poolsHandler = createSchedulerPoolsHandler({
        getDb: () => db,
        json: mockJson,
        readBody: async (req) => req._body,
      })
      const createRes = makeMockRes()
      await poolsHandler(
        { method: 'POST', headers: {}, _body: { name: 'Alpha Pool', plan_tags: ['pro'] } },
        createRes,
        '/api/panel/pools',
        new URL('http://x/api/panel/pools'),
      )
      assert.equal(createRes.status, 201)
      const poolId = createRes.body.data.pool.id

      // PATCH pool with vm_pools must invalidate both 'panel' and 'filter-options'
      const invBatches = []
      const origInvNss = cacheRt.dashboard.invalidateNamespaces.bind(cacheRt.dashboard)
      cacheRt.dashboard.invalidateNamespaces = async (nss) => {
        invBatches.push([...nss])
        return origInvNss(nss)
      }
      try {
        await poolsHandler(
          { method: 'PATCH', headers: {}, _body: { name: 'Alpha Pool v2' } },
          makeMockRes(),
          `/api/panel/pools/${poolId}`,
          new URL(`http://x/api/panel/pools/${poolId}`),
        )
      } finally {
        cacheRt.dashboard.invalidateNamespaces = origInvNss
      }
      assert.ok(
        invBatches.some((b) => b.includes('panel') && b.includes('filter-options')),
        `pool PATCH must invalidate both panel and filter-options, got ${JSON.stringify(invBatches)}`,
      )

      // Filtered /pools non-collision, bounded ETag, and 304 PANEL_STATUS_SYM
      const pRes1 = makeMockRes()
      const pRes2 = makeMockRes()
      const pResLong = makeMockRes()
      await poolsHandler(
        { method: 'GET', headers: {} },
        pRes1,
        '/api/panel/pools',
        new URL('http://x/api/panel/pools?plan_tag=a|1&enabled=b'),
      )
      await poolsHandler(
        { method: 'GET', headers: {} },
        pRes2,
        '/api/panel/pools',
        new URL('http://x/api/panel/pools?plan_tag=a&enabled=1|b'),
      )
      await poolsHandler(
        { method: 'GET', headers: {} },
        pResLong,
        '/api/panel/pools',
        new URL(`http://x/api/panel/pools?plan_tag=${'z'.repeat(2048)}`),
      )
      assert.notEqual(pRes1.headers.ETag, pRes2.headers.ETag, 'pipe chars in pool filter params must not collide ETag')
      assert.ok(pResLong.headers.ETag.length < 96, 'derived pool ETag must stay bounded')
      const pRes304 = makeMockRes()
      await poolsHandler(
        { method: 'GET', headers: { 'if-none-match': pRes1.headers.ETag } },
        pRes304,
        '/api/panel/pools',
        new URL('http://x/api/panel/pools?plan_tag=a|1&enabled=b'),
      )
      assert.equal(pRes304.status, 304)
      assert.equal(pRes304[PANEL_STATUS_SYM], 304)

      // /pools/:id reuses baseline SWR and responds 304
      const singleRes = makeMockRes()
      await poolsHandler(
        { method: 'GET', headers: {} },
        singleRes,
        `/api/panel/pools/${poolId}`,
        new URL(`http://x/api/panel/pools/${poolId}`),
      )
      assert.equal(singleRes.status, 200)
      assert.equal(singleRes.body.data.pool.id, poolId)
      const single304 = makeMockRes()
      await poolsHandler(
        { method: 'GET', headers: { 'if-none-match': singleRes.headers.ETag } },
        single304,
        `/api/panel/pools/${poolId}`,
        new URL(`http://x/api/panel/pools/${poolId}`),
      )
      assert.equal(single304.status, 304)
      assert.equal(single304[PANEL_STATUS_SYM], 304)

      // buildDashboard omits muted_error_classes when requestLog lacks it (preserving frontend ['auth'] default)
      // and returns a defensive copy when present.
      const tmpProj = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-p4-dash-'))
      try {
        fs.mkdirSync(path.join(tmpProj, 'vms'), { recursive: true })
        const stubQuota = {
          snapshot: () => ({ accounts: [], tiers: {} }),
          snapshotAsync: async () => ({ accounts: [], tiers: {} }),
        }
        const dashNoLog = await buildDashboard({
          cfg: { paths: { project: tmpProj }, limits: {} },
          accountQuota: stubQuota,
          requestLog: null,
        })
        assert.equal(
          Object.hasOwn(dashNoLog.data, 'muted_error_classes'),
          false,
          'buildDashboard must omit muted_error_classes when unavailable so frontend defaults to [auth]',
        )
        const dashWithLog = await buildDashboard({
          cfg: { paths: { project: tmpProj }, limits: {} },
          accountQuota: stubQuota,
          requestLog: prodReqLog,
        })
        assert.deepEqual(dashWithLog.data.muted_error_classes, prodReqLog.mutedErrorClasses)
        dashWithLog.data.muted_error_classes.push('mutated_probe')
        assert.ok(!prodReqLog.mutedErrorClasses.includes('mutated_probe'))

        // Real createPanelHandler: requireAuthAsync + leaderboard Top-100 slice + request-logs/stats 304 + active-sessions 304
        let asyncAuthCalls = 0
        let syncAuthCalls = 0
        const nowLogIso = new Date().toISOString()
        for (let i = 1; i <= 5; i += 1) {
          logs.insertSummary({
            id: `p4_lb_${i}`,
            request_id: `p4_lb_r_${i}`,
            ts: nowLogIso,
            model: `model-lb-${i}`,
            status: 200,
            duration_ms: 50,
            total_cost: i,
            actual_cost: i,
            outbound_session_id: `out-sess-${i}`,
            user_id: 'u_p4_a',
            api_key_id: keyA.id,
          })
        }
        const panelHandler = createPanelHandler({
          cfg: { paths: { project: tmpProj }, limits: { max_body_bytes: 65536 }, api_key: 'master' },
          routingConfig: {},
          json: mockJson,
          readBody: async (r) => r._body || {},
          requireAuth: () => {
            syncAuthCalls += 1
            throw new Error('sync requireAuth must not be called when requireAuthAsync is injected')
          },
          requireAuthAsync: async (req) => {
            asyncAuthCalls += 1
            await Promise.resolve()
            req.panelUser = 'admin'
            req.panelRole = 'admin'
            req.panelUserId = 'u_admin'
            return true
          },
          accountQuota: stubQuota,
          requestLog: prodReqLog,
          apiKeyStore: keys,
          panelUsers: { getByUsername: () => ({ id: 'u_admin', username: 'admin', role: 'admin' }) },
        })
        await cacheRt.dashboard.invalidateAll()
        const lb3 = makeMockRes()
        await panelHandler(
          { method: 'GET', url: '/api/panel/statistics/leaderboard?range=today&scope=model&limit=3', headers: {} },
          lb3,
          new URL('http://x/api/panel/statistics/leaderboard?range=today&scope=model&limit=3'),
        )
        assert.equal(lb3.status, 200)
        assert.equal(lb3.body.data.entries.length, 3)
        assert.equal(syncAuthCalls, 0)
        assert.ok(asyncAuthCalls >= 1)

        const lb50 = makeMockRes()
        await panelHandler(
          { method: 'GET', url: '/api/panel/statistics/leaderboard?range=today&scope=model&limit=50', headers: {} },
          lb50,
          new URL('http://x/api/panel/statistics/leaderboard?range=today&scope=model&limit=50'),
        )
        assert.equal(lb50.status, 200)
        assert.equal(lb50.body.data.entries.length, 5)
        assert.equal(
          lb50.headers['X-Snapshot-Cache'],
          'hit',
          'limit=50 must hit cached Top-100 SWR populated by limit=3',
        )
        assert.notEqual(lb3.headers.ETag, lb50.headers.ETag)

        const lb3NotMod = makeMockRes()
        await panelHandler(
          {
            method: 'GET',
            url: '/api/panel/statistics/leaderboard?range=today&scope=model&limit=3',
            headers: { 'if-none-match': lb3.headers.ETag },
          },
          lb3NotMod,
          new URL('http://x/api/panel/statistics/leaderboard?range=today&scope=model&limit=3'),
        )
        assert.equal(lb3NotMod.status, 304)

        // /request-logs/stats stable ETag -> 304 (even if snapshot inflight count changes)
        const st1 = makeMockRes()
        await panelHandler(
          { method: 'GET', url: '/api/panel/request-logs/stats?bucket=day', headers: {} },
          st1,
          new URL('http://x/api/panel/request-logs/stats?bucket=day'),
        )
        assert.equal(st1.status, 200)
        assert.ok(st1.headers.ETag)
        const st2 = makeMockRes()
        await panelHandler(
          {
            method: 'GET',
            url: '/api/panel/request-logs/stats?bucket=day',
            headers: { 'if-none-match': st1.headers.ETag },
          },
          st2,
          new URL('http://x/api/panel/request-logs/stats?bucket=day'),
        )
        assert.equal(st2.status, 304)

        const expired = makeMockRes()
        const url = `/api/panel/usage-logs?cursor_id=~page:${'0'.repeat(64)}:old&cursor_created_at=2025-01-01`
        await panelHandler({ method: 'GET', url, headers: {} }, expired, new URL(url, 'http://x'))
        assert.equal(expired.status, 400)
        assert.equal(expired.body.error.code, 'cursor_expired')

        // /usage-logs/active-sessions native async PG path + ETag -> 304
        const as1 = makeMockRes()
        await panelHandler(
          { method: 'GET', url: '/api/panel/usage-logs/active-sessions?minutes=5&limit=50', headers: {} },
          as1,
          new URL('http://x/api/panel/usage-logs/active-sessions?minutes=5&limit=50'),
        )
        assert.equal(as1.status, 200)
        assert.ok(as1.body.data.sessions.length >= 5)
        const as2 = makeMockRes()
        await panelHandler(
          {
            method: 'GET',
            url: '/api/panel/usage-logs/active-sessions?minutes=5&limit=50',
            headers: { 'if-none-match': as1.headers.ETag },
          },
          as2,
          new URL('http://x/api/panel/usage-logs/active-sessions?minutes=5&limit=50'),
        )
        assert.equal(as2.status, 304)
      } finally {
        fs.rmSync(tmpProj, { recursive: true, force: true })
      }
    } finally {
      await closeDatabaseAsync()
    }
  })
})

test('Phase 5 rollup: migration 027, chunked backfill, totalsAsync & billingStatsAsync parity, pruning, negative clamp, async cost backfill, F02 rollback safety, and PG18 JIT safety', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    await closeDatabaseAsync().catch(() => {})
    await openDatabaseAsync({ connectionString: schemaUrl, enableAggregator: false })
    try {
      const db = getDb()
      const pool = getPgPool()
      const logs = new UsageLogsRepo(db, { pgPool: pool })
      const reqLog = new RequestLogStore({ db, dataDir: os.tmpdir(), pgPool: pool })

      // 1. Verify migration 026 columns, table, lookup index, and idempotent re-run
      assert.deepEqual(await applyPgMigrations(pool), [])
      const colRows = (
        await pool.query(
          `SELECT table_name, column_name
           FROM information_schema.columns
           WHERE table_schema = current_schema()
             AND table_name IN ('usage_dashboard_hourly', 'usage_dashboard_daily')
             AND column_name IN ('input_cost', 'output_cost', 'cache_read_cost', 'cache_creation_cost')`,
        )
      ).rows
      assert.equal(colRows.length, 8, 'hourly & daily must both have all 4 cost breakdown columns')
      const idxRow = (
        await pool.query(
          `SELECT i.indisvalid
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_index i ON i.indexrelid = c.oid
           WHERE n.nspname = current_schema() AND c.relname = 'idx_usage_dash_hr_acct_lookup'`,
        )
      ).rows[0]
      assert.equal(idxRow?.indisvalid, true)

      const now = Date.UTC(2026, 6, 10, 14, 37, 20, 500)
      const insertRow = (id, partial) =>
        logs.insertSummary({
          id,
          request_id: `p5-req-${id}`,
          created_at: partial.created_at,
          status: partial.status ?? 200,
          error_code: partial.error_code ?? null,
          vm_id: partial.vm_id !== undefined ? partial.vm_id : 'vm-1',
          account_id: partial.account_id ?? 'acct-1',
          final_account_id: partial.final_account_id ?? partial.account_id ?? 'acct-1',
          usage_account_id: partial.usage_account_id ?? null,
          model: partial.model ?? 'claude-sonnet-4-6',
          upstream_model: partial.upstream_model ?? null,
          pricing_model: partial.pricing_model !== undefined ? partial.pricing_model : 'claude-sonnet-4-6',
          input_tokens: partial.input_tokens ?? 100,
          output_tokens: partial.output_tokens ?? 50,
          cache_read_tokens: partial.cache_read_tokens ?? 200,
          cache_creation_tokens: partial.cache_creation_tokens ?? 40,
          input_cost: partial.input_cost ?? 0.1,
          output_cost: partial.output_cost ?? 0.2,
          cache_read_cost: partial.cache_read_cost ?? 0.02,
          cache_creation_cost: partial.cache_creation_cost ?? 0.04,
          total_cost: partial.total_cost ?? 0.36,
          actual_cost: partial.actual_cost ?? partial.total_cost ?? 0.36,
          rate_multiplier: partial.rate_multiplier ?? 1,
          user_id: partial.user_id ?? 'u-1',
        })

      // Multi-day dataset with empty day gap (July 1 -> July 4 -> July 9 -> July 10),
      // arbitrary minute/ms boundaries, fable, unpriced (with/without tokens), negative cost row
      // mixed with a positive row in the SAME sealed UTC hour, 429 SLA-success, 500 SLA-error,
      // custom lifetime_account_id, and tail row after sealed hour (14:00Z).
      insertRow('d1_old', {
        created_at: '2026-07-01T08:15:00.000Z',
        total_cost: 1.5,
        input_cost: 0.5,
        output_cost: 0.6,
        cache_read_cost: 0.2,
        cache_creation_cost: 0.2,
        usage_account_id: 'life-shared',
      })
      insertRow('d1_prune_keep', {
        created_at: '2026-07-01T08:45:00.000Z',
        total_cost: 0.75,
        input_cost: 0.25,
        output_cost: 0.25,
        cache_read_cost: 0.15,
        cache_creation_cost: 0.1,
        usage_account_id: 'life-shared',
      })
      // 7d boundary for acct-1: 2026-07-04T11:23:45.500Z (split hour 11:00Z)
      insertRow('d4_before_7d', {
        created_at: '2026-07-04T11:23:45.499Z',
        total_cost: 2.0,
        input_cost: 1.0,
        output_cost: 1.0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d4_at_7d', {
        created_at: '2026-07-04T11:23:45.500Z',
        total_cost: 0.5,
        input_cost: 0.2,
        output_cost: 0.3,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      // Fable boundary for acct-1: 2026-07-06T03:05:10.250Z (split hour 03:00Z)
      insertRow('d6_fable_out', {
        created_at: '2026-07-06T03:05:10.249Z',
        upstream_model: 'claude-fable-5',
        total_cost: 4.0,
        input_cost: 2.0,
        output_cost: 2.0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d6_fable_in', {
        created_at: '2026-07-06T03:05:10.250Z',
        upstream_model: 'claude-fable-5',
        total_cost: 0.8,
        input_cost: 0.3,
        output_cost: 0.5,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d6_fable_full_hr', {
        created_at: '2026-07-06T05:12:00.000Z',
        upstream_model: 'claude-fable-5',
        total_cost: 0.9,
        input_cost: 0.4,
        output_cost: 0.5,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      // Same sealed UTC hour (2026-07-10T10:00Z): positive + negative cost row
      insertRow('d10_pos', {
        created_at: '2026-07-10T10:10:00.000Z',
        input_tokens: 12,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        input_cost: 0.05,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
        total_cost: 0.05,
      })
      insertRow('d10_neg', {
        created_at: '2026-07-10T10:20:00.000Z',
        input_tokens: 7,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        input_cost: -3.0,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
        total_cost: -3.0,
      })
      // Unpriced rows (with tokens > 0 vs 0 tokens) + 5h boundary at 2026-07-10T09:42:30.000Z
      insertRow('d10_before_5h', {
        created_at: '2026-07-10T09:42:29.999Z',
        total_cost: 0.4,
        input_cost: 0.2,
        output_cost: 0.2,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d10_at_5h_unp', {
        created_at: '2026-07-10T09:42:30.000Z',
        pricing_model: 'unpriced',
        input_tokens: 15,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        input_cost: 0,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
        total_cost: 0,
      })
      insertRow('d10_zero_unp', {
        created_at: '2026-07-10T11:05:00.000Z',
        pricing_model: 'unpriced',
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        input_cost: 0,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
        total_cost: 0,
      })
      // SLA success (429) vs SLA error (500) + acct-2 exact-match reset_7d_oi = null priority check
      insertRow('d10_429', {
        created_at: '2026-07-10T12:15:00.000Z',
        status: 429,
        error_code: 'rate_limit',
        total_cost: 0,
        input_cost: 0,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d10_500', {
        created_at: '2026-07-10T13:10:00.000Z',
        status: 500,
        error_code: 'upstream_500',
        total_cost: 0,
        input_cost: 0,
        output_cost: 0,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      insertRow('d10_acct2_fable', {
        created_at: '2026-07-10T11:30:00.000Z',
        account_id: 'acct-2',
        vm_id: 'vm-2',
        upstream_model: 'claude-fable-5',
        total_cost: 1.1,
        input_cost: 0.5,
        output_cost: 0.6,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      // Null vm_id row
      insertRow('d10_null_vm', {
        created_at: '2026-07-10T11:45:00.000Z',
        account_id: 'acct-null',
        vm_id: null,
        total_cost: 0.3,
        input_cost: 0.1,
        output_cost: 0.2,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })
      // Pre-watermark inside partial current hour (14:00Z..14:20Z)
      insertRow('d10_wm_hr', {
        created_at: '2026-07-10T14:15:00.000Z',
        total_cost: 0.6,
        input_cost: 0.3,
        output_cost: 0.3,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })

      const accountWindows = [
        {
          account_id: 'acct-1',
          vm_id: 'vm-1',
          reset_5h: new Date(Date.parse('2026-07-10T09:42:30.000Z') + 5 * 3600_000).toISOString(),
          reset_7d: new Date(Date.parse('2026-07-04T11:23:45.500Z') + 7 * 86400_000).toISOString(),
          reset_7d_oi: new Date(Date.parse('2026-07-06T03:05:10.250Z') + 7 * 86400_000).toISOString(),
        },
        // Exact match with reset_7d_oi = null must NOT inherit fallback reset_7d_oi from next entry
        {
          account_id: 'acct-2',
          vm_id: 'vm-2',
          reset_5h: new Date(now + 2 * 3600_000).toISOString(),
          reset_7d_oi: null,
        },
        { account_id: 'acct-2', vm_id: 'vm-other', reset_7d_oi: new Date(now + 2 * 86400_000).toISOString() },
      ]

      const assertClose = (actual, expected, label) => {
        assert.ok(
          Math.abs(Number(actual || 0) - Number(expected || 0)) < 1e-9,
          `${label}: expected ${expected}, got ${actual}`,
        )
      }
      const assertTotalsParity = (actual, expected, label) => {
        for (const k of [
          'requests',
          'errors',
          'input_tokens',
          'output_tokens',
          'cache_read_tokens',
          'cache_creation_tokens',
          'prompt_tokens',
        ]) {
          assert.equal(Number(actual[k] || 0), Number(expected[k] || 0), `${label}.${k}`)
        }
        for (const k of [
          'input_cost',
          'output_cost',
          'cache_read_cost',
          'cache_creation_cost',
          'total_cost',
          'cache_hit_rate',
        ]) {
          assertClose(actual[k], expected[k], `${label}.${k}`)
        }
      }
      const assertBillingParity = (actual, expected, label) => {
        for (const k of [
          'requests',
          'success',
          'errors',
          'input_tokens',
          'output_tokens',
          'cache_read_tokens',
          'cache_creation_tokens',
          'prompt_tokens',
        ]) {
          assert.equal(actual.total[k], expected.total[k], `${label}.total.${k}`)
          assert.equal(actual.today[k], expected.today[k], `${label}.today.${k}`)
          assert.equal(actual.window_5h[k], expected.window_5h[k], `${label}.w5.${k}`)
          assert.equal(actual.window_7d[k], expected.window_7d[k], `${label}.w7.${k}`)
        }
        for (const k of ['input_cost', 'output_cost', 'cache_read_cost', 'cache_creation_cost', 'total_cost']) {
          assertClose(actual.total[k], expected.total[k], `${label}.total.${k}`)
          assertClose(actual.today[k], expected.today[k], `${label}.today.${k}`)
          assertClose(actual.window_5h[k], expected.window_5h[k], `${label}.w5.${k}`)
          assertClose(actual.window_7d[k], expected.window_7d[k], `${label}.w7.${k}`)
        }
        assert.equal(actual.accounts.length, expected.accounts.length, `${label}.accounts.length`)
        for (const expAcc of expected.accounts) {
          const gotAcc = actual.accounts.find((a) => a.account_id === expAcc.account_id && a.vm_id === expAcc.vm_id)
          assert.ok(gotAcc, `${label}: missing account ${expAcc.account_id}/${expAcc.vm_id}`)
          assert.equal(gotAcc.requests, expAcc.requests, `${label}.${expAcc.account_id}.requests`)
          assert.equal(gotAcc.success, expAcc.success, `${label}.${expAcc.account_id}.success`)
          assert.equal(gotAcc.errors, expAcc.errors, `${label}.${expAcc.account_id}.errors`)
          assert.equal(gotAcc.unpriced, expAcc.unpriced, `${label}.${expAcc.account_id}.unpriced`)
          assertClose(gotAcc.total_cost, expAcc.total_cost, `${label}.${expAcc.account_id}.total_cost`)
          assert.equal(gotAcc.window_5h.requests, expAcc.window_5h.requests, `${label}.${expAcc.account_id}.w5.req`)
          assert.equal(gotAcc.window_5h.unpriced, expAcc.window_5h.unpriced, `${label}.${expAcc.account_id}.w5.unp`)
          assertClose(gotAcc.window_5h.total_cost, expAcc.window_5h.total_cost, `${label}.${expAcc.account_id}.w5.cost`)
          assert.equal(gotAcc.window_7d.requests, expAcc.window_7d.requests, `${label}.${expAcc.account_id}.w7.req`)
          assertClose(gotAcc.window_7d.total_cost, expAcc.window_7d.total_cost, `${label}.${expAcc.account_id}.w7.cost`)
          assert.deepEqual(gotAcc.window_fable, expAcc.window_fable, `${label}.${expAcc.account_id}.window_fable`)
        }
        const sortLife = (arr) => [...arr].sort((a, b) => a.account_id.localeCompare(b.account_id))
        const gotLife = sortLife(actual.lifetime_accounts)
        const expLife = sortLife(expected.lifetime_accounts)
        assert.equal(gotLife.length, expLife.length, `${label}.lifetime.length`)
        for (let i = 0; i < expLife.length; i += 1) {
          assert.equal(gotLife[i].account_id, expLife[i].account_id)
          assert.equal(gotLife[i].total_tokens, expLife[i].total_tokens)
          assertClose(gotLife[i].total_cost, expLife[i].total_cost, `${label}.lifetime.${expLife[i].account_id}`)
        }
      }

      // 2. Simulate pre-026 v1 state: watermark populated, schema version absent (< 2), empty hourly_accounts
      await pool.query(
        "UPDATE usage_dashboard_aggregation_watermark SET last_aggregated_at = '2026-07-10T14:15:00.000Z', last_aggregated_id = 'd10_wm_hr' WHERE id = 1",
      )
      await pool.query('DELETE FROM settings WHERE key IN ($1, $2)', [
        DASHBOARD_ROLLUP_SCHEMA_VERSION_KEY,
        DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY,
      ])
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'pre-backfill totals')
      assertBillingParity(
        await logs.billingStatsAsync({ now, accountWindows }),
        logs.billingStats({ now, accountWindows }),
        'pre-backfill aligned billing',
      )

      // 3. Multi-tick chunked app-layer backfill (1 UTC day per tick across July 1, 4, 6, 10)
      const invalidated = []
      const fakeCacheRt = {
        dashboard: {
          async invalidateNamespaces(ns) {
            invalidated.push([...ns])
          },
        },
      }
      _resetAggregatorIdleState({ dirty: false, lastReconciledMs: Date.now() })
      const t1 = await runDashboardAggregation(pool, {
        allowIdleSkip: true,
        reconcileIntervalMs: 300_000,
        backfillDaysPerTick: 1,
        cacheRuntime: fakeCacheRt,
      })
      assert.equal(t1.skipped, false, 'allowIdleSkip must NOT skip while v2 backfill is incomplete')
      assert.equal(t1.backfillComplete, false)
      assert.equal(t1.backfillChunks, 1)
      assert.deepEqual(invalidated[0], ['stats', 'stats-filtered', 'overview', 'panel-totals', 'logs-summary'])
      const cursor1 = (
        await pool.query('SELECT value FROM settings WHERE key = $1', [DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY])
      ).rows[0]?.value
      assert.equal(JSON.parse(cursor1), '2026-07-02T00:00:00.000Z')
      // Mid-backfill reads MUST still fall back to raw SQL and stay 100% accurate
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'mid-backfill totals')
      assertBillingParity(
        await logs.billingStatsAsync({ now, accountWindows }),
        logs.billingStats({ now, accountWindows }),
        'mid-backfill aligned billing',
      )

      // Drain remaining days (July 4, 6, 10) skipping empty July 2, 3, 5, 7, 8, 9
      let ticks = 1
      let lastRes = t1
      while (!lastRes.backfillComplete && ticks < 6) {
        lastRes = await runDashboardAggregation(pool, {
          allowIdleSkip: true,
          reconcileIntervalMs: 300_000,
          backfillDaysPerTick: 1,
          cacheRuntime: fakeCacheRt,
        })
        ticks += 1
      }
      assert.equal(lastRes.backfillComplete, true)
      assert.equal(lastRes.schemaVersion, DASHBOARD_ROLLUP_SCHEMA_VERSION)
      assert.equal(ticks, 4, 'empty UTC days must be skipped via index seek (4 active days = 4 ticks)')
      const cursorDone = (
        await pool.query('SELECT value FROM settings WHERE key = $1', [DASHBOARD_ROLLUP_BACKFILL_CURSOR_KEY])
      ).rows
      assert.equal(cursorDone.length, 0, 'backfill cursor must be removed once version=2')
      const idleAfter = await runDashboardAggregation(pool, {
        allowIdleSkip: true,
        reconcileIntervalMs: 300_000,
        cacheRuntime: fakeCacheRt,
      })
      assert.equal(idleAfter.skipped, true)
      assert.equal(idleAfter.reason, 'idle_clean')

      // Insert a post-watermark tail row in 14:00Z after aggregation
      insertRow('d10_tail', {
        created_at: '2026-07-10T14:30:00.000Z',
        total_cost: 0.45,
        input_cost: 0.2,
        output_cost: 0.25,
        cache_read_cost: 0,
        cache_creation_cost: 0,
      })

      // 4. Verify rollup SQL paths are used AND match sync totals()/billingStats() identically
      const spy = spyPoolSql(pool)
      const seenSql = spy.sql
      let rollupTotals
      let rollupRolling
      let rollupAligned
      try {
        rollupTotals = await reqLog.totalsAsync({ useCache: false })
        rollupRolling = await logs.billingStatsAsync({ now })
        rollupAligned = await logs.billingStatsAsync({ now, accountWindows })
      } finally {
        spy.restore()
      }
      assert.ok(
        seenSql.some((s) => /FROM usage_dashboard_daily/i.test(s)),
        'totalsAsync must read usage_dashboard_daily',
      )
      assert.ok(
        seenSql.some((s) => /FROM usage_dashboard_hourly_accounts/i.test(s)),
        'billingStatsAsync must read usage_dashboard_hourly_accounts',
      )
      for (const sql of seenSql) {
        for (const m of sql.matchAll(/\bFROM\s+usage_logs\b(?:\s+u)?\s*(WHERE\b)?/gi)) {
          assert.ok(m[1], `unbounded usage_logs scan found after v2 backfill:\n${sql}`)
        }
      }
      assertTotalsParity(rollupTotals, reqLog.totals(), 'post-backfill totals')
      assertBillingParity(rollupRolling, logs.billingStats({ now }), 'post-backfill rolling billing')
      assertBillingParity(rollupAligned, logs.billingStats({ now, accountWindows }), 'post-backfill aligned billing')
      assert.equal(
        rollupAligned.accounts.find((a) => a.account_id === 'acct-2' && a.vm_id === 'vm-2')?.window_fable,
        null,
        'exact-match reset_7d_oi=null must not inherit fallback on rollup path',
      )
      // Negative cost row inside sealed hour 10:00Z must stay unclamped in total and clamped to 0 in aligned 5h
      const acct1Aligned = rollupAligned.accounts.find((a) => a.account_id === 'acct-1')
      assertClose(
        acct1Aligned.window_5h.total_cost,
        0.05 + 0.6 + 0.45,
        'clamped positive w5 cost in mixed negative hour',
      )

      // 5. Retention pruning mid-hour (2026-07-01T08:30Z): preserve pre-prune sealed hourly_accounts
      //    in accounts[]/total AND keep zero double-counting with account_lifetime_usage_archive.
      const pruned = logs._pruneUsage('2026-07-01T08:30:00.000Z')
      assert.equal(pruned, 1)
      logs.invalidateBillingCache()
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'post-prune totals')
      const postPruneAligned = await logs.billingStatsAsync({ now, accountWindows })
      const rawPostPruneAligned = logs.billingStats({ now, accountWindows })
      // Pre-prune sealed 08:00Z bucket ($1.50 d1_old + $0.75 d1_prune_keep) remains visible in total/accounts.
      assertClose(
        postPruneAligned.total.total_cost,
        rollupAligned.total.total_cost,
        'post-prune aligned total must preserve pre-prune hourly_accounts history',
      )
      assertClose(
        postPruneAligned.accounts.find((a) => a.account_id === 'acct-1')?.total_cost,
        rollupAligned.accounts.find((a) => a.account_id === 'acct-1')?.total_cost,
        'post-prune acct-1 total_cost must preserve pre-prune hourly_accounts history',
      )
      // Active windows and lifetime_accounts must match raw usage_logs + archive with zero double-counting.
      assertClose(postPruneAligned.today.total_cost, rawPostPruneAligned.today.total_cost, 'post-prune today')
      assertClose(postPruneAligned.window_5h.total_cost, rawPostPruneAligned.window_5h.total_cost, 'post-prune w5')
      assertClose(postPruneAligned.window_7d.total_cost, rawPostPruneAligned.window_7d.total_cost, 'post-prune w7')
      const sortLife = (arr) => [...arr].sort((a, b) => a.account_id.localeCompare(b.account_id))
      const gotPostLife = sortLife(postPruneAligned.lifetime_accounts)
      const expPostLife = sortLife(rawPostPruneAligned.lifetime_accounts)
      assert.equal(gotPostLife.length, expPostLife.length, 'post-prune lifetime length')
      for (let i = 0; i < expPostLife.length; i += 1) {
        assert.equal(gotPostLife[i].account_id, expPostLife[i].account_id)
        assert.equal(gotPostLife[i].total_tokens, expPostLife[i].total_tokens)
        assertClose(
          gotPostLife[i].total_cost,
          expPostLife[i].total_cost,
          `post-prune lifetime (no double-count with archive).${expPostLife[i].account_id}`,
        )
      }
      // Full backfill after pruning must keep pre-pruned 2026-07-01T08:00Z hourly_accounts bucket intact.
      await runDashboardAggregation(pool, { fullBackfill: true })
      const keptPrunedBucket = (
        await pool.query(
          "SELECT total_cost FROM usage_dashboard_hourly_accounts WHERE bucket_start = '2026-07-01T08:00:00.000Z'::timestamptz AND account_id = 'acct-1'",
        )
      ).rows
      assert.equal(keptPrunedBucket.length, 1, 'full backfill must preserve pre-pruned hourly_accounts bucket')
      assertClose(keptPrunedBucket[0].total_cost, 2.25, 'pre-pruned 08:00Z bucket must retain full 1.50 + 0.75')

      // 6. Reprice + resetWatermarkBefore reflects immediately before next agg tick, and ghost delete clears hourly_accounts
      await pool.query("UPDATE usage_logs SET input_cost = 5.0, total_cost = 5.5 WHERE id = 'd10_null_vm'")
      await resetWatermarkBefore(pool, '2026-07-10T11:45:00.000Z')
      logs.invalidateBillingCache()
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'post-rewind totals')
      const postRewindAligned = await logs.billingStatsAsync({ now, accountWindows })
      const rawPostRewindAligned = logs.billingStats({ now, accountWindows })
      assert.equal(
        postRewindAligned.total.requests,
        rawPostRewindAligned.total.requests + 1,
        'post-rewind total.requests keeps pruned d1_old',
      )
      assertClose(
        postRewindAligned.total.total_cost,
        rawPostRewindAligned.total.total_cost + 1.5,
        'post-rewind total.total_cost reflects repriced d10_null_vm + preserved d1_old',
      )
      assertClose(
        postRewindAligned.accounts.find((a) => a.account_id === 'acct-null')?.total_cost,
        5.5,
        'post-rewind acct-null reflects repriced 5.5 immediately',
      )
      assertClose(postRewindAligned.today.total_cost, rawPostRewindAligned.today.total_cost, 'post-rewind today')
      assertClose(postRewindAligned.window_5h.total_cost, rawPostRewindAligned.window_5h.total_cost, 'post-rewind w5')
      assertClose(postRewindAligned.window_7d.total_cost, rawPostRewindAligned.window_7d.total_cost, 'post-rewind w7')
      const gotRewindLife = sortLife(postRewindAligned.lifetime_accounts)
      const expRewindLife = sortLife(rawPostRewindAligned.lifetime_accounts)
      assert.equal(gotRewindLife.length, expRewindLife.length, 'post-rewind lifetime length')
      for (let i = 0; i < expRewindLife.length; i += 1) {
        assert.equal(gotRewindLife[i].account_id, expRewindLife[i].account_id)
        assert.equal(gotRewindLife[i].total_tokens, expRewindLife[i].total_tokens)
        assertClose(
          gotRewindLife[i].total_cost,
          expRewindLife[i].total_cost,
          `post-rewind lifetime.${expRewindLife[i].account_id}`,
        )
      }
      await pool.query("DELETE FROM usage_logs WHERE id = 'd10_null_vm'")
      await runDashboardAggregation(pool, { fullBackfill: false })
      const ghostRows = (
        await pool.query("SELECT 1 FROM usage_dashboard_hourly_accounts WHERE account_id = 'acct-null'")
      ).rows
      assert.equal(ghostRows.length, 0, 're-aggregation must remove ghost account tuples after delete')

      // 7. Detached singleflight backfillMissingCostsAsync on PG GET (0 Atomics.wait / sync prepare)
      logs.insertSummary({
        id: 'd10_null_price',
        request_id: 'p5-req-null-price',
        created_at: '2026-07-10T12:20:00.000Z',
        status: 200,
        vm_id: 'vm-1',
        account_id: 'acct-1',
        model: 'claude-sonnet-4-6',
        pricing_model: null,
        input_tokens: 1000,
        output_tokens: 500,
        input_cost: null,
        output_cost: null,
        total_cost: null,
        actual_cost: null,
        rate_multiplier: 1.5,
      })
      logs._billingBackfillAt = 0
      const origPrepare = db.prepare.bind(db)
      const origSyncBackfill = logs.backfillMissingCosts.bind(logs)
      const origAsyncBackfill = logs.backfillMissingCostsAsync.bind(logs)
      let detachedStarts = 0
      let detachedPromise = null
      db.prepare = () => {
        throw new Error('sync db.prepare must not be invoked during PG billingStatsAsync GET')
      }
      logs.backfillMissingCosts = () => {
        throw new Error('sync backfillMissingCosts must not be invoked during PG billingStatsAsync GET')
      }
      logs.backfillMissingCostsAsync = (opts) => {
        detachedStarts += 1
        detachedPromise = origAsyncBackfill(opts)
        return detachedPromise
      }
      try {
        await logs.billingStatsAsync({ now, accountWindows })
        assert.equal(detachedStarts, 1, 'billingStatsAsync must launch detached backfillMissingCostsAsync')
        assert.equal(await detachedPromise, 1)
        assert.equal(logs._billingBackfillInflight, null)
        // Concurrent calls must coalesce to the exact same singleflight promise
        const sf1 = origAsyncBackfill()
        const sf2 = origAsyncBackfill()
        assert.equal(sf1, sf2, 'concurrent backfillMissingCostsAsync calls must coalesce via singleflight')
        assert.equal(await sf1, 0)
      } finally {
        db.prepare = origPrepare
        logs.backfillMissingCosts = origSyncBackfill
        logs.backfillMissingCostsAsync = origAsyncBackfill
      }
      const backfilledRow = (
        await pool.query("SELECT pricing_model, total_cost, actual_cost FROM usage_logs WHERE id = 'd10_null_price'")
      ).rows[0]
      assert.ok(backfilledRow.pricing_model, 'detached backfill must populate pricing_model')
      assert.ok(Number(backfilledRow.total_cost) > 0, 'detached backfill must compute total_cost')
      assertClose(
        backfilledRow.actual_cost,
        Number(backfilledRow.total_cost) * 1.5,
        'detached backfill must apply rate_multiplier to actual_cost',
      )
      await runDashboardAggregation(pool, { fullBackfill: false })
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'post-async-backfill totals')

      // 8. PG18 EXPLAIN (ANALYZE) JIT safety check on rollup billing query with 120 aligned windows (minute boundaries)
      const windows120 = Array.from({ length: 120 }, (_, i) => ({
        account_id: `acct-${i}`,
        vm_id: `vm-${i}`,
        reset_5h: new Date(now + ((i % 4) + 1) * 3600_000 + (i % 5) * 60_000).toISOString(),
        reset_7d: new Date(now + ((i % 6) + 1) * 86400_000 + (i % 3) * 60_000).toISOString(),
        reset_7d_oi: i % 3 === 0 ? new Date(now + 2 * 86400_000 + 17 * 60_000).toISOString() : null,
      }))
      const aggQ = logs._billingRollupFromAccountAggQuery({
        accountWindows: windows120,
        todayStart: '2026-07-09T16:00:00.000Z',
        fiveHStart: new Date(now - 5 * 3600_000).toISOString(),
        sevenDStart: new Date(now - 7 * 86400_000).toISOString(),
        now,
        sealedHourMs: Date.UTC(2026, 6, 10, 14, 0, 0),
        prunedThroughMs: null,
      })
      assert.match(aggQ.sql, /\bwin_exact\b[\s\S]*\bAS MATERIALIZED\b/)
      assert.match(aggQ.sql, /\bscoped AS MATERIALIZED\b/)
      assert.match(aggQ.sql, /\bsplit_hours\b[\s\S]*\bAS MATERIALIZED\b/)
      const expClient = await pool.connect()
      try {
        await expClient.query('BEGIN')
        await expClient.query('SET LOCAL jit = on')
        const t0 = performance.now()
        const exp = await expClient.query(`EXPLAIN (ANALYZE) ${aggQ.sql}`, aggQ.params)
        const elapsedMs = performance.now() - t0
        await expClient.query('COMMIT')
        const plan = exp.rows.map((r) => r['QUERY PLAN']).join('\n')
        assert.ok(elapsedMs < 3000, `rollup billing query with 120 windows took ${elapsedMs.toFixed(1)}ms`)
        assert.doesNotMatch(plan, /Optimization [1-9]\d{3,}\./, `unexpected JIT optimization:\n${plan}`)
      } finally {
        expClient.release()
      }
      // 9. F02 blue-green rollback+re-upgrade safety: simulating an older v1 binary advancing the
      //    shared watermark past `dashboard_rollup_v2_watermark` MUST immediately flip `ready=false`
      //    (forcing safe raw fallback) and trigger automatic catch-up on the next v2 tick.
      const futureIso = '2026-07-10T16:30:00.000Z'
      await pool.query(
        "UPDATE usage_dashboard_aggregation_watermark SET last_aggregated_at = $1, last_aggregated_id = 'v1_rollback_row' WHERE id = 1",
        [futureIso],
      )
      const driftedState = await readDashboardRollupStateAsync(pool)
      assert.equal(
        driftedState.ready,
        false,
        'v2 rollup reads MUST fail closed when shared watermark exceeds v2_watermark',
      )
      // Insert a real row at futureIso and run v2 aggregator -> must re-aggregate & catch up v2_watermark
      await pool.query(
        `INSERT INTO usage_logs (id, created_at, user_id, model, status, input_tokens, output_tokens, total_cost, actual_cost, final_account_id, vm_id)
         VALUES ('d10_after_v1_rollback', $1, 'u_p5_a', 'claude-sonnet-4-6', 200, 100, 50, 0.5, 0.5, 'acct-a', 'vm-a')`,
        [futureIso],
      )
      _resetAggregatorIdleState({ dirty: false, lastReconciledMs: Date.now() })
      const catchupRes = await runDashboardAggregation(pool, { allowIdleSkip: true, reconcileIntervalMs: 300_000 })
      assert.equal(catchupRes.skipped, false, 'drifted v2_watermark MUST NOT be skipped by allowIdleSkip')
      const recoveredState = await readDashboardRollupStateAsync(pool)
      assert.equal(recoveredState.ready, true, 'v2 rollup reads resume once v2_watermark catches up')
      assert.equal(recoveredState.v2WatermarkIso, futureIso)
      assertTotalsParity(await reqLog.totalsAsync({ useCache: false }), reqLog.totals(), 'post-rollback-catchup totals')
    } finally {
      await closeDatabaseAsync()
    }
  })
})

test('non-primary PG repositories isolate async reads and writes across two live PostgreSQL schemas without leaking into primary getPgPool()', {
  skip: !PG_URL && 'VM2API_TEST_PG_URL not set',
}, async () => {
  const primary = await openTestDatabase({ prefix: 'vm2api_iso_primary', global: true })
  const secondary = await openTestDatabase({ prefix: 'vm2api_iso_secondary', global: false })
  try {
    const nowMs = Date.now()
    const nowIso = new Date(nowMs).toISOString()
    const futureIso = new Date(nowMs + 3_600_000).toISOString()

    // Seed primary schema A with distinct baseline records.
    new AccountsRepo(primary.db).insert({ account_id: 'acct-only-a', email: 'a@example.com', status: 'active' })
    const dsgA = new DailySessionGateRepo(primary.db)
    await dsgA.recordCreationAsync({
      platform: 'anthropic',
      accountKey: 'acct-a',
      dayKey: '2026-12-09',
      sessionId: 'sess-a',
      vmId: 'vm-a',
      createdAt: nowMs,
    })
    const jevA = new JevUsageRepo(primary.db, { batchSize: 1 })
    jevA.record({
      id: 'jev-a-1',
      created_at: nowIso,
      request_id: 'req-a-1',
      provider: 'hajimi',
      model: 'jev-m',
      key_fingerprint: 'fp-key-a',
      http_status: 200,
      outcome: 'success',
      duration_ms: 10,
      input_tokens: 5,
      output_tokens: 5,
      estimated_cost_nano_usd: 100,
      input_nano_usd_per_token: 10,
      output_nano_usd_per_token: 10,
      pricing_basis: 'exact',
    })
    await jevA.close()
    new RefusalDeviceBlocksRepo(primary.db).blockSession(
      { sessionId: 'ban-sess-a' },
      { reason: 'upstream_400', now: nowMs },
    )
    new RefusalGuardsRepo(primary.db).remember({
      fingerprint: 'fp-guard-a',
      model: 'claude-sonnet-4-6',
      expiresAt: futureIso,
    })
    new RefusalSessionBlocksRepo(primary.db).block({ sessionId: 'perm-sess-a' })

    // 1. Bare secondary PgSyncDb (no explicit pgPool and no db.pgPool): must NOT touch primary getPgPool().
    new AccountsRepo(secondary.db).insert({ account_id: 'acct-only-b', email: 'b@example.com', status: 'active' })
    const rtB = new AccountRuntimeRepo(secondary.db)
    const snapsB1 = await rtB.listAllSnapshotsAsync()
    assert.deepEqual([...snapsB1.keys()], ['acct-only-b'])

    const dsgB1 = new DailySessionGateRepo(secondary.db)
    assert.equal(dsgB1.isPgAsyncMode, false, 'unattached secondary PgSyncDb must not bind primary getPgPool()')
    assert.equal(dsgB1.hasPersistentStore, true, 'unattached secondary PgSyncDb must retain sync PgSyncDb store')
    await dsgB1.recordCreationAsync({
      platform: 'anthropic',
      accountKey: 'acct-b',
      dayKey: '2026-12-09',
      sessionId: 'sess-b1',
      vmId: 'vm-b',
      createdAt: nowMs,
    })
    assert.deepEqual(
      (await dsgB1.listSinceAsync('anthropic', 0)).map((r) => r.session_id),
      ['sess-b1'],
    )
    assert.equal(await dsgA.hasCommittedSessionAsync('anthropic', 'acct-b', 'sess-b1'), false)

    const jevB1 = new JevUsageRepo(secondary.db, { batchSize: 1 })
    jevB1.record({
      id: 'jev-b-1',
      created_at: nowIso,
      request_id: 'req-b-1',
      provider: 'hajimi',
      model: 'jev-m',
      key_fingerprint: 'fp-key-b1',
      http_status: 200,
      outcome: 'success',
      duration_ms: 12,
      input_tokens: 8,
      output_tokens: 4,
      estimated_cost_nano_usd: 120,
      input_nano_usd_per_token: 10,
      output_nano_usd_per_token: 10,
      pricing_basis: 'exact',
    })
    await jevB1.close()
    assert.equal(
      Number(
        (await primary.pgPool.query("SELECT COUNT(*)::int AS c FROM jev_usage_events WHERE id = 'jev-b-1'")).rows[0].c,
      ),
      0,
    )

    const devBlocksB1 = new RefusalDeviceBlocksRepo(secondary.db)
    devBlocksB1.blockSession({ sessionId: 'ban-sess-b' }, { reason: 'upstream_400', now: nowMs })
    assert.equal(await devBlocksB1.countAsync(nowIso), 1)
    assert.deepEqual(
      (await devBlocksB1.listAsync(10, nowIso)).map((r) => r.identity_value),
      ['ban-sess-b'],
    )

    const guardsB1 = new RefusalGuardsRepo(secondary.db)
    guardsB1.remember({ fingerprint: 'fp-guard-b', model: 'claude-sonnet-4-6', expiresAt: futureIso })
    assert.equal(await guardsB1.countAsync(nowIso), 1)
    assert.deepEqual(
      (await guardsB1.listAsync(10, nowIso)).map((r) => r.fingerprint),
      ['fp-guard-b'],
    )

    const sessBlocksB1 = new RefusalSessionBlocksRepo(secondary.db)
    sessBlocksB1.block({ sessionId: 'perm-sess-b' })
    assert.equal(await sessBlocksB1.countAsync(), 1)
    assert.deepEqual(
      (await sessBlocksB1.listAsync(10)).map((r) => r.session_id),
      ['perm-sess-b'],
    )

    // 2. Attaching `secondary.db.pgPool = secondary.pgPool` routes async methods to schema B's pool (never schema A).
    secondary.db.pgPool = secondary.pgPool
    const dsgB2 = new DailySessionGateRepo(secondary.db)
    assert.equal(dsgB2.isPgAsyncMode, true)
    await dsgB2.recordCreationAsync({
      platform: 'anthropic',
      accountKey: 'acct-b',
      dayKey: '2026-12-09',
      sessionId: 'sess-b2',
      vmId: 'vm-b',
      createdAt: nowMs + 1,
    })
    assert.deepEqual((await dsgB2.listSinceAsync('anthropic', 0)).map((r) => r.session_id).sort(), [
      'sess-b1',
      'sess-b2',
    ])
    assert.deepEqual(
      (await dsgA.listSinceAsync('anthropic', 0)).map((r) => r.session_id),
      ['sess-a'],
    )
    assert.deepEqual([...(await rtB.listAllSnapshotsAsync()).keys()], ['acct-only-b'])
    const jevB2 = new JevUsageRepo(secondary.db)
    const keysB2 = await jevB2.configuredKeysAsync([{ key_fingerprint: 'fp-key-b1', label: 'B1' }])
    assert.equal(Number(keysB2[0].requests), 1)
    await jevB2.close()

    const devBlocksB2 = new RefusalDeviceBlocksRepo(secondary.db)
    const guardsB2 = new RefusalGuardsRepo(secondary.db)
    const sessBlocksB2 = new RefusalSessionBlocksRepo(secondary.db)
    assert.equal((await devBlocksB2.listAsync(10, nowIso))[0].identity_value, 'ban-sess-b')
    assert.equal((await guardsB2.listAsync(10, nowIso))[0].fingerprint, 'fp-guard-b')
    assert.equal((await sessBlocksB2.listAsync(10))[0].session_id, 'perm-sess-b')
  } finally {
    await secondary.close()
    await primary.close()
  }
})

test('PgSyncDb exec: a statement failing mid-script rolls back and does not pin the connection in 25P02', {
  skip: !PG_URL,
}, async () => {
  const store = await openTestDatabase({ prefix: 'vm2api_t_syncexec' })
  try {
    const { db } = store
    db.exec('CREATE TABLE sync_exec_probe (id INTEGER PRIMARY KEY)')
    assert.throws(
      () =>
        db.exec(
          'BEGIN; INSERT INTO sync_exec_probe (id) VALUES (1); INSERT INTO sync_exec_probe (id) VALUES (1); COMMIT;',
        ),
      (err) => err?.code === '23505',
    )
    assert.equal(db.isTransaction, false)
    // Before the fix the worker kept the aborted client pinned, so every later call failed with 25P02.
    assert.equal(Number(db.prepare('SELECT COUNT(*) AS n FROM sync_exec_probe').get().n), 0)
    db.exec('INSERT INTO sync_exec_probe (id) VALUES (2)')
    assert.equal(Number(db.prepare('SELECT COUNT(*) AS n FROM sync_exec_probe').get().n), 1)
  } finally {
    await store.close()
  }
})

test('billing split_hours replaces only boundary (account, bucket) tuples and stays identical to the raw scan', {
  skip: !PG_URL,
}, async () => {
  await withTestSchema(PG_URL, async (schemaUrl) => {
    await closeDatabaseAsync().catch(() => {})
    await openDatabaseAsync({ connectionString: schemaUrl, enableAggregator: false })
    try {
      const pool = getPgPool()
      const logs = new UsageLogsRepo(getDb(), { pgPool: pool })
      const now = Date.parse('2026-12-17T15:20:00.000Z')
      const iso = (ms) => new Date(ms).toISOString()
      // Same fixture as Rust `pg_split_hours_rewrite_matches_raw_scan`: 6 slots over 5 days with
      // fable rows, errors, vm-less rows, a negative adjustment, and neighbours of split tuples
      // that differ from them by only one key (lifetime / account / fable).
      await pool.query(
        `INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
           usage_account_id, model, pricing_model, input_tokens, output_tokens, cache_read_tokens,
           cache_creation_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost)
         SELECT 'r'||g, 'q'||g,
           to_char(to_timestamp(($1::bigint - g * 420000 - (g % 13) * 1000) / 1000.0) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
           CASE WHEN g % 17 = 0 THEN 500 ELSE 200 END,
           CASE WHEN g % 29 = 0 THEN NULL ELSE 'vm-'||(g % 6) END,
           CASE WHEN g % 6 = 5 THEN 'craggemini' ELSE 'claude' END,
           CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
           CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
           CASE WHEN g % 19 = 0 THEN 'life-'||(g % 6) END,
           CASE WHEN g % 5 = 0 THEN 'claude-fable-5-2' ELSE 'claude-sonnet-5-5' END, 'claude-sonnet-5-5',
           100 + g % 50, 20 + g % 9, g % 300, g % 40,
           0.01 * (g % 7), 0.02 * (g % 5), 0.001 * (g % 11), 0.003 * (g % 3),
           0.01 * (g % 7) + 0.02 * (g % 5) + 0.001 * (g % 11) + 0.003 * (g % 3)
         FROM generate_series(1, 1100) g`,
        [now],
      )
      await pool.query(
        `INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
           usage_account_id, model, pricing_model, input_tokens, output_tokens, input_cost, total_cost)
         VALUES ('neg1', 'qneg1', $1, 200, 'vm-1', 'claude', 'acct-1', 'acct-1', NULL,
           'claude-sonnet-5-5', 'claude-sonnet-5-5', -40, 0, -0.75, -0.75),
           ('life9', 'qlife9', $2, 200, 'vm-1', 'claude', 'acct-1', 'acct-1', 'life-9',
           'claude-sonnet-5-5', 'claude-sonnet-5-5', 70, 7, 0.31, 0.31),
           ('a2v1', 'qa2v1', $3, 200, 'vm-1', 'claude', 'acct-2', 'acct-2', 'acct-1',
           'claude-fable-5-2', 'claude-sonnet-5-5', 90, 9, 0.47, 0.47)`,
        [
          iso(now - 26 * 3600_000 - 11 * 60_000),
          iso(now - 26 * 3600_000 - 2 * 60_000),
          iso(now - 2 * 3600_000 - 41 * 60_000),
        ],
      )
      await runDashboardAggregation(pool, { fullBackfill: true })
      const state = await readDashboardRollupStateAsync(pool)
      assert.equal(state?.ready, true)
      const windows = [
        {
          account_id: 'acct-1',
          vm_id: 'vm-1',
          reset_5h: iso(now + 2 * 3600_000 + 17 * 60_000 + 13_000),
          reset_7d: iso(now + 3 * 86400_000 + 41 * 60_000),
          // Past reset = window start: a fable-only boundary in an hour with fable and non-fable rows.
          reset_7d_oi: iso(now - 6 * 3600_000 - 50 * 60_000),
        },
        { account_id: 'acct-2', vm_id: 'vm-2', reset_5h: iso(now + 3600_000 + 29 * 60_000) },
        { account_id: 'acct-3', vm_id: 'vm-3' },
      ]
      const args = {
        todayStart: '2026-12-16T16:00:00.000Z',
        fiveHStart: iso(now - 5 * 3600_000),
        sevenDStart: iso(now - 7 * 86400_000),
        now,
      }
      const norm = (rows) =>
        rows
          .map((r) =>
            Object.fromEntries(
              Object.entries(r)
                .filter(([k]) => !k.startsWith('lifetime_') || k === 'lifetime_account_id')
                .map(([k, v]) => [k, v == null || typeof v !== 'string' || !/^-?[\d.e-]+$/.test(v) ? v : Number(v)]),
            ),
          )
          .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)))
      for (const [label, accountWindows] of [
        ['aligned', windows],
        ['rolling', null],
      ]) {
        const agg = logs._billingRollupFromAccountAggQuery({
          ...args,
          accountWindows,
          sealedHourMs: state.sealedHourMs,
          prunedThroughMs: state.prunedThroughMs,
        })
        assert.match(agg.sql, /\bsplit_keys\b/)
        assert.doesNotMatch(
          agg.sql,
          /NOT EXISTS \(SELECT 1 FROM split_hours sh WHERE sh\.bucket_start = r\.bucket_start\)/,
        )
        const raw = logs._billingRollupQuery({ ...args, accountWindows })
        const got = norm((await pool.query(agg.sql, agg.params)).rows)
        const want = norm(await logs._readRowsAsync(raw.sql, raw.params))
        assert.equal(got.length, want.length, `${label}: row count`)
        for (let i = 0; i < want.length; i += 1) {
          for (const [k, v] of Object.entries(want[i])) {
            const a = got[i][k]
            if (typeof v === 'number' && typeof a === 'number') {
              assert.ok(Math.abs(a - v) < 1e-9, `${label}: ${k} ${a} != ${v}\n${JSON.stringify(got[i])}`)
            } else {
              assert.deepEqual(a, v, `${label}: ${k}\n${JSON.stringify(got[i])}`)
            }
          }
        }
      }
    } finally {
      await closeDatabaseAsync()
    }
  })
})
