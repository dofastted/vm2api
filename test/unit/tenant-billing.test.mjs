import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { EventEmitter } from 'node:events'
import { getCacheRuntime, initCacheRuntime } from '../../src/lib/cache/index.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { StatisticsRepo } from '../../src/lib/db/repos/statistics-repo.mjs'
import { RedeemCodesRepo } from '../../src/lib/db/repos/redeem-codes-repo.mjs'
import { UsersRepo } from '../../src/lib/db/repos/users-repo.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'

async function tmpRepo(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-billing-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'tenant_billing' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return { dir, db: testDb.db, testDb, logs: new UsageLogsRepo(testDb.db, { pgPool: testDb.pgPool }) }
}

function row(partial) {
  return {
    id: partial.id,
    request_id: partial.request_id,
    created_at: partial.created_at || new Date().toISOString(),
    status: partial.status ?? 200,
    input_tokens: partial.input_tokens ?? 10,
    output_tokens: partial.output_tokens ?? 5,
    total_cost: partial.total_cost ?? 0.2,
    actual_cost: partial.actual_cost ?? 0.2,
    vm_id: partial.vm_id || null,
    api_key_id: partial.api_key_id || null,
    user_id: partial.user_id || null,
  }
}

test('ownerBilling and query hide other tenants', async (t) => {
  const { logs, db } = await tmpRepo(t)
  db.prepare(
    "INSERT INTO vms (id, name, vm_json, owner_user_id, origin) VALUES ('vm-a','a','{}','user-a','user_created')",
  ).run()
  db.prepare(
    "INSERT INTO vms (id, name, vm_json, owner_user_id, origin) VALUES ('vm-b','b','{}','user-b','user_created')",
  ).run()
  logs.insertSummary(
    row({ id: 'l1', request_id: 'r1', vm_id: 'vm-a', user_id: 'user-a', total_cost: 1, actual_cost: 1 }),
  )
  logs.insertSummary(
    row({ id: 'l2', request_id: 'r2', vm_id: 'vm-b', user_id: 'user-b', total_cost: 9, actual_cost: 9, status: 500 }),
  )

  const billed = logs.ownerBilling({ ownerUserId: 'user-a', groupBy: 'vm' })
  assert.equal(billed.totals.requests, 1)
  assert.equal(billed.items.length, 1)
  assert.equal(billed.items[0].vm_id, 'vm-a')
  assert.equal(billed.items[0].cost_usd, 1)
  assert.equal(billed.items[0].official_cost_usd, 1)

  const listed = logs.query({ owner_user_id: 'user-a' })
  assert.equal(listed.total, 1)
  assert.equal(listed.items[0].request_id, 'r1')

  assert.equal(logs.belongsToOwner('r1', 'user-a'), true)
  assert.equal(logs.belongsToOwner('r2', 'user-a'), false)
})

test('ownerBilling exposes official cost next to rate-multiplied cost', async (t) => {
  const { logs } = await tmpRepo(t)
  logs.insertSummary(row({ id: 'm1', request_id: 'rm1', vm_id: 'vm-x', total_cost: 1, actual_cost: 2 }))
  const billed = logs.ownerBilling({ groupBy: 'vm' })
  assert.equal(billed.totals.cost_usd, 2)
  assert.equal(billed.totals.official_cost_usd, 1)
  assert.equal(billed.items[0].cost_usd, 2)
  assert.equal(billed.items[0].official_cost_usd, 1)
})

