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
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { snapshotDatabaseMetricsAsync } from '../../src/lib/db/database-metrics.mjs'
import { applyPgMigrations, PG_MIGRATIONS_DIR } from '../../src/lib/db/pg/migrations-runner.mjs'
import { resetWatermarkBefore, runDashboardAggregation } from '../../src/lib/db/pg/dashboard-aggregator.mjs'
import { readAll, usagePoolEnabled, usageRead } from '../../src/lib/db/sqlite-pool.mjs'
import { enqueueWrite, flushWrites } from '../../src/lib/db/write-behind.mjs'
import { buildPgToolInvocation } from '../../src/lib/admin/backup-core.mjs'
import { MultiTierCacheClient, getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { readPoolRows } from '../../scripts/verify-oauth-egress.mjs'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'

const PG_URL = getTestPgUrl()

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
