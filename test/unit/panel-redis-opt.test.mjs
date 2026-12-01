import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import * as panel from '../../src/lib/admin/panel-api.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { PanelUserStore } from '../../src/lib/admin/panel-users.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { createSchedulerPoolsHandler } from '../../src/lib/admin/scheduler-pools-routes.mjs'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { DashboardCache } from '../../src/lib/cache/dashboard-cache.mjs'
import { getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { closeDatabase, createDatabase, openDatabase } from '../../src/lib/db/database.mjs'
import { snapshotDatabaseMetricsAsync } from '../../src/lib/db/database-metrics.mjs'
import { resetWatermarkBefore, runDashboardAggregation } from '../../src/lib/db/pg/dashboard-aggregator.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsersRepo } from '../../src/lib/db/repos/users-repo.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'

function makeReq(method, urlPath, { body = null, headers = {}, auth = {} } = {}) {
  const chunks = body == null ? [] : [Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))]
  const req = Readable.from(chunks)
  req.method = method
  req.url = urlPath
  req.headers = { 'content-type': 'application/json', ...headers }
  req._testAuth = auth
  return req
}

function makeRes() {
  const headers = {}
  return {
    statusCode: 200,
    headers,
    body: null,
    ended: false,
    setHeader(k, v) {
      headers[String(k).toLowerCase()] = v
    },
    getHeader(k) {
      return headers[String(k).toLowerCase()]
    },
    writeHead(status, extra = {}) {
      this.statusCode = status
      for (const [k, v] of Object.entries(extra || {})) {
        headers[String(k).toLowerCase()] = v
      }
    },
    end(chunk) {
      this.ended = true
      if (chunk !== undefined) this.rawBody = chunk
    },
  }
}

test('dashboard-aggregator: acquires Redis leader lock, skips when busy, releases in finally and invalidates namespaces', async () => {
  let connectCount = 0
  const queries = []
  const fakePool = {
    async connect() {
      connectCount += 1
      return {
        async query(sql) {
          const text = String(sql)
          queries.push(text)
          if (/pg_try_advisory_lock/.test(text)) return { rows: [{ locked: true }] }
          if (/SELECT last_aggregated_at/.test(text)) {
            return { rows: [{ last_aggregated_at: '2026-06-15T00:00:00.000Z', last_aggregated_id: 'log-1' }] }
          }
          if (/ORDER BY created_at DESC, id DESC LIMIT 1/.test(text)) {
            return { rows: [{ created_at: '2026-06-15T12:00:00.000Z', id: 'log-99' }] }
          }
          return { rows: [], rowCount: 1 }
        },
        release() {},
      }
    },
  }

  // Case 1: leader lock busy -> skip without opening PG connection
  const busyRuntime = {
    dashboard: {
      async acquireLeaderLock() {
        return { acquired: false, token: null }
      },
      async releaseLeaderLock() {
        throw new Error('should not release unacquired lock')
      },
      async invalidateNamespaces() {
        throw new Error('should not invalidate when skipped')
      },
    },
  }
  const skipped = await runDashboardAggregation(fakePool, { cacheRuntime: busyRuntime })
  assert.equal(skipped.skipped, true)
  assert.equal(skipped.reason, 'leader_lock_busy')
  assert.equal(connectCount, 0)

  // Case 2: acquired -> executes aggregation, invalidates stats/stats-filtered/overview, releases lock
  let released = 0
  const invalidated = []
  const okRuntime = {
    dashboard: {
      async acquireLeaderLock(name, ttlMs) {
        assert.equal(name, 'dashboard-agg')
        assert.equal(ttlMs, 300_000)
        return { acquired: true, token: 'tok-1' }
      },
      async releaseLeaderLock(name, handle) {
        assert.equal(name, 'dashboard-agg')
        assert.equal(handle.token, 'tok-1')
        released += 1
      },
      async invalidateNamespaces(ns) {
        invalidated.push(...ns)
      },
    },
  }
  const res = await runDashboardAggregation(fakePool, { cacheRuntime: okRuntime })
  assert.equal(res.skipped, false)
  assert.equal(connectCount, 1)
  assert.equal(released, 1)
  assert.deepEqual(invalidated, ['stats', 'stats-filtered', 'overview'])

  // Case 3: error during PG query still releases lock in finally
  let errReleased = 0
  const errPool = {
    async connect() {
      return {
        async query(sql) {
          const text = String(sql)
          if (/pg_try_advisory_lock/.test(text)) return { rows: [{ locked: true }] }
          if (/SELECT last_aggregated_at/.test(text)) {
            return { rows: [{ last_aggregated_at: '2026-06-15T00:00:00.000Z', last_aggregated_id: 'log-1' }] }
          }
          if (/ORDER BY created_at DESC, id DESC LIMIT 1/.test(text)) {
            return { rows: [{ created_at: '2026-06-15T12:00:00.000Z', id: 'log-99' }] }
          }
          if (/BEGIN|ROLLBACK|pg_advisory_unlock/.test(text)) return { rows: [] }
          throw new Error('pg_boom')
        },
        release() {},
      }
    },
  }
  const errRuntime = {
    dashboard: {
      async acquireLeaderLock() {
        return { acquired: true, token: 'tok-err' }
      },
      async releaseLeaderLock() {
        errReleased += 1
      },
      async invalidateNamespaces() {},
    },
  }
  await assert.rejects(() => runDashboardAggregation(errPool, { cacheRuntime: errRuntime }), /pg_boom/)
  assert.equal(errReleased, 1)
})