test('billingStats and billingStatsAsync push aligned windows and healthBuckets into SQL on PG18 without raw event scans', async (t) => {
  const { logs, db } = await tmpRepo(t)
  const now = Date.parse('2026-11-20T12:00:00.000Z')
  const H = 3600_000
  const DAY = 24 * H
  const at = (ms) => new Date(now - ms).toISOString()

  const insert = (id, partial) =>
    logs.insertSummary({
      id,
      request_id: `req-${id}`,
      created_at: partial.created_at,
      status: partial.status ?? 200,
      vm_id: partial.vm_id ?? 'vm-a',
      account_id: partial.account_id ?? 'acc-1',
      input_tokens: partial.input_tokens ?? 0,
      output_tokens: partial.output_tokens ?? 0,
      cache_read_tokens: partial.cache_read_tokens ?? 0,
      cache_creation_tokens: partial.cache_creation_tokens ?? 0,
      total_cost: partial.total_cost ?? 0,
      actual_cost: partial.actual_cost ?? partial.total_cost ?? 0,
      pricing_model: partial.pricing_model ?? 'claude-sonnet-4',
      upstream_model: partial.upstream_model ?? null,
      model: partial.model ?? null,
      error_code: partial.error_code ?? null,
    })

  // Exact 5h boundary (inside), 1ms before 5h boundary (outside 5h, inside 7d),
  // negative cost clamping, unpriced with/without tokens, Fable inside/outside 7d_oi,
  // and 24h health error slot.
  insert('b1', { created_at: at(4 * H), input_tokens: 10, total_cost: 0.01 })
  insert('b2', { created_at: at(4 * H + 1), input_tokens: 20, total_cost: 0.02 })
  insert('b3', { created_at: at(H), input_tokens: 7, total_cost: -5 })
  insert('b4', { created_at: at(2 * H), input_tokens: 5, pricing_model: 'unpriced' })
  insert('b5', { created_at: at(3 * H), input_tokens: 0, pricing_model: 'unpriced' })
  insert('b6', { created_at: at(2 * DAY), input_tokens: 100, total_cost: 0.5, upstream_model: 'claude-fable-5-2' })
  insert('b7', { created_at: at(4 * DAY + 1), input_tokens: 1000, total_cost: 9, upstream_model: 'claude-fable-5-2' })
  insert('b8', { created_at: at(10 * 60_000), status: 500, error_code: 'api_error', input_tokens: 0, total_cost: 0 })
  // Unparseable timestamp must not land in aligned windows or healthBuckets.
  db.prepare(
    `INSERT INTO usage_logs (id, request_id, created_at, account_id, vm_id, status, input_tokens, total_cost)
     VALUES ('log_bad', 'req-bad', 'not-a-date', 'acc-1', 'vm-a', 200, 999, 7)`,
  ).run()

  const accountWindows = [
    {
      account_id: 'acc-1',
      vm_id: 'vm-a',
      reset_5h: new Date(now + H).toISOString(),
      reset_7d: new Date(now + 2 * DAY).toISOString(),
      reset_7d_oi: new Date(now + 3 * DAY).toISOString(),
    },
    { account_id: 'acc-2', vm_id: 'vm-b', reset_5h: new Date(now + H).toISOString() },
  ]

  const executedSql = []
  const origReadRowsAsync = logs._readRowsAsync.bind(logs)
  logs._readRowsAsync = async (sql, params = []) => {
    executedSql.push(String(sql))
    return origReadRowsAsync(sql, params)
  }

  const syncStats = logs.billingStats({ now, accountWindows })
  const asyncStats = await logs.billingStatsAsync({ now, accountWindows })

  const usageLogQueries = executedSql.filter((s) => /\bFROM\s+usage_logs\b/i.test(s))
  assert.equal(usageLogQueries.length, 2, 'aligned billingStatsAsync must run only 1 rollup + 1 grouped health query')
  assert.ok(
    usageLogQueries.every((s) => /\bGROUP BY\b/i.test(s)),
    'every usage_logs query in billingStatsAsync must aggregate in SQL (zero raw event streaming)',
  )
  assert.ok(
    usageLogQueries.some(
      (s) => /EXTRACT\(EPOCH FROM created_at::timestamptz\)/i.test(s) && /GROUP BY 1, 2, 3/i.test(s),
    ),
    'PG18 healthBuckets must bucket 30m slots directly in SQL',
  )

  for (const stats of [syncStats, asyncStats]) {
    const acc = stats.accounts.find((a) => a.account_id === 'acc-1')
    assert.ok(acc)
    assert.deepEqual(
      {
        requests: acc.window_5h.requests,
        prompt_tokens: acc.window_5h.prompt_tokens,
        total_cost: acc.window_5h.total_cost,
        unpriced: acc.window_5h.unpriced,
      },
      { requests: 5, prompt_tokens: 22, total_cost: 0.01, unpriced: 1 },
    )
    assert.deepEqual(
      {
        requests: acc.window_7d.requests,
        prompt_tokens: acc.window_7d.prompt_tokens,
        total_cost: acc.window_7d.total_cost,
      },
      { requests: 8, prompt_tokens: 1142, total_cost: 9.53 },
    )
    assert.deepEqual(acc.window_fable, {
      cost: 0.5,
      tokens: 100,
      requests: 1,
      unpriced: 0,
      start: new Date(now - 4 * DAY).toISOString(),
    })
    assert.equal(acc.health_24h.length, 48)
    assert.deepEqual(acc.health_24h[47], [0, 1], 'recent 500 error lands in slot 47')
    assert.equal(
      acc.health_24h.reduce((sum, [ok, err]) => sum + ok + err, 0),
      6,
      '24h health counts 5 successes + 1 error and excludes >24h and unparseable rows',
    )
    assert.equal(
      stats.accounts.find((a) => a.account_id === 'acc-2'),
      undefined,
    )
  }
})

