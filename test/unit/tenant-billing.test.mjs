import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { getCacheRuntime, initCacheRuntime } from '../../src/lib/cache/index.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'

async function tmpRepo(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-billing-'))
  const testDb = await openTestDatabase({ dataDir: dir, prefix: 'tenant_billing' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return { dir, db: testDb.db, logs: new UsageLogsRepo(testDb.db) }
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