test('StatisticsRepo PG pre-agg: reads usage_dashboard_* + parameterized tail without CROSS JOIN and falls back for filtered/non-hour tz', () => {
  const executed = []
  const now = Date.parse('2026-06-15T12:30:00.000Z')
  const watermarkIso = '2026-06-15T10:00:00.000Z'

  const mockPgDb = {
    engine: 'postgres',
    prepare(sql) {
      const normalized = String(sql).replace(/\s+/g, ' ').trim()
      const handle = (params) => {
        executed.push({ sql: normalized, params })
        if (normalized.includes('FROM usage_dashboard_aggregation_watermark')) {
          return [{ last_aggregated_at: watermarkIso }]
        }
        if (normalized.includes('SELECT COUNT(*) AS c FROM (') && normalized.includes('usage_dashboard_daily_users')) {
          return [{ c: 4 }]
        }
        if (normalized.includes('FROM usage_dashboard_daily')) {
          return [
            {
              total_requests: 100,
              error_requests: 2,
              input_tokens: 1000,
              output_tokens: 500,
              cache_read_tokens: 200,
              cache_creation_tokens: 100,
              cache_creation_5m_tokens: 70,
              cache_creation_1h_tokens: 30,
              total_cost: 5.5,
              actual_cost: 6.0,
              total_duration_ms: 10000,
              duration_count: 100,
              total_ttft_ms: 4000,
              ttft_count: 80,
            },
          ]
        }
        if (normalized.includes('FROM usage_dashboard_hourly_models')) {
          if (normalized.includes("to_char(bucket_start AT TIME ZONE 'UTC'")) {
            return [
              {
                sid: 'claude-sonnet-4-5',
                slot: '2026-06-15T09:00',
                requests: 10,
                cost: 0.5,
                tokens: 180,
              },
            ]
          }
          return [
            {
              sid: 'claude-sonnet-4-5',
              requests: 10,
              errors: 1,
              input_tokens: 100,
              output_tokens: 50,
              cache_read_tokens: 20,
              cache_creation_tokens: 10,
              cache_creation_5m_tokens: 6,
              cache_creation_1h_tokens: 4,
              cost: 0.5,
              actual_cost: 0.6,
              total_duration_ms: 2000,
              duration_count: 10,
              total_ttft_ms: 800,
              ttft_count: 10,
            },
          ]
        }
        if (normalized.includes('FROM usage_dashboard_hourly')) {
          return [
            {
              total_requests: 20,
              error_requests: 1,
              input_tokens: 200,
              output_tokens: 100,
              cache_read_tokens: 40,
              cache_creation_tokens: 20,
              cache_creation_5m_tokens: 15,
              cache_creation_1h_tokens: 5,
              total_cost: 1.0,
              actual_cost: 1.2,
              total_duration_ms: 2000,
              duration_count: 20,
              total_ttft_ms: 1000,
              ttft_count: 20,
            },
          ]
        }
        if (normalized.includes('FROM usage_logs')) {
          if (normalized.includes('GROUP BY sid, slot')) {
            return [
              {
                sid: 'claude-sonnet-4-5',
                slot: '2026-06-15T11:00',
                requests: 1,
                cost: 0.25,
                tokens: 90,
              },
            ]
          }
          if (normalized.includes("GROUP BY COALESCE(model, '')")) {
            return [
              {
                sid: 'claude-sonnet-4-5',
                requests: 5,
                success: 5,
                errors: 0,
                input_tokens: 50,
                output_tokens: 25,
                cache_read_tokens: 10,
                cache_creation_tokens: 5,
                cache_creation_5m_tokens: 0,
                cache_creation_1h_tokens: 0,
                prompt_tokens: 65,
                cost: 0.25,
                actual_cost: 0.3,
                total_duration_ms: 500,
                duration_count: 5,
                total_ttft_ms: 0,
                ttft_count: 0,
              },
            ]
          }
          return [
            {
              requests: 5,
              errors: 0,
              cost: 0.25,
              actual_cost: 0.3,
              input_tokens: 50,
              output_tokens: 25,
              cache_read_tokens: 10,
              cache_creation_tokens: 5,
              cache_creation_5m_tokens: 0,
              cache_creation_1h_tokens: 0,
              prompt_tokens: 65,
              total_duration_ms: 500,
              duration_count: 5,
              total_ttft_ms: 0,
              ttft_count: 0,
              avg_duration_ms: 100,
              avg_ttft_ms: null,
            },
          ]
        }
        return []
      }
      return {
        get: (...params) => handle(params)[0] || null,
        all: (...params) => handle(params),
      }
    },
  }

  const repo = new StatisticsRepo(mockPgDb)
  const stat = repo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', now })
  assert.equal(stat.totals.requests, 125)
  assert.equal(stat.totals.errors, 3)
  assert.equal(stat.totals.cost, 6.75)
  assert.equal(stat.totals.actualCost, 7.5)
  assert.equal(stat.totals.cacheCreation5mTokens, 85)
  assert.equal(stat.totals.cacheCreation1hTokens, 35)
  assert.equal(stat.totals.avgTtftMs, 50)
  assert.equal(stat.series.length, 1)
  assert.equal(stat.series[0].id, 'claude-sonnet-4-5')
  assert.equal(stat.seriesTotals.s0.requests, 11)
  assert.equal(
    executed.some((q) => q.sql.includes('usage_dashboard_daily')),
    true,
  )
  assert.equal(
    executed.some((q) => q.sql.includes('usage_dashboard_hourly_models')),
    true,
  )
  assert.equal(
    executed.some((q) => /CROSS\s+JOIN/i.test(q.sql)),
    false,
    'must never CROSS JOIN watermark table in CTE/SQL',
  )

  const lb = repo.leaderboard({ range: '7days', scope: 'model', tz: 'UTC', now })
  assert.equal(lb.entries.length, 1)
  assert.equal(lb.entries[0].id, 'claude-sonnet-4-5')
  assert.equal(lb.entries[0].totalRequests, 15)
  assert.equal(lb.entries[0].totalCost, 0.75)
  assert.equal(lb.entries[0].cacheCreation5mTokens, 6)
  assert.equal(lb.entries[0].cacheCreation1hTokens, 4)
  assert.equal(lb.entries[0].avgDurationMs, 167)
  assert.equal(lb.entries[0].avgTtftMs, 80)

  executed.length = 0
  const activeUsers = repo.activeUsersCount({
    since: '2026-06-13T00:00:00.000Z',
    until: '2026-06-15T12:30:00.000Z',
  })
  assert.equal(activeUsers, 4)
  assert.equal(
    executed.some(
      (q) =>
        q.sql.includes('usage_dashboard_daily_users') &&
        q.sql.includes('usage_dashboard_hourly_users') &&
        q.sql.includes('FROM usage_logs'),
    ),
    true,
  )

  // Non-hour timezone (Asia/Kolkata = UTC+5:30) or owner_user_id must bypass pre-agg model series safely
  executed.length = 0
  repo.statistics({ range: 'today', dimension: 'model', tz: 'Asia/Kolkata', now })
  assert.equal(
    executed.some((q) => q.sql.includes('usage_dashboard_hourly_models')),
    false,
  )

  executed.length = 0
  repo.statistics({ range: '7days', dimension: 'model', tz: 'UTC', owner_user_id: 'u-1', now })
  assert.equal(
    executed.some((q) => q.sql.includes('usage_dashboard_daily')),
    false,
  )
  assert.equal(
    executed.some((q) => q.sql.includes('usage_dashboard_hourly_models')),
    false,
  )
})