test('billingStatsAsync isolates cache from routine panel mutations and coalesces concurrent bypass refreshes', async (t) => {
  const { logs } = await tmpRepo(t)
  logs.insertSummary(row({ id: 'c1', request_id: 'rc1', vm_id: 'vm-a', total_cost: 1.5, actual_cost: 1.5 }))

  const redisUrl = String(process.env.VM2API_TEST_REDIS_URL || '').trim()
  await initCacheRuntime({
    redisConfig: redisUrl ? { enabled: true, url: redisUrl } : { enabled: false },
    cacheConfig: { enabled: true, defaultTtlMs: 15_000, dashboardTtlMs: 15_000 },
  })
  const cacheRt = getCacheRuntime()
  t.after(async () => {
    await cacheRt.client?.close?.().catch?.(() => {})
  })
  await cacheRt.invalidateAllCaches({ broadcast: false })

  let computes = 0
  const origCompute = logs._computeBillingStatsAsync.bind(logs)
  logs._computeBillingStatsAsync = async (opts) => {
    computes += 1
    await new Promise((r) => setTimeout(r, 20))
    return origCompute(opts)
  }

  const first = await logs.billingStatsAsync()
  assert.equal(computes, 1)
  assert.equal(first.total.requests, 1)

  // Routine metadata/counter mutations on accounts/settings/credential_lifecycles/vms/proxies
  // invalidate `panel`, but must NOT evict `billing-stats`.
  cacheRt.onDbTablesMutated(['accounts', 'settings', 'credential_lifecycles', 'vms', 'proxies'])
  await new Promise((r) => setTimeout(r, 15))
  const second = await logs.billingStatsAsync()
  assert.equal(computes, 1, 'routine panel table mutations must not evict billing-stats cache')
  assert.equal(second.total.requests, 1)

  // Explicit billing invalidation (e.g., reprice/prune) MUST evict `billing-stats`.
  logs.invalidateBillingCache()
  await new Promise((r) => setTimeout(r, 15))
  await logs.billingStatsAsync()
  assert.equal(computes, 2, 'invalidateBillingCache must evict billing-stats cache')

  // Concurrent ?refresh=1 (bypass=true) polls must still coalesce via in-process singleflight.
  const [b1, b2, b3] = await Promise.all([
    logs.billingStatsAsync({ bypass: true }),
    logs.billingStatsAsync({ bypass: true }),
    logs.billingStatsAsync({ bypass: true }),
  ])
  assert.equal(computes, 3, 'concurrent bypass=true refreshes must coalesce into a single computation')
  assert.equal(b1.total.requests, 1)
  assert.equal(b2.total.requests, 1)
  assert.equal(b3.total.requests, 1)
})

test('billingRollupQuery avoids PG18 JIT explosion at 120 aligned windows and preserves exact-match null fable priority', async (t) => {
  const { logs, testDb } = await tmpRepo(t)
  const now = Date.UTC(2026, 11, 7, 12, 0, 0)
  const HOUR = 3_600_000
  const DAY = 86_400_000
  const nowIso = new Date(now).toISOString()

  // Seed 10,000 rows across 120 accounts + 1 exact-match row whose reset_7d_oi is NULL
  // while another window for the same account_id has reset_7d_oi set (must NOT leak across priority levels).
  await testDb.pgPool.query(
    `
    INSERT INTO usage_logs (
      id, created_at, vm_id, account_id, final_account_id, usage_account_id,
      model, upstream_model, pricing_model, status,
      input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
      input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost
    )
    SELECT
      'jit-' || g,
      to_char((($1::timestamptz) - ((g % 10080) || ' minutes')::interval) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
      'vm-' || (g % 120),
      'acct-' || (g % 120),
      'acct-' || (g % 120),
      'acct-' || (g % 120),
      CASE WHEN g % 7 = 0 THEN 'claude-fable-4' ELSE 'claude-sonnet-4-6' END,
      CASE WHEN g % 7 = 0 THEN 'claude-fable-4' ELSE 'claude-sonnet-4-6' END,
      'claude-sonnet-4-6',
      200,
      100, 50, 200, 10,
      0.01, 0.01, 0.005, 0.005, 0.03
    FROM generate_series(1, 10000) AS g
    `,
    [nowIso],
  )
  await testDb.pgPool.query('ANALYZE usage_logs')

  const accountWindows = [
    // Exact match for (acct-0, vm-0) with reset_7d_oi = null must win over the second entry for acct-0.
    {
      account_id: 'acct-0',
      vm_id: 'vm-0',
      reset_5h: new Date(now + 2 * HOUR).toISOString(),
      reset_7d: new Date(now + 3 * DAY).toISOString(),
      reset_7d_oi: null,
    },
    {
      account_id: 'acct-0',
      vm_id: 'vm-other',
      reset_5h: new Date(now + 4 * HOUR).toISOString(),
      reset_7d: new Date(now + 6 * DAY).toISOString(),
      reset_7d_oi: new Date(now + 2 * DAY).toISOString(),
    },
    ...Array.from({ length: 119 }, (_, idx) => {
      const i = idx + 1
      return {
        account_id: `acct-${i}`,
        vm_id: `vm-${i}`,
        reset_5h: new Date(now + ((i % 4) + 1) * HOUR).toISOString(),
        reset_7d: new Date(now + ((i % 6) + 1) * DAY).toISOString(),
        reset_7d_oi: i % 3 === 0 ? new Date(now + 2 * DAY).toISOString() : null,
      }
    }),
  ]

  const todayStart = new Date(now - 12 * HOUR).toISOString()
  const fiveHStart = new Date(now - 5 * HOUR).toISOString()
  const sevenDStart = new Date(now - 7 * DAY).toISOString()
  const rollup = logs._billingRollupQuery({ accountWindows, todayStart, fiveHStart, sevenDStart, now })

  assert.match(rollup.sql, /\bwin_exact\b[\s\S]*\bAS MATERIALIZED\b/)
  assert.match(rollup.sql, /\bscoped AS MATERIALIZED\b/)
  assert.doesNotMatch(rollup.sql, /WHEN account_id = \?/, 'must not emit per-account CASE WHEN chains')

  let pIdx = 0
  const pgSql = rollup.sql.replace(/\?/g, () => `$${++pIdx}`)
  const client = await testDb.pgPool.connect()
  try {
    await client.query('BEGIN')
    await client.query('SET LOCAL jit = on')
    const t0 = performance.now()
    const exp = await client.query(`EXPLAIN (ANALYZE) ${pgSql}`, rollup.params)
    const elapsedMs = performance.now() - t0
    await client.query('COMMIT')
    const planText = exp.rows.map((r) => r['QUERY PLAN']).join('\n')
    assert.ok(elapsedMs < 3000, `expected <3000ms under PG18 jit=on with 120 windows, got ${elapsedMs.toFixed(1)}ms`)
    assert.doesNotMatch(
      planText,
      /Optimization [1-9]\d{3,}\./,
      `unexpected multi-second JIT optimization:\n${planText}`,
    )
  } finally {
    client.release()
  }

  const stats = await logs.billingStatsAsync({ accountWindows, now, bypass: true })
  const syncStats = logs.billingStats({ accountWindows, now })
  assert.deepEqual(stats.total, syncStats.total)
  assert.deepEqual(stats.today, syncStats.today)
  const acct0 = stats.accounts.find((a) => a.account_id === 'acct-0' && a.vm_id === 'vm-0')
  assert.ok(acct0, 'acct-0/vm-0 must be present')
  assert.equal(acct0.window_fable, null, 'exact window with reset_7d_oi=null must not inherit fallback reset_7d_oi')

  const acct3 = stats.accounts.find((a) => a.account_id === 'acct-3' && a.vm_id === 'vm-3')
  assert.ok(
    acct3?.window_fable && acct3.window_fable.requests > 0,
    'acct-3 custom reset_7d_oi fable bucket must populate',
  )
  assert.deepEqual(
    acct3.window_fable,
    syncStats.accounts.find((a) => a.account_id === 'acct-3' && a.vm_id === 'vm-3')?.window_fable,
  )
})