test('UsersRepo & PanelUserStore: caches getByUsername/getById and invalidates on write/rename/balance/remove', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-users-cache-'))
  const db = createDatabase({ dbPath: path.join(dir, 'app.db') })
  try {
    const repo = new UsersRepo(db)
    const store = new PanelUserStore({ db })
    const created = store.create({ username: 'alice', password: 'secret-password-1', role: 'user' })
    // Clear L1 entry warmed by insert() so we can measure cold miss -> warm hit on both keys
    repo.invalidateUser({ id: created.id, username: 'alice' }, { notifyTable: false })

    let byNameCalls = 0
    let byIdCalls = 0
    const origByName = repo._getByName.get.bind(repo._getByName)
    const origById = repo._get.get.bind(repo._get)
    repo._getByName.get = (...args) => {
      byNameCalls += 1
      return origByName(...args)
    }
    repo._get.get = (...args) => {
      byIdCalls += 1
      return origById(...args)
    }

    // First lookup misses L1 and populates cache; subsequent sync/async lookups hit L1 with 0 DB calls
    assert.equal(repo.getByUsername('alice')?.id, created.id)
    assert.equal(repo.getByUsername('alice')?.id, created.id)
    assert.equal((await repo.getByUsernameAsync('alice'))?.id, created.id)
    assert.equal(byNameCalls, 1)

    assert.equal(repo.getById(created.id)?.username, 'alice')
    assert.equal(repo.getById(created.id)?.username, 'alice')
    assert.equal((await repo.getByIdAsync(created.id))?.username, 'alice')
    assert.equal(byIdCalls, 1)

    // Balance mutation invalidates cache immediately
    repo.addBalance(created.id, 12.5)
    const afterBal = repo.getById(created.id)
    assert.equal(afterBal.balance, 12.5)
    assert.equal(byIdCalls, 2)

    // Username rename invalidates BOTH old and new username keys
    repo.update({ ...afterBal, username: 'alice2', role: 'admin' })
    assert.equal(repo.getByUsername('alice'), null)
    const renamed = repo.getByUsername('alice2')
    assert.equal(renamed?.id, created.id)
    assert.equal(renamed?.role, 'admin')

    // Removal invalidates cache
    repo.remove(created.id)
    assert.equal(repo.getById(created.id), null)
    assert.equal(repo.getByUsername('alice2'), null)
  } finally {
    try {
      db.close()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('AccountRuntimeRepo.getMany matches get() and panel-api buildVmList/buildDashboard eliminates N+1 runtime queries', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-runtime-batch-'))
  const vmsDir = path.join(dir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  const db = createDatabase({ dbPath: path.join(dir, 'app.db') })
  try {
    const repo = new AccountRuntimeRepo(db)
    db.prepare(
      `INSERT INTO accounts (id, name, platform, type, status, created_at, updated_at)
       VALUES (?, ?, 'claude', 'oauth', 'active', '2026-06-01T00:00:00.000Z', '2026-06-01T00:00:00.000Z')`,
    ).run('vm-1', 'Slot 1')
    db.prepare(
      `INSERT INTO accounts (id, name, platform, type, status, created_at, updated_at)
       VALUES (?, ?, 'claude', 'oauth', 'active', '2026-06-01T00:00:00.000Z', '2026-06-01T00:00:00.000Z')`,
    ).run('vm-2', 'Slot 2')
    repo.upsert({ account_id: 'vm-1', vm_id: 'vm-1', status: 'ready', priority: 10, weight: 2 })
    repo.writeHeartbeat({
      account_id: 'vm-only-rt',
      vm_id: 'vm-only-rt',
      status: 'ready',
      worker_heartbeat_at: Date.now(),
      worker_status: { ok: true },
      credential_generation: 3,
      refresh_status: 'ok',
    })

    const batch = repo.getMany(['vm-1', 'vm-2', 'vm-only-rt', 'vm-missing'])
    assert.equal(batch.size, 3)
    assert.deepEqual(batch.get('vm-1'), repo.get('vm-1'))
    assert.deepEqual(batch.get('vm-2'), repo.get('vm-2'))
    assert.deepEqual(batch.get('vm-only-rt'), repo.get('vm-only-rt'))
    assert.equal(batch.has('vm-missing'), false)

    // Write 4 VMs and verify buildVmList + buildDashboard call getMany() once and get() 0 times
    for (let i = 1; i <= 4; i += 1) {
      fs.writeFileSync(
        path.join(vmsDir, `vm-${i}.json`),
        JSON.stringify({ id: `vm-${i}`, name: `Slot ${i}`, status: 'running', platform: 'anthropic' }),
      )
    }
    let getCalls = 0
    let getManyCalls = 0
    const spyRuntimeRepo = {
      get(id) {
        getCalls += 1
        return repo.get(id)
      },
      getMany(ids) {
        getManyCalls += 1
        return repo.getMany(ids)
      },
    }
    const accountQuota = {
      runtimeRepo: spyRuntimeRepo,
      snapshot: () => ({ accounts: [] }),
    }
    const vmList = await panel.buildVmList({
      cfg: { paths: { project: dir, data: dir } },
      accountQuota,
      routingConfig: {},
      role: 'admin',
    })
    assert.equal(vmList.ok, true)
    assert.equal(vmList.data.items.length, 4)
    assert.equal(getCalls, 0, 'buildVmList must not call runtimeRepo.get in a loop')
    assert.equal(getManyCalls, 1, 'buildVmList should prefetch runtime in one batch call')

    const dash = await panel.buildDashboard({
      cfg: { paths: { project: dir, data: dir } },
      accountQuota,
      stickyRouter: { stats: () => ({}) },
      routingConfig: {},
    })
    assert.equal(dash.ok, true)
    assert.equal(getCalls, 0, 'buildDashboard must not call runtimeRepo.get in a loop')
    assert.equal(getManyCalls, 2)
  } finally {
    try {
      db.close()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('UsageLogsRepo: billingStatsAsync/ownerBillingAsync parity, singleflight SWR, and cleanup/reprice invalidation', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-billing-opt-'))
  const db = createDatabase({ dbPath: path.join(dir, 'app.db') })
  try {
    const repo = new UsageLogsRepo(db)
    const nowIso = new Date().toISOString()
    const oldIso = new Date(Date.now() - 20 * 86400_000).toISOString()
    repo.insertSummary({
      request_id: 'req-1',
      created_at: nowIso,
      vm_id: 'vm-1',
      account_id: 'acc-1',
      user_id: 'u-1',
      api_key_id: 'k-1',
      model: 'claude-sonnet-4-5',
      status: 200,
      input_tokens: 1000,
      output_tokens: 500,
      total_cost: 0.015,
      actual_cost: 0.02,
      pricing_model: 'claude-sonnet-4-5',
    })
    repo.insertSummary({
      request_id: 'req-old',
      created_at: oldIso,
      vm_id: 'vm-2',
      account_id: 'acc-2',
      user_id: 'u-2',
      api_key_id: 'k-2',
      model: 'claude-sonnet-4-5',
      status: 200,
      input_tokens: 2000,
      output_tokens: 1000,
      total_cost: 0.03,
      actual_cost: 0.04,
      pricing_model: 'claude-sonnet-4-5',
    })

    const syncStats = repo.billingStats()
    let computeCount = 0
    const origCompute = repo._computeBillingStatsAsync.bind(repo)
    repo._computeBillingStatsAsync = async (...args) => {
      computeCount += 1
      return origCompute(...args)
    }

    const [a1, a2] = await Promise.all([repo.billingStatsAsync(), repo.billingStatsAsync()])
    assert.equal(computeCount, 1, 'concurrent billingStatsAsync calls should coalesce via singleflight')
    assert.equal(a1.total.requests, syncStats.total.requests)
    assert.equal(a1.total.total_cost, syncStats.total.total_cost)
    assert.equal(a2.accounts.length, syncStats.accounts.length)

    // ownerBillingAsync parity and tenant isolation
    const obU1Sync = repo.ownerBilling({ ownerUserId: 'u-1', groupBy: 'vm' })
    const obU1Async = await repo.ownerBillingAsync({ ownerUserId: 'u-1', groupBy: 'vm' })
    const obU2Async = await repo.ownerBillingAsync({ ownerUserId: 'u-2', groupBy: 'vm' })
    assert.deepEqual(obU1Async, obU1Sync)
    assert.equal(obU1Async.totals.requests, 1)
    assert.equal(obU2Async.totals.requests, 1)
    assert.equal(obU1Async.items[0].vm_id, 'vm-1')
    assert.equal(obU2Async.items[0].vm_id, 'vm-2')

    // cleanup prunes old row and invalidates billing cache
    const pruned = repo.cleanup({ retainDays: 7 })
    assert.equal(pruned.usage_logs, 1)
    const afterCleanup = await repo.billingStatsAsync()
    assert.equal(computeCount, 2, 'cleanup must invalidate billing SWR cache')
    assert.equal(afterCleanup.total.requests, 1)

    // repriceRange invalidates billing cache
    repo.repriceRange({
      since: new Date(Date.now() - 86400_000).toISOString(),
      until: new Date(Date.now() + 60_000).toISOString(),
    })
    await repo.billingStatsAsync()
    assert.equal(computeCount, 3, 'repriceRange must invalidate billing SWR cache')
  } finally {
    try {
      db.close()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('database-metrics: SWR + singleflight coalesces concurrent snapshots and honors bypass', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-db-metrics-opt-'))
  const dbPath = path.join(dir, 'app.db')
  const db = createDatabase({ dbPath })
  const client = new MultiTierCacheClient({ cacheConfig: { enabled: true } })
  const cacheRuntime = {
    client,
    dashboard: new DashboardCache(client),
    close: () => client.close(),
  }
  try {
    let calls = 0
    const origGetOrSetSWR = cacheRuntime.dashboard.getOrSetSWR.bind(cacheRuntime.dashboard)
    cacheRuntime.dashboard.getOrSetSWR = (ns, key, loader, opts) =>
      origGetOrSetSWR(
        ns,
        key,
        async () => {
          calls += 1
          return loader()
        },
        opts,
      )

    const [m1, m2] = await Promise.all([
      snapshotDatabaseMetricsAsync({ db, dbPath, cacheRuntime }),
      snapshotDatabaseMetricsAsync({ db, dbPath, cacheRuntime }),
    ])
    assert.equal(calls, 1)
    assert.equal(m1.database.engine, 'sqlite')
    assert.equal(m2.database.engine, 'sqlite')

    const m3 = await snapshotDatabaseMetricsAsync({ db, dbPath, cacheRuntime })
    assert.equal(calls, 1)
    assert.equal(m3.sampled_at, m1.sampled_at)

    await snapshotDatabaseMetricsAsync({ db, dbPath, cacheRuntime, bypass: true })
    assert.equal(calls, 2)
  } finally {
    await cacheRuntime.close()
    try {
      db.close()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('panel-routes & scheduler-pools-routes: ETag/304, single api-keys scan, tenant ACL cache isolation, stats-filtered routing, and write invalidation', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-redis-opt-'))
  const vmsDir = path.join(dir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  const dbPath = path.join(dir, 'app.db')
  closeDatabase()
  const db = openDatabase({ dbPath })
  try {
    // Seed 2 VMs owned by u-a and u-b, plus 1 platform VM
    fs.writeFileSync(
      path.join(vmsDir, 'vm-a.json'),
      JSON.stringify({ id: 'vm-a', name: 'VM A', status: 'running', platform: 'anthropic', owner_user_id: 'u-a' }),
    )
    fs.writeFileSync(
      path.join(vmsDir, 'vm-b.json'),
      JSON.stringify({ id: 'vm-b', name: 'VM B', status: 'running', platform: 'anthropic', owner_user_id: 'u-b' }),
    )
    fs.writeFileSync(
      path.join(vmsDir, 'vm-plat.json'),
      JSON.stringify({ id: 'vm-plat', name: 'VM Plat', status: 'running', platform: 'anthropic' }),
    )

    const panelUsers = new PanelUserStore({ db })
    const apiKeyStore = new ApiKeyStore({ dataDir: dir, db })
    const requestLog = new RequestLogStore({ dataDir: dir, db })

    // Create keys for u-a, u-b, and platform master
    apiKeyStore.create({ name: 'key-a', user_id: 'u-a', category: 'oauth', group_type: 'all' })
    apiKeyStore.create({ name: 'key-b', user_id: 'u-b', category: 'oauth', group_type: 'all' })
    apiKeyStore.create({ name: 'key-master', user_id: null, category: 'oauth', group_type: 'all' })

    // Seed usage logs for u-a and u-b
    const nowIso = new Date().toISOString()
    requestLog.repo.insertSummary({
      request_id: 'r-a-1',
      created_at: nowIso,
      vm_id: 'vm-a',
      account_id: 'vm-a',
      user_id: 'u-a',
      api_key_id: 'ka',
      model: 'claude-sonnet-4-5',
      status: 200,
      input_tokens: 100,
      output_tokens: 50,
      total_cost: 0.01,
      actual_cost: 0.01,
      pricing_model: 'claude-sonnet-4-5',
    })
    requestLog.repo.insertSummary({
      request_id: 'r-b-1',
      created_at: nowIso,
      vm_id: 'vm-b',
      account_id: 'vm-b',
      user_id: 'u-b',
      api_key_id: 'kb',
      model: 'claude-opus-4-1',
      status: 200,
      input_tokens: 500,
      output_tokens: 250,
      total_cost: 0.09,
      actual_cost: 0.09,
      pricing_model: 'claude-opus-4-1',
    })

    fs.mkdirSync(path.join(dir, 'config'), { recursive: true })
    const panelCfg = { paths: { root: dir, project: dir, data: dir }, limits: { max_body_bytes: 1024 * 1024 } }
    const handler = createPanelHandler({
      cfg: panelCfg,
      getDb: () => db,
      apiKeyStore,
      panelUsers,
      requestLog,
      stickyRouter: { stats: () => ({}) },
      accountQuota: { snapshot: () => ({ accounts: [] }) },
      routingConfig: { concurrency: { default_key_concurrency: 20 } },
      readBody,
      requireAuth(req) {
        const a = req._testAuth || { role: 'admin', user: 'admin', userId: 'u-admin', apiKeyKind: 'master' }
        req.panelRole = a.role
        req.panelUser = a.user
        req.panelUserId = a.userId ?? null
        req.apiKeyKind = a.apiKeyKind ?? null
        return true
      },
      json(res, status, payload) {
        res.statusCode = status
        res.body = payload
        return true
      },
    })

    const call = async (method, urlPath, { body = null, headers = {}, auth = {} } = {}) => {
      const req = makeReq(method, urlPath, { body, headers, auth })
      const res = makeRes()
      const u = new URL(`http://localhost${urlPath}`)
      await handler(req, res, u)
      return res
    }

    const adminAuth = { role: 'admin', user: 'admin', userId: null, apiKeyKind: 'master' }
    const userAAuth = { role: 'user', user: 'userA', userId: 'u-a', apiKeyKind: null }
    const userBAuth = { role: 'user', user: 'userB', userId: 'u-b', apiKeyKind: null }

    // 1. GET /api/panel/api-keys: single repo.list() scan (no double scan) + SWR hit + write invalidation
    let repoListCalls = 0
    const origRepoList = apiKeyStore.repo.list.bind(apiKeyStore.repo)
    apiKeyStore.repo.list = (...args) => {
      repoListCalls += 1
      return origRepoList(...args)
    }

    const kAdmin1 = await call('GET', '/api/panel/api-keys', { auth: adminAuth })
    assert.equal(kAdmin1.statusCode, 200)
    assert.equal(repoListCalls, 1, 'GET /api/panel/api-keys must scan repo.list() once, not twice')
    assert.deepEqual(
      kAdmin1.body.keys.map((k) => k.name),
      ['key-master'],
    )
    assert.ok(kAdmin1.getHeader('etag'))

    // Second call hits SWR cache (repoListCalls stays 1) and honors If-None-Match -> 304
    const kAdmin304 = await call('GET', '/api/panel/api-keys', {
      auth: adminAuth,
      headers: { 'if-none-match': kAdmin1.getHeader('etag') },
    })
    assert.equal(kAdmin304.statusCode, 304)
    assert.equal(repoListCalls, 1)

    // Tenant ACL cache isolation: user A and user B see ONLY their own keys
    const kUserA = await call('GET', '/api/panel/api-keys', { auth: userAAuth })
    const kUserB = await call('GET', '/api/panel/api-keys', { auth: userBAuth })
    assert.deepEqual(
      kUserA.body.keys.map((k) => k.name),
      ['key-a'],
    )
    assert.deepEqual(
      kUserB.body.keys.map((k) => k.name),
      ['key-b'],
    )

    // POST /api/panel/api-keys invalidates cache immediately
    const createdKey = await call('POST', '/api/panel/api-keys', {
      auth: adminAuth,
      body: { name: 'key-master-2', category: 'oauth', group_type: 'all' },
    })
    assert.equal(createdKey.statusCode, 201)
    const kAdminAfter = await call('GET', '/api/panel/api-keys', {
      auth: adminAuth,
      headers: { 'if-none-match': kAdmin1.getHeader('etag') },
    })
    assert.equal(kAdminAfter.statusCode, 200, 'stale ETag after mutation must return 200 with fresh data')
    assert.equal(kAdminAfter.body.total, 2)

    // 2. Tenant ACL cache isolation on /vms, /billing, /statistics, /usage-logs/summary
    const vmsAdmin = await call('GET', '/api/panel/vms', { auth: adminAuth })
    const vmsA = await call('GET', '/api/panel/vms', { auth: userAAuth })
    const vmsB = await call('GET', '/api/panel/vms', { auth: userBAuth })
    assert.equal(vmsAdmin.body.data.items.length, 3)
    assert.deepEqual(
      vmsA.body.data.items.map((v) => v.id),
      ['vm-a'],
    )
    assert.deepEqual(
      vmsB.body.data.items.map((v) => v.id),
      ['vm-b'],
    )
    const vms304 = await call('GET', '/api/panel/vms', {
      auth: adminAuth,
      headers: { 'if-none-match': vmsAdmin.getHeader('etag') },
    })
    assert.equal(vms304.statusCode, 304)

    const billA = await call('GET', '/api/panel/billing', { auth: userAAuth })
    const billB = await call('GET', '/api/panel/billing', { auth: userBAuth })
    assert.equal(billA.body.data.totals.cost_usd, 0.01)
    assert.equal(billB.body.data.totals.cost_usd, 0.09)

    // 3. Statistics global SWR vs high-cardinality stats-filtered SnapshotCache + ETag/304
    const dashCache = getCacheRuntime().dashboard
    const swrCalls = []
    const snapCalls = []
    const origSwr = dashCache.getOrSetSWR.bind(dashCache)
    const origSnap = dashCache.getOrLoadSnapshot.bind(dashCache)
    dashCache.getOrSetSWR = (ns, ...rest) => {
      swrCalls.push(ns)
      return origSwr(ns, ...rest)
    }
    dashCache.getOrLoadSnapshot = (ns, ...rest) => {
      snapCalls.push(ns)
      return origSnap(ns, ...rest)
    }
    try {
      const stGlobal = await call('GET', '/api/panel/statistics?range=today&dimension=model', { auth: adminAuth })
      assert.equal(stGlobal.statusCode, 200)
      assert.equal(stGlobal.body.data.totals.requests, 2)
      assert.equal(swrCalls.includes('stats'), true)

      const stFilteredA = await call('GET', '/api/panel/statistics?range=today&dimension=model', { auth: userAAuth })
      const stFilteredB = await call('GET', '/api/panel/statistics?range=today&dimension=model', { auth: userBAuth })
      assert.equal(stFilteredA.body.data.totals.requests, 1)
      assert.equal(stFilteredA.body.data.totals.cost, 0.01)
      assert.equal(stFilteredA.getHeader('x-snapshot-cache'), 'miss')
      assert.equal(stFilteredB.body.data.totals.cost, 0.09)
      assert.equal(snapCalls.includes('stats-filtered'), true)

      const stFilteredA304 = await call('GET', '/api/panel/statistics?range=today&dimension=model', {
        auth: userAAuth,
        headers: { 'if-none-match': stFilteredA.getHeader('etag') },
      })
      assert.equal(stFilteredA304.statusCode, 304)
      assert.equal(stFilteredA304.getHeader('x-snapshot-cache'), 'hit')

      // /usage-logs/summary uses in-process logs-summary snapshot cache + ETag/304 + tenant isolation
      const sumA = await call('GET', '/api/panel/usage-logs/summary', { auth: userAAuth })
      const sumB = await call('GET', '/api/panel/usage-logs/summary', { auth: userBAuth })
      assert.equal(sumA.statusCode, 200)
      assert.equal(sumA.body.data.totalRequests, 1)
      assert.equal(sumA.body.data.totalCost, 0.01)
      assert.equal(sumA.getHeader('x-snapshot-cache'), 'miss')
      assert.equal(sumB.body.data.totalCost, 0.09)
      assert.equal(snapCalls.includes('logs-summary'), true)
      const sumA304 = await call('GET', '/api/panel/usage-logs/summary', {
        auth: userAAuth,
        headers: { 'if-none-match': sumA.getHeader('etag') },
      })
      assert.equal(sumA304.statusCode, 304)
      assert.equal(sumA304.getHeader('x-snapshot-cache'), 'hit')
    } finally {
      dashCache.getOrSetSWR = origSwr
      dashCache.getOrLoadSnapshot = origSnap
    }

    // 4. GET /api/panel/pools SWR + ETag/304 + POST /api/panel/pools invalidation
    const poolsHandler = createSchedulerPoolsHandler({
      getDb: () => db,
      getVms: () => [],
      apiKeyStore,
      json: (res, status, payload) => {
        res.statusCode = status
        res.body = payload
        return true
      },
      readBody,
    })
    const callPools = async (method, urlPath, { body = null, headers = {} } = {}) => {
      const req = makeReq(method, urlPath, { body, headers, auth: adminAuth })
      req.panelRole = 'admin'
      req.panelUser = 'admin'
      const res = makeRes()
      const u = new URL(`http://localhost${urlPath}`)
      await poolsHandler(req, res, u.pathname, u)
      return res
    }

    const p1 = await callPools('GET', '/api/panel/pools')
    assert.equal(p1.statusCode, 200)
    assert.ok(p1.getHeader('etag'))
    const p304 = await callPools('GET', '/api/panel/pools', { headers: { 'if-none-match': p1.getHeader('etag') } })
    assert.equal(p304.statusCode, 304)

    const pCreate = await callPools('POST', '/api/panel/pools', {
      body: { name: 'Alpha Pool', provider_scope: 'anthropic' },
    })
    assert.equal(pCreate.statusCode, 201)
    const pAfter = await callPools('GET', '/api/panel/pools', {
      headers: { 'if-none-match': p1.getHeader('etag') },
    })
    assert.equal(pAfter.statusCode, 200)
    assert.equal(
      pAfter.body.data.pools.some((x) => x.name === 'Alpha Pool'),
      true,
    )

    // 5. GET /api/panel/dashboard & /api/panel/usage ETag/304
    const dash1 = await call('GET', '/api/panel/dashboard', { auth: adminAuth })
    assert.equal(dash1.statusCode, 200)
    const dash304 = await call('GET', '/api/panel/dashboard', {
      auth: adminAuth,
      headers: { 'if-none-match': dash1.getHeader('etag') },
    })
    assert.equal(dash304.statusCode, 304)

    const usage1 = await call('GET', '/api/panel/usage', { auth: adminAuth })
    assert.equal(usage1.statusCode, 200)
    const usage304 = await call('GET', '/api/panel/usage', {
      auth: adminAuth,
      headers: { 'if-none-match': usage1.getHeader('etag') },
    })
    assert.equal(usage304.statusCode, 304)

    // 6. ?refresh=1 forwards bypass: true all the way into billingStatsAsync
    const bypassSeen = []
    const origBillingAsync = requestLog.repo.billingStatsAsync.bind(requestLog.repo)
    requestLog.repo.billingStatsAsync = async (opts = {}) => {
      bypassSeen.push(Boolean(opts?.bypass))
      return origBillingAsync(opts)
    }
    try {
      await call('GET', '/api/panel/dashboard?refresh=1', { auth: adminAuth })
      await call('GET', '/api/panel/vms?refresh=1', { auth: adminAuth })
      await call('GET', '/api/panel/usage?refresh=1', { auth: adminAuth })
      assert.deepEqual(bypassSeen, [true, true, true])
    } finally {
      requestLog.repo.billingStatsAsync = origBillingAsync
    }

    // 7. DELETE /api/panel/refusal-session-blocks & /refusal-device-blocks immediately invalidate risk ban cache
    const cacheClient = getCacheRuntime().client
    await cacheClient.set('risk:bans:session:sess-1', { blocked: true }, { ttlMs: 15_000 })
    await cacheClient.set('risk:bans:device:dev-1', { blocked: true }, { ttlMs: 15_000 })
    assert.equal((await cacheClient.get('risk:bans:session:sess-1')).hit, true)
    assert.equal((await cacheClient.get('risk:bans:device:dev-1')).hit, true)

    const delSess = await call('DELETE', '/api/panel/refusal-session-blocks', {
      auth: adminAuth,
      body: { confirm: true },
    })
    assert.equal(delSess.statusCode, 200)
    assert.equal((await cacheClient.get('risk:bans:session:sess-1')).hit, false)
    assert.equal((await cacheClient.get('risk:bans:device:dev-1')).hit, false)

    await cacheClient.set('risk:bans:device:dev-1', { blocked: true }, { ttlMs: 15_000 })
    await cacheClient.set('risk:bans:session:sess-2', { blocked: true }, { ttlMs: 15_000 })
    const delDev = await call('DELETE', '/api/panel/refusal-device-blocks', {
      auth: adminAuth,
      body: { confirm: true },
    })
    assert.equal(delDev.statusCode, 200)
    assert.equal((await cacheClient.get('risk:bans:device:dev-1')).hit, false)
    assert.equal((await cacheClient.get('risk:bans:session:sess-2')).hit, false)

    // 8. GET /api/panel/protocol-entry uses protocolEntryStatsAsync + DashboardCache SWR ('panel', 15s/60s) + ETag/304 + refresh=1 bypass
    let protoAsyncCalls = 0
    const origProtoAsync = requestLog.protocolEntryStatsAsync.bind(requestLog)
    requestLog.protocolEntryStatsAsync = async (opts) => {
      protoAsyncCalls += 1
      return origProtoAsync(opts)
    }
    const protoSwrCalls = []
    const origProtoSwr = dashCache.getOrSetSWR.bind(dashCache)
    dashCache.getOrSetSWR = (ns, key, loader, opts) => {
      if (key?.ep === 'protocol-entry') protoSwrCalls.push({ ns, opts })
      return origProtoSwr(ns, key, loader, opts)
    }
    try {
      const pe1 = await call('GET', '/api/panel/protocol-entry', { auth: adminAuth })
      assert.equal(pe1.statusCode, 200)
      assert.equal(pe1.body.ok, true)
      assert.equal(protoAsyncCalls, 1)
      assert.equal(protoSwrCalls.length, 1)
      assert.equal(protoSwrCalls[0].ns, 'panel')
      assert.equal(protoSwrCalls[0].opts.freshTtlMs, 15_000)
      assert.equal(protoSwrCalls[0].opts.ttlMs, 60_000)
      assert.ok(pe1.getHeader('etag'))

      const pe304 = await call('GET', '/api/panel/protocol-entry', {
        auth: adminAuth,
        headers: { 'if-none-match': pe1.getHeader('etag') },
      })
      assert.equal(pe304.statusCode, 304)
      assert.equal(protoAsyncCalls, 1, 'second protocol-entry call within fresh window must hit SWR cache')

      const peBypass = await call('GET', '/api/panel/protocol-entry?refresh=1', { auth: adminAuth })
      assert.equal(peBypass.statusCode, 200)
      assert.equal(protoAsyncCalls, 2, 'refresh=1 must bypass protocol-entry SWR cache')
    } finally {
      requestLog.protocolEntryStatsAsync = origProtoAsync
      dashCache.getOrSetSWR = origProtoSwr
    }

    // 9. PUT /api/panel/distill & GET /api/panel/distill persist to DB settings['distill_rules'] SSOT and sync cfg.distill
    const putDistill = await call('PUT', '/api/panel/distill', {
      auth: adminAuth,
      body: { enabled: true, needles: ['panel-ssot-needle-01'] },
    })
    assert.equal(putDistill.statusCode, 200)
    assert.equal(putDistill.body.ok, true)
    assert.ok(putDistill.body.data.needles.includes('panel-ssot-needle-01'))
    assert.ok(panelCfg.distill?.needles?.includes('panel-ssot-needle-01'))

    const storedDistill = new SettingsRepo(db).get('distill_rules')
    assert.ok(storedDistill && Array.isArray(storedDistill.needles))
    assert.ok(storedDistill.needles.includes('panel-ssot-needle-01'))

    // Even if local cfg.distill is cleared and local file is removed, GET /api/panel/distill reloads from DB SSOT
    panelCfg.distill = null
    fs.rmSync(path.join(dir, 'config', 'distill-rules.json'), { force: true })
    const getDistill = await call('GET', '/api/panel/distill', { auth: adminAuth })
    assert.equal(getDistill.statusCode, 200)
    assert.ok(getDistill.body.data.needles.includes('panel-ssot-needle-01'))
    assert.ok(panelCfg.distill?.needles?.includes('panel-ssot-needle-01'))

    // 10. GET /api/panel/refusal-guards uses DashboardCache SWR ('panel', 10s/30s) + ETag/304 + refresh=1 bypass + mutation invalidation
    const rgSwrCalls = []
    let rgLoaderRuns = 0
    const origRgSwr = dashCache.getOrSetSWR.bind(dashCache)
    dashCache.getOrSetSWR = (ns, key, loader, opts) => {
      if (key?.ep === 'refusal-guards') {
        rgSwrCalls.push({ ns, opts })
        return origRgSwr(
          ns,
          key,
          async () => {
            rgLoaderRuns += 1
            return loader()
          },
          opts,
        )
      }
      return origRgSwr(ns, key, loader, opts)
    }
    try {
      const rg1 = await call('GET', '/api/panel/refusal-guards', { auth: adminAuth })
      assert.equal(rg1.statusCode, 200)
      assert.equal(rg1.body.ok, true)
      assert.equal(rgLoaderRuns, 1)
      assert.equal(rgSwrCalls.length, 1)
      assert.equal(rgSwrCalls[0].ns, 'panel')
      assert.equal(rgSwrCalls[0].opts.freshTtlMs, 10_000)
      assert.equal(rgSwrCalls[0].opts.ttlMs, 30_000)
      assert.ok(rg1.getHeader('etag'))

      const rg304 = await call('GET', '/api/panel/refusal-guards', {
        auth: adminAuth,
        headers: { 'if-none-match': rg1.getHeader('etag') },
      })
      assert.equal(rg304.statusCode, 304)
      assert.equal(rgLoaderRuns, 1, 'second refusal-guards call within fresh window must hit SWR cache')

      // Direct DB update is still masked by SWR until ?refresh=1 bypasses it
      new SettingsRepo(db).set('refusal_similarity', 85)
      const rgCached = await call('GET', '/api/panel/refusal-guards', { auth: adminAuth })
      assert.equal(rgCached.statusCode, 200)
      assert.equal(rgCached.body.data.similarity, 90)
      assert.equal(rgLoaderRuns, 1)

      const rgBypass = await call('GET', '/api/panel/refusal-guards?refresh=1', { auth: adminAuth })
      assert.equal(rgBypass.statusCode, 200)
      assert.equal(rgBypass.body.data.similarity, 85)
      assert.equal(rgLoaderRuns, 2, 'refresh=1 must bypass refusal-guards SWR cache and entity setting cache')

      // PUT mutation invalidates panel namespace and returns fresh snapshot immediately
      const putRg = await call('PUT', '/api/panel/refusal-guards', {
        auth: adminAuth,
        body: { similarity: 95 },
      })
      assert.equal(putRg.statusCode, 200)
      assert.equal(putRg.body.data.similarity, 95)

      const rgAfterPut = await call('GET', '/api/panel/refusal-guards', { auth: adminAuth })
      assert.equal(rgAfterPut.statusCode, 200)
      assert.equal(rgAfterPut.body.data.similarity, 95)
      assert.equal(rgLoaderRuns, 3, 'PUT /api/panel/refusal-guards must invalidate panel SWR cache')
    } finally {
      dashCache.getOrSetSWR = origRgSwr
    }
  } finally {
    closeDatabase()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('Stage 2B dashboard: no sync clearExpired, scheduler L1 / PG async runtime prefetch, and async SWR totals/windowStats/sticky', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-stage2b-dash-'))
  const vmsDir = path.join(dir, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  fs.writeFileSync(
    path.join(vmsDir, 'vm-1.json'),
    JSON.stringify({ id: 'vm-1', name: 'Slot 1', status: 'running', platform: 'anthropic' }),
  )
  const db = createDatabase({ dbPath: path.join(dir, 'app.db') })
  try {
    const pgQueries = []
    const mockPgPool = {
      async query(sql, params = []) {
        pgQueries.push({ sql: String(sql), params })
        if (/SELECT COUNT\(\*\)::bigint AS requests[\s\S]*input_cost/i.test(sql)) {
          return {
            rows: [
              {
                requests: '12',
                errors: '1',
                input_tokens: '1000',
                output_tokens: '250',
                cache_read_tokens: '400',
                cache_creation_tokens: '100',
                prompt_tokens: '1500',
                input_cost: 0.1,
                output_cost: 0.2,
                cache_read_cost: 0.01,
                cache_creation_cost: 0.02,
                total_cost: 0.33,
              },
            ],
          }
        }
        if (/PERCENTILE_CONT/i.test(sql)) {
          return {
            rows: [
              {
                requests: '5',
                success: '5',
                errors: '0',
                status_429: '0',
                status_529: '0',
                status_503: '0',
                stream_requests: '5',
                ttft_samples: '5',
                input_tokens: '500',
                output_tokens: '100',
                cache_read_tokens: '200',
                cache_creation_tokens: '50',
                prompt_tokens: '750',
                total_cost: 0.15,
                dur_samples: '5',
                dur_avg: 120.4,
                dur_max: 240,
                dur_p50: 100,
                dur_p90: 200,
                dur_p95: 220,
                dur_p99: 238,
                ttft_count: '5',
                ttft_avg: 30,
                ttft_max: 60,
                ttft_p50: 25,
                ttft_p90: 50,
                ttft_p95: 55,
                ttft_p99: 59,
              },
            ],
          }
        }
        if (/SUBSTR\(created_at, 1, 16\)/i.test(sql)) {
          return { rows: [{ minute: '2026-06-15T12:00', requests: '5', tokens: '850' }] }
        }
        if (/GROUP BY 1[\s\S]*LIMIT 12/i.test(sql)) {
          return {
            rows: [
              {
                model: 'claude-sonnet-4-6',
                requests: '5',
                errors: '0',
                ttft_samples: '5',
                avg_first_token_ms: 30,
                avg_duration_ms: 120,
              },
            ],
          }
        }
        if (/FROM request_attempts/i.test(sql)) {
          return {
            rows: [
              { selection_reason: 'sticky', n: '4' },
              { selection_reason: 'balanced', n: '1' },
            ],
          }
        }
        return { rows: [] }
      },
    }

    const pgDb = new Proxy(db, {
      get(target, prop) {
        if (prop === 'engine') return 'postgres'
        const v = Reflect.get(target, prop)
        return typeof v === 'function' ? v.bind(target) : v
      },
    })

    const cacheClient = new MultiTierCacheClient({ redisConfig: null, cacheConfig: { enabled: true } })
    const cache = { client: cacheClient, dashboard: new DashboardCache(cacheClient) }
    const reqLog = new RequestLogStore({ dataDir: dir, db: pgDb, cache, pgPool: mockPgPool })

    let syncTotalsCalls = 0
    let syncWindowCalls = 0
    reqLog.repo.totals = () => {
      syncTotalsCalls += 1
      throw new Error('sync totals() must not run in PG async path')
    }
    reqLog.repo.windowStats = () => {
      syncWindowCalls += 1
      throw new Error('sync windowStats() must not run in PG async path')
    }

    let clearExpiredCalls = 0
    let syncRuntimeCalls = 0
    let asyncListSnapCalls = 0
    let snapshotAsyncCalls = 0

    const accountQuota = {
      _resolvePgPool: () => mockPgPool,
      runtimeRepo: {
        db: pgDb,
        clearExpired() {
          clearExpiredCalls += 1
          throw new Error('buildDashboard must not call sync clearExpired()')
        },
        get() {
          syncRuntimeCalls += 1
          return null
        },
        getMany() {
          syncRuntimeCalls += 1
          return new Map()
        },
        async listAllSnapshotsAsync(pool) {
          assert.equal(pool, mockPgPool)
          asyncListSnapCalls += 1
          return new Map([['vm-1', { account: null, state: { account_id: 'vm-1', vm_id: 'vm-1', status: 'ready' } }]])
        },
      },
      snapshot() {
        throw new Error('buildDashboard should prefer snapshotAsync when available')
      },
      async snapshotAsync() {
        snapshotAsyncCalls += 1
        return { accounts: [], safety_ratio: 0.85 }
      },
    }

    let stickyStatsCalls = 0
    const schedulerRuntime = {
      async stickyStats(opts) {
        stickyStatsCalls += 1
        assert.equal(opts.includeSessions, false)
        return {
          enabled: true,
          mode: 'conversation',
          source: 'rust_scheduler',
          active_sessions: 9,
          total_hits: 42,
          sessions: {},
        }
      },
    }

    const res1 = await panel.buildDashboard({
      cfg: { paths: { project: dir, data: dir }, rewrite: { enabled: false }, base_url: 'http://x' },
      accountQuota,
      schedulerRuntime,
      routingConfig: { sticky: { enabled: true } },
      stats: { requests: 12 },
      requestLog: reqLog,
    })
    assert.equal(res1.ok, true)
    assert.equal(clearExpiredCalls, 0)
    assert.equal(syncRuntimeCalls, 0)
    assert.equal(asyncListSnapCalls, 1)
    assert.equal(snapshotAsyncCalls, 1)
    assert.equal(stickyStatsCalls, 1)
    assert.equal(syncTotalsCalls, 0)
    assert.equal(syncWindowCalls, 0)
    assert.equal(res1.data.routing.sticky_sessions, 9)
    assert.equal(res1.data.db_totals.requests, 12)
    assert.equal(res1.data.ops.requests, 5)
    assert.equal(res1.data.ops.duration.p95_ms, 220)
    assert.equal(res1.data.ops.ttft.p95_ms, 55)
    assert.equal(res1.data.ops.sticky.hits, 4)

    // Raw pgPool queries must never emit SQLite-only IFNULL() (PG throws "function ifnull(...) does not exist")
    for (const { sql } of pgQueries) {
      assert.doesNotMatch(sql, /\bIFNULL\s*\(/i, `raw pgPool SQL must not contain IFNULL(): ${sql}`)
    }
    assert.ok(
      pgQueries.some(({ sql }) => /COALESCE\(error_code/i.test(sql)),
      'windowStatsAsync ingress_hits query must convert IFNULL to PostgreSQL COALESCE()',
    )

    // Second call within SWR window reuses cached totalsAsync & windowStatsAsync with 0 new PG queries
    const beforeQueries = pgQueries.length
    const t2 = await reqLog.totalsAsync()
    const w2 = await reqLog.windowStatsAsync({ since: new Date(Date.now() - 3600_000).toISOString() })
    assert.equal(t2.requests, 12)
    assert.equal(w2.requests, 5)
    assert.equal(pgQueries.length, beforeQueries, 'SWR cache must serve repeated totals/windowStats with 0 PG queries')
  } finally {
    try {
      db.close()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('dashboard-aggregator incremental pass pushes UTC .000Z floor without affected CTE, writes new metric cols, aligns actual_cost, and supports resetWatermarkBefore', async () => {
  const executed = []
  let activeQueries = 0
  let maxConcurrentOnClient = 0
  const fakePool = {
    async connect() {
      return {
        async query(sql, params = []) {
          activeQueries += 1
          if (activeQueries > maxConcurrentOnClient) maxConcurrentOnClient = activeQueries
          const text = String(sql)
          executed.push({ sql: text, params })
          await new Promise((r) => setTimeout(r, 2))
          activeQueries -= 1
          if (/pg_try_advisory_lock/.test(text)) return { rows: [{ locked: true }] }
          if (/SELECT last_aggregated_at/.test(text)) {
            return { rows: [{ last_aggregated_at: '2026-06-15T14:37:12.456Z', last_aggregated_id: 'log-1' }] }
          }
          if (/ORDER BY created_at DESC, id DESC LIMIT 1/.test(text)) {
            return { rows: [{ created_at: '2026-06-15T15:02:00.001Z', id: 'log-2' }] }
          }
          return { rows: [], rowCount: 1 }
        },
        release() {},
      }
    },
    async query(sql, params = []) {
      executed.push({ sql: String(sql), params })
      return { rows: [], rowCount: 1 }
    },
  }

  const res = await runDashboardAggregation(fakePool, {
    cacheRuntime: { dashboard: { invalidateNamespaces: async () => {} } },
  })
  assert.equal(res.skipped, false)
  assert.equal(
    maxConcurrentOnClient,
    1,
    'single PG client must execute outbox pruning sequentially, not via Promise.all',
  )

  const hourlyInsert = executed.find((q) => q.sql.includes('INSERT INTO usage_dashboard_hourly ('))
  const dailyInsert = executed.find((q) => q.sql.includes('INSERT INTO usage_dashboard_daily ('))
  const modelInsert = executed.find((q) => q.sql.includes('INSERT INTO usage_dashboard_hourly_models ('))
  assert.ok(hourlyInsert && dailyInsert && modelInsert)

  // 14:37:12.456Z - 2h = 12:37:12.456Z -> floored to 12:00:00.000Z (hour) and 00:00:00.000Z (day)
  assert.deepEqual(hourlyInsert.params, ['2026-06-15T12:00:00.000Z'])
  assert.deepEqual(modelInsert.params, ['2026-06-15T12:00:00.000Z'])
  assert.deepEqual(dailyInsert.params, ['2026-06-15T00:00:00.000Z'])

  for (const q of [hourlyInsert, dailyInsert, modelInsert]) {
    assert.doesNotMatch(q.sql, /\bWITH\s+affected\b/i, 'must eliminate affected CTE full-table scan')
    assert.doesNotMatch(q.sql, /to_char\(/i, 'must not use to_char(...Z) which drops :00:00.xxxZ rows')
    assert.match(q.sql, /WHERE u\.created_at >= \$1/)
    assert.match(q.sql, /cache_creation_5m_tokens/)
    assert.match(q.sql, /cache_creation_1h_tokens/)
    assert.match(q.sql, /total_ttft_ms/)
    assert.match(q.sql, /ttft_count/)
    assert.match(q.sql, /COALESCE\(SUM\(u\.actual_cost\), 0\)/)
    assert.doesNotMatch(q.sql, /COALESCE\(u\.actual_cost,\s*u\.total_cost\)/)
  }
  assert.match(modelInsert.sql, /total_duration_ms/)
  assert.match(modelInsert.sql, /duration_count/)

  // Step 6 watermark advance must use CAS matching the pre-read watermark so concurrent external resets are never clobbered
  const wmUpdate = executed.find((q) => q.sql.includes('UPDATE usage_dashboard_aggregation_watermark'))
  assert.ok(wmUpdate, 'aggregator must advance watermark')
  assert.match(wmUpdate.sql, /AND last_aggregated_at = \$3\s+AND last_aggregated_id = \$4/)
  assert.deepEqual(wmUpdate.params, ['2026-06-15T15:02:00.001Z', 'log-2', '2026-06-15T14:37:12.456Z', 'log-1'])

  // resetWatermarkBefore acquires pg_advisory_xact_lock and rewinds watermark only when current watermark is later
  executed.length = 0
  const rw1 = await resetWatermarkBefore(fakePool, '2026-06-10T05:30:00.000Z')
  assert.deepEqual(rw1, { reset: true, watermark: '2026-06-10T05:30:00.000Z' })
  assert.ok(
    executed.some((q) => /pg_advisory_xact_lock/.test(q.sql)),
    'resetWatermarkBefore must serialize via pg_advisory_xact_lock',
  )
  const rw1Update = executed.find((q) => q.sql.includes('UPDATE usage_dashboard_aggregation_watermark'))
  assert.ok(rw1Update)
  assert.match(rw1Update.sql, /last_aggregated_at > \$1/)
  assert.deepEqual(rw1Update.params, ['2026-06-10T05:30:00.000Z'])

  // Invalid non-empty timestamp must NOT fall through to clearing the watermark
  executed.length = 0
  const rwInvalid = await resetWatermarkBefore(fakePool, 'not-a-date')
  assert.deepEqual(rwInvalid, { reset: false, watermark: '' })
  assert.equal(executed.length, 0, 'invalid date input must not touch watermark table')

  executed.length = 0
  const rw2 = await resetWatermarkBefore(fakePool, null)
  assert.deepEqual(rw2, { reset: true, watermark: '' })
  const rw2Update = executed.find((q) => q.sql.includes('UPDATE usage_dashboard_aggregation_watermark'))
  assert.ok(rw2Update)
  assert.match(rw2Update.sql, /SET last_aggregated_at = ''/)
})

test('SettingsRepo caches primary DB reads via EntityCache, invalidates on set/remove, and isolates non-primary DBs', () => {
  const dirMain = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-settings-main-'))
  const dirIso = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-settings-iso-'))
  openDatabase({ dataDir: dirMain })
  const isoDb = createDatabase({ dbPath: path.join(dirIso, 'iso.db') })
  try {
    const mainRepo = new SettingsRepo()
    const isoRepo = new SettingsRepo(isoDb)
    mainRepo.set('panel_theme', { mode: 'dark' })
    isoRepo.set('panel_theme', { mode: 'light' })

    let mainSelects = 0
    const origGet = mainRepo._get.get.bind(mainRepo._get)
    mainRepo._get.get = (...args) => {
      mainSelects += 1
      return origGet(...args)
    }

    const first = mainRepo.get('panel_theme')
    assert.deepEqual(first, { mode: 'dark' })
    first.mode = 'mutated-by-caller'
    // Second read hits EntityCache L1 (0 DB calls) and returns an unmutated clone
    assert.deepEqual(mainRepo.get('panel_theme'), { mode: 'dark' })
    assert.equal(mainSelects, 1)

    // Isolated DB must never read the primary DB's global EntityCache entry
    assert.deepEqual(isoRepo.get('panel_theme'), { mode: 'light' })

    // set() invalidates L1 immediately
    mainRepo.set('panel_theme', { mode: 'system' })
    assert.deepEqual(mainRepo.get('panel_theme'), { mode: 'system' })
    assert.equal(mainSelects, 2)

    // remove() invalidates L1 immediately and respects per-call fallback
    mainRepo.remove('panel_theme')
    assert.deepEqual(mainRepo.get('panel_theme', { mode: 'fallback-a' }), { mode: 'fallback-a' })
    assert.deepEqual(mainRepo.get('panel_theme', { mode: 'fallback-b' }), { mode: 'fallback-b' })
  } finally {
    isoDb.close()
    closeDatabase()
    fs.rmSync(dirMain, { recursive: true, force: true })
    fs.rmSync(dirIso, { recursive: true, force: true })
  }
})

test('panel-routes invalidation matrix clears stats on VM/key/gemini writes, ignores non-ID VM segments, and shares dashboard/usage cache across roles', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-inv-'))
  fs.mkdirSync(path.join(dir, 'vms'), { recursive: true })
  openDatabase({ dataDir: path.join(dir, 'data') })
  const cache = getCacheRuntime()
  const invalidatedNs = []
  const clearedVmOwnerIds = []
  let clearedAllVmOwners = 0
  const origInvNs = cache.dashboard.invalidateNamespaces.bind(cache.dashboard)
  const origInvVm = cache.entity.invalidateVmOwner.bind(cache.entity)
  const origInvVms = cache.entity.invalidateVmOwners.bind(cache.entity)
  cache.dashboard.invalidateNamespaces = async (ns) => {
    invalidatedNs.push([...ns])
    return origInvNs(ns)
  }
  cache.entity.invalidateVmOwner = async (id) => {
    clearedVmOwnerIds.push(id)
    return origInvVm(id)
  }
  cache.entity.invalidateVmOwners = async () => {
    clearedAllVmOwners += 1
    return origInvVms()
  }

  let dashboardBuilds = 0
  let usageBuilds = 0
  const origBuildDashboard = panel.buildDashboard
  const origBuildUsageAsync = panel.buildUsageAsync
  try {
    const keyStore = new ApiKeyStore({ dataDir: path.join(dir, 'data') })
    const handle = createPanelHandler({
      cfg: { paths: { project: dir }, limits: { max_body_bytes: 1024 * 1024 } },
      requireAuth(req) {
        req.panelRole = req._testAuth?.role || 'admin'
        req.panelUser = req.panelRole === 'super' ? 'superop' : 'admin'
        req.panelUserId = req._testAuth?.userId || 'u-admin'
        if (req.panelRole === 'admin') req.apiKeyKind = 'master'
        return true
      },
      readBody: async (req) => readBody(req, 64 * 1024).catch(() => ({})),
      json(res, status, body) {
        res.statusCode = status
        res.body = body
        return true
      },
      geminiPanel: async (_req, res) => {
        res.statusCode = 200
        res.body = { ok: true }
        return true
      },
      apiKeyStore: keyStore,
      accountQuota: { snapshot: () => ({ accounts: [] }) },
      stickyRouter: { stats: () => ({}) },
      routingConfig: {},
      stats: { snapshot: () => ({}) },
      requestLog: {
        repo: { db: null, invalidateBillingCache() {} },
        snapshot: () => ({}),
      },
      proxyPool: { list: () => [] },
    })

    // 1. Non-ID VM segment (`reconcile-fingerprints`) must clear all VM owners and include 'stats'
    const resNonId = makeRes()
    await handle(
      makeReq('POST', '/api/panel/vms/reconcile-fingerprints'),
      resNonId,
      new URL('http://localhost/api/panel/vms/reconcile-fingerprints'),
    )
    assert.equal(resNonId.statusCode, 200)
    assert.ok(
      invalidatedNs.some((ns) => ns.includes('stats')),
      'VM mutation must invalidate stats',
    )
    assert.equal(
      clearedVmOwnerIds.includes('reconcile-fingerprints'),
      false,
      'non-ID segment must not be passed to invalidateVmOwner',
    )
    assert.ok(clearedAllVmOwners >= 1, 'non-ID VM mutation must clear all VM owners')

    // 2. Gemini mutation branch must invalidate stats, overview, filter-options, and all VM owners
    invalidatedNs.length = 0
    clearedAllVmOwners = 0
    const resGemini = makeRes()
    await handle(
      makeReq('PATCH', '/api/panel/gemini/config', { body: { telemetry_enabled: false } }),
      resGemini,
      new URL('http://localhost/api/panel/gemini/config'),
    )
    assert.equal(resGemini.statusCode, 200)
    assert.ok(
      invalidatedNs.some((ns) => ns.includes('stats') && ns.includes('overview') && ns.includes('filter-options')),
      'gemini mutation must invalidate stats, overview, and filter-options',
    )
    assert.ok(clearedAllVmOwners >= 1, 'gemini mutation must clear VM owner cache')

    // 3. API Key mutation must invalidate stats
    invalidatedNs.length = 0
    const resKeyCreate = makeRes()
    await handle(
      makeReq('POST', '/api/panel/api-keys', { body: { name: 'test-k' } }),
      resKeyCreate,
      new URL('http://localhost/api/panel/api-keys'),
    )
    assert.equal(resKeyCreate.statusCode, 201)
    assert.ok(
      invalidatedNs.some((ns) => ns.includes('stats')),
      'API key mutation must invalidate stats',
    )

    // 4. Dashboard & Usage SWR keys omit `role` so admin and super share the same cached snapshot
    const keySpy = []
    const origSWR = cache.dashboard.getOrSetSWR.bind(cache.dashboard)
    cache.dashboard.getOrSetSWR = async (ns, keyObj, loader, opts) => {
      keySpy.push({ ns, keyObj })
      if (keyObj?.ep === 'dashboard') {
        dashboardBuilds += 1
        return { ok: true, data: { summary: {} } }
      }
      if (keyObj?.ep === 'usage') {
        usageBuilds += 1
        return { ok: true, data: { totals: {} } }
      }
      return origSWR(ns, keyObj, loader, opts)
    }
    try {
      await handle(
        makeReq('GET', '/api/panel/dashboard', { auth: { role: 'admin' } }),
        makeRes(),
        new URL('http://localhost/api/panel/dashboard'),
      )
      await handle(
        makeReq('GET', '/api/panel/dashboard', { auth: { role: 'super' } }),
        makeRes(),
        new URL('http://localhost/api/panel/dashboard'),
      )
      await handle(
        makeReq('GET', '/api/panel/usage', { auth: { role: 'admin' } }),
        makeRes(),
        new URL('http://localhost/api/panel/usage'),
      )
      await handle(
        makeReq('GET', '/api/panel/usage', { auth: { role: 'super' } }),
        makeRes(),
        new URL('http://localhost/api/panel/usage'),
      )
      const dashKeys = keySpy.filter((e) => e.keyObj?.ep === 'dashboard')
      const usageKeys = keySpy.filter((e) => e.keyObj?.ep === 'usage')
      assert.equal(dashKeys.length, 2)
      assert.equal(usageKeys.length, 2)
      assert.equal('role' in dashKeys[0].keyObj, false, 'dashboard cache key must omit role')
      assert.equal('role' in usageKeys[0].keyObj, false, 'usage cache key must omit role')
      assert.deepEqual(dashKeys[0].keyObj, dashKeys[1].keyObj)
      assert.deepEqual(usageKeys[0].keyObj, usageKeys[1].keyObj)
      assert.equal(dashboardBuilds, 2)
      assert.equal(usageBuilds, 2)
    } finally {
      cache.dashboard.getOrSetSWR = origSWR
    }
  } finally {
    void origBuildDashboard
    void origBuildUsageAsync
    cache.dashboard.invalidateNamespaces = origInvNs
    cache.entity.invalidateVmOwner = origInvVm
    cache.entity.invalidateVmOwners = origInvVms
    closeDatabase()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