test('Gemini bare and canonical vm_id rows merge on PG18 across billing, stats, view, statistics, and panel routes', async (t) => {
  const { logs, db, testDb } = await tmpRepo(t)
  const nowIso = new Date().toISOString()
  db.prepare(
    "INSERT INTO users (id, email, username, password_hash) VALUES ('u-gem', 'gem@example.com', 'gemuser', 'x') ON CONFLICT (id) DO NOTHING",
  ).run()
  db.prepare(
    "INSERT INTO api_keys (id, name, key, user_id) VALUES ('k-gem', 'gem-key', 'sk-gem', 'u-gem') ON CONFLICT (id) DO NOTHING",
  ).run()
  db.prepare('INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at) VALUES (?, ?, ?)').run(
    'celly131417',
    'u-gem',
    nowIso,
  )
  db.prepare(
    'INSERT INTO slot_identities (slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)',
  ).run(
    'gemini:celly131417',
    'celly131417',
    'gemini',
    7,
    'g-07',
    'celly131417@gmail.com',
    'celly131417',
    1,
    nowIso,
    nowIso,
  )

  // Legacy Rust rows (bare vm_id without `gemini:` prefix) + canonical prefixed row with email account_id.
  // gemini-2.5-pro official price: $1.25/M input + $10/M output -> row1=$0.0125, row2=$0.00625, sum=$0.01875.
  const expectedCost = 0.01875
  const assertClose = (actual, expected, msg) =>
    assert.ok(Math.abs(Number(actual) - expected) < 1e-9, `${msg}: expected ${expected}, got ${actual}`)
  logs.insertSummary({
    id: 'gem-1',
    request_id: 'req-gem-1',
    created_at: nowIso,
    status: 200,
    vm_id: 'celly131417',
    account_id: 'celly131417',
    via: 'craggemini',
    model: 'gemini-2.5-pro',
    user_id: 'u-gem',
    api_key_id: 'k-gem',
    input_tokens: 2000,
    output_tokens: 1000,
    total_cost: 0.0125,
    actual_cost: 0.0125,
  })
  logs.insertSummary({
    id: 'gem-2',
    request_id: 'req-gem-2',
    created_at: nowIso,
    status: 200,
    vm_id: 'gemini:celly131417',
    account_id: 'gemini:email:celly131417@gmail.com',
    via: 'craggemini',
    model: 'gemini-2.5-pro',
    user_id: 'u-gem',
    api_key_id: 'k-gem',
    input_tokens: 1000,
    output_tokens: 500,
    total_cost: 0.00625,
    actual_cost: 0.00625,
  })
  logs.insertSummary({
    id: 'gem-3',
    request_id: 'req-gem-3',
    created_at: nowIso,
    status: 502,
    error_code: 'gemini_inference_failed',
    vm_id: 'celly131417',
    account_id: 'celly131417',
    via: 'craggemini',
    model: 'gemini-2.5-pro',
    user_id: 'u-gem',
    api_key_id: 'k-gem',
    input_tokens: 0,
    output_tokens: 0,
    total_cost: 0,
    actual_cost: 0,
  })

  // 1. ownerBilling merges bare + prefixed into one canonical `gemini:celly131417` row.
  const billed = logs.ownerBilling({ groupBy: 'vm' })
  assert.equal(billed.items.length, 1)
  assert.equal(billed.items[0].vm_id, 'gemini:celly131417')
  assert.equal(billed.items[0].requests, 3)
  assert.equal(billed.items[0].ok, 2)
  assert.equal(billed.items[0].fail, 1)
  assertClose(billed.items[0].cost_usd, expectedCost, 'ownerBilling cost_usd')

  // Tenant-scoped ownerBilling must also see custom Gemini env IDs without `gemini-` prefix.
  const tenantBilled = logs.ownerBilling({ ownerUserId: 'u-gem', groupBy: 'vm' })
  assert.equal(tenantBilled.items.length, 1)
  assert.equal(tenantBilled.items[0].requests, 3)

  // 2. billingStatsAsync & billingStats canonicalize vm_id to `gemini:celly131417`.
  const bsAsync = await logs.billingStatsAsync({ bypass: true })
  assert.ok(bsAsync.accounts.length >= 1)
  assert.ok(bsAsync.accounts.every((a) => a.vm_id === 'gemini:celly131417'))
  assert.equal(
    bsAsync.accounts.reduce((s, a) => s + Number(a.requests || 0), 0),
    3,
  )
  assertClose(
    bsAsync.accounts.reduce((s, a) => s + Number(a.total_cost || 0), 0),
    expectedCost,
    'billingStatsAsync total_cost',
  )

  // 3. vmUsageStats, costByModel, topErrors, healthBuckets, list all include bare historical rows.
  const vmStats = logs.vmUsageStats({ vmId: 'gemini:celly131417' })
  assert.equal(
    vmStats.history.reduce((s, d) => s + d.requests, 0),
    3,
  )
  assert.equal(
    vmStats.history.reduce((s, d) => s + d.errors, 0),
    1,
  )
  assertClose(
    vmStats.history.reduce((s, d) => s + Number(d.total_cost || 0), 0),
    expectedCost,
    'vmUsageStats cost',
  )
  const byModel = logs.costByModel({ vmId: 'gemini:celly131417' })
  assert.equal(byModel.length, 1)
  assert.equal(byModel[0].requests, 3)
  assertClose(byModel[0].total_cost, expectedCost, 'costByModel cost')
  const errs = logs.topErrors({ vmId: 'gemini:celly131417', since: new Date(Date.now() - 86_400_000).toISOString() })
  assert.equal(errs[0]?.code, 'gemini_inference_failed')
  assert.equal(errs[0]?.count, 1)
  const health = logs.healthBuckets({ vmId: 'gemini:celly131417', slots: 48, slotMin: 30 }).get('gemini:celly131417')
  assert.ok(Array.isArray(health))
  assert.equal(
    health.reduce((s, [ok]) => s + ok, 0),
    2,
  )
  assert.equal(
    health.reduce((s, [, er]) => s + er, 0),
    1,
  )
  const listed = logs.query({ vm_id: 'gemini:celly131417', limit: 20 })
  assert.equal(listed.items.length, 3)

  // 4. UsageLogsView resolves slot identity (`g-07`) for bare custom Gemini vm_id.
  const view = new UsageLogsView(db, { pgPool: testDb.pgPool })
  const batch = view.listBatch({ limit: 10 })
  const bareRow = batch.logs.find((r) => r.requestId === 'req-gem-1')
  assert.equal(bareRow?.vmCode, 'g-07')

  // 5. StatisticsRepo merges bare + prefixed Gemini rows under `gemini:celly131417`.
  const statsRepo = new StatisticsRepo(db, { pgPool: testDb.pgPool })
  const chart = statsRepo.statistics({ range: 'today', dimension: 'vm', owner_user_id: 'u-gem' })
  assert.deepEqual(
    chart.series.map((s) => s.id),
    ['gemini:celly131417'],
  )
  assert.equal(chart.totals.requests, 3)
  assertClose(chart.totals.cost, expectedCost, 'statistics totals.cost')

  // 6. Gemini panel endpoints (/api/panel/gemini, /health, /stats) return merged counts & cost.
  const envFixture = {
    id: 'celly131417',
    name: 'celly131417',
    proxy_id: 'px-01',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    models_discovered: true,
    models: ['gemini-2.5-pro'],
    account: { state: 'ok', email: 'celly131417@gmail.com', quotas: [], quota_groups: [], credits: [] },
  }
  const requestLogFacade = {
    repo: logs,
    billingStatsAsync: (opts) => logs.billingStatsAsync(opts),
    billingStats: (opts) => logs.billingStats(opts),
    healthBuckets: (opts) => logs.healthBuckets(opts),
    topErrors: (opts) => logs.topErrors(opts),
    vmUsageStats: (opts) => logs.vmUsageStats(opts),
    costByModel: (opts) => logs.costByModel(opts),
  }
  const handler = createGeminiPanelHandler({
    json: (res, status, payload) => {
      res.status = status
      res.body = payload
    },
    readBody: async () => ({}),
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-01', enabled: true, status: 'ok', owner_user_id: null }] }),
      getProxyByIdWithAuth: () => ({ url: 'socks5://192.0.2.10:1080' }),
    }),
    requestLog: requestLogFacade,
    billingReady: true,
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [envFixture] }
      if (op === 'get') return envFixture
      throw new Error(`unexpected host op: ${op}`)
    },
  })
  const callPanel = async (url) => {
    const req = new EventEmitter()
    req.method = 'GET'
    req.url = url
    req.headers = {}
    const res = { status: 0, body: null, setHeader() {} }
    await handler(req, res, new URL(url, 'http://127.0.0.1').pathname)
    return res
  }

  const listRes = await callPanel('/api/panel/gemini')
  assert.equal(listRes.status, 200)
  const env = listRes.body.data.environments[0]
  assert.equal(env.usage.requests, 3)
  assert.equal(env.usage.today_requests, 3)
  assert.equal(env.usage.window_7d_requests, 3)
  assert.equal(env.usage.window_7d_success, 2)
  assert.equal(env.usage.window_7d_errors, 1)
  assertClose(env.usage.total_cost, expectedCost, 'env.usage.total_cost')
  assert.equal(env.lifetime_usage.requests, 3)
  assertClose(env.lifetime_usage.cost, expectedCost, 'env.lifetime_usage.cost')

  const statsRes = await callPanel('/api/panel/gemini/environments/celly131417/stats')
  assert.equal(statsRes.status, 200)
  assert.equal(statsRes.body.data.billing.by_model[0].requests, 3)
  assertClose(statsRes.body.data.billing.by_model[0].total_cost, expectedCost, 'stats by_model cost')
  assert.equal(statsRes.body.data.billing.window_7d.requests, 3)

  const healthRes = await callPanel('/api/panel/gemini/environments/celly131417/health?range=24h')
  assert.equal(healthRes.status, 200)
  assert.equal(healthRes.body.data.top_errors[0]?.code, 'gemini_inference_failed')
  assert.equal(healthRes.body.data.top_errors[0]?.count, 1)
})

test('RedeemCodesRepo PG18 + sync: numeric BIGSERIAL IDs, atomic user credit rollback, fail-closed expiry, and FOR UPDATE concurrency', async (t) => {
  const { db, testDb } = await tmpRepo(t)
  const pgPool = testDb.pgPool
  const users = new UsersRepo(db, { pgPool })
  const repo = new RedeemCodesRepo(db, { pgPool })
  const syncRepo = new RedeemCodesRepo(db)

  const nowIso = new Date().toISOString()
  await users.insertAsync({
    id: 'u-active-1',
    username: 'redeem_alice',
    password_hash: 'h',
    role: 'user',
    balance: 10,
    created_at: nowIso,
    updated_at: nowIso,
  })
  await users.insertAsync({
    id: 'u-active-2',
    username: 'redeem_bob',
    password_hash: 'h',
    role: 'user',
    balance: 5,
    created_at: nowIso,
    updated_at: nowIso,
  })
  await users.insertAsync({
    id: 'u-deleted',
    username: 'redeem_ghost',
    password_hash: 'h',
    role: 'user',
    balance: 0,
    created_at: nowIso,
    updated_at: nowIso,
  })

  // Warm L1 cache for u-deleted, then soft-delete directly in PG to simulate cross-instance race.
  assert.equal((await users.getByIdAsync('u-deleted'))?.id, 'u-deleted')
  await pgPool.query('UPDATE users SET deleted_at = $1 WHERE id = $2', [nowIso, 'u-deleted'])

  // 1. Numeric BIGSERIAL id, whitespace code fallback, and safe non-integer removeAsync
  const created = await repo.createAsync({ value: 25.5, code: '   ', notes: 'promo' })
  assert.equal(typeof created.id, 'number')
  assert.match(created.code, /^kin-[0-9a-f]{24}$/)
  assert.equal(await repo.removeAsync('not-a-bigint'), false)
  assert.equal(await repo.removeAsync(-1), false)

  // 2. Soft-deleted / missing user rolls back without burning the redeem code
  const ghostAttempt = await repo.redeemAsync(created.code, 'u-deleted')
  assert.deepEqual(ghostAttempt, { ok: false, error: 'user_not_found' })
  assert.equal((await repo.getByCodeAsync(created.code))?.status, 'unused')

  const syncGhostAttempt = syncRepo.redeem(created.code, 'u-nonexistent')
  assert.deepEqual(syncGhostAttempt, { ok: false, error: 'user_not_found' })
  assert.equal(syncRepo.getByCode(created.code)?.status, 'unused')

  // 3. Malformed and elapsed expires_at fail closed without burning the code
  const malformedExp = await repo.createAsync({ value: 10, expires_at: 'not-a-valid-date' })
  assert.deepEqual(await repo.redeemAsync(malformedExp.code, 'u-active-1'), { ok: false, error: 'code_expired' })
  assert.equal((await repo.getByCodeAsync(malformedExp.code))?.status, 'unused')

  const pastExp = await repo.createAsync({ value: 10, expires_at: '2020-01-01T00:00:00.000Z' })
  assert.deepEqual(await repo.redeemAsync(pastExp.code, 'u-active-1'), { ok: false, error: 'code_expired' })

  // 4. Concurrent redeemAsync on the same voucher credits exactly once via FOR UPDATE
  const [r1, r2] = await Promise.all([
    repo.redeemAsync(created.code, 'u-active-1'),
    repo.redeemAsync(created.code, 'u-active-2'),
  ])
  const winners = [r1, r2].filter((r) => r.ok)
  const losers = [r1, r2].filter((r) => !r.ok)
  assert.equal(winners.length, 1)
  assert.equal(typeof winners[0].code.id, 'number')
  assert.deepEqual(losers, [{ ok: false, error: 'code_used' }])
  assert.equal(await repo.removeAsync(created.id), false, 'used voucher must stay in audit ledger')

  const b1 = (await users.getByIdAsync('u-active-1')).balance
  const b2 = (await users.getByIdAsync('u-active-2')).balance
  assert.ok(Math.abs(b1 + b2 - (10 + 5 + 25.5)) < 1e-6, `expected total balance 40.5, got ${b1 + b2}`)

  // 5. Sync redeem credits active user and returns numeric ID
  const syncVoucher = syncRepo.create({ value: 12, code: '  kin-custom-sync-1  ' })
  assert.equal(syncVoucher.code, 'kin-custom-sync-1')
  assert.equal(typeof syncVoucher.id, 'number')
  const syncRedeemed = syncRepo.redeem('  kin-custom-sync-1  ', 'u-active-1')
  assert.equal(syncRedeemed.ok, true)
  assert.equal(syncRedeemed.code.status, 'used')
  assert.equal(typeof syncRedeemed.code.id, 'number')
})
