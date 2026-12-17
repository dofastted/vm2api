import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { buildUsage, buildVmList, indexBillingAccounts, lookupBilling } from '../../src/lib/admin/panel-api.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { resolveRetentionUsageCutoff, runRetentionCleanupAsync } from '../../src/lib/db/pg/pg-log-writer.mjs'
import { resolveFullBackfillStartMs, runDashboardAggregation } from '../../src/lib/db/pg/dashboard-aggregator.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  HTTP_HEADERS_TIMEOUT_MS,
  HTTP_KEEP_ALIVE_TIMEOUT_MS,
  applyHttpServerTimeouts,
  handleHttpClientError,
} from '../../src/lib/http/respond.mjs'

test('billing index keeps UUID row when leftover vm-id account is empty', () => {
  const leftover = {
    account_id: 'vm-50',
    vm_id: 'vm-50',
    today_requests: 0,
    today_cache_read_tokens: 0,
    requests: 0,
    today_cost: 0,
  }
  const real = {
    account_id: '7667b68b-3351-4bc9-b06e-39d6795b3019',
    vm_id: 'vm-50',
    today_requests: 243,
    today_cache_read_tokens: 24757802,
    requests: 245,
    today_cost: 24.45,
  }
  const index = indexBillingAccounts({ accounts: [real, leftover] })
  const vm = { id: 'vm-50', account_uuid: real.account_id }
  const leftoverAcc = { account_id: 'vm-50', vm_id: 'vm-50' }
  assert.equal(lookupBilling(index, vm), real)
  assert.equal(lookupBilling(index, leftoverAcc), real)
  assert.equal(lookupBilling(index, { id: 'vm-50' }), real)
})

test('billing rows of an older account on a reused slot keep their own email', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-billing-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const billing = {
    accounts: [
      { account_id: 'old-uuid', vm_id: 'vm-02', total_cost: 9, email: 'old@example.com' },
      { account_id: 'new-uuid', vm_id: 'vm-02', total_cost: 1 },
      { vm_id: 'vm-03', total_cost: 1 },
    ],
  }
  const accountQuota = {
    snapshot: () => ({
      accounts: [
        { account_id: 'new-uuid', vm_id: 'vm-02', email: 'new@example.com' },
        { account_id: 'vm3-uuid', vm_id: 'vm-03', email: 'three@example.com' },
      ],
    }),
  }
  const usage = buildUsage({
    accountQuota,
    cfg: { paths: { project: root } },
    requestLog: { billingStats: () => billing },
  })
  const emails = usage.data.billing.accounts.map((row) => row.email)
  assert.deepEqual(emails, ['old@example.com', 'new@example.com', 'three@example.com'])
})

test('VM list separates current-account lifetime usage from older slot usage', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-billing-tokens-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-07.json'),
    JSON.stringify({ id: 'vm-07', claude: { has_access: true, account_uuid: 'current-account' } }),
  )
  fs.writeFileSync(path.join(root, 'vms', 'vm-08.json'), JSON.stringify({ id: 'vm-08' }))
  const listed = await buildVmList({
    cfg: { paths: { project: root } },
    accountQuota: { config: {}, snapshot: () => ({ accounts: [] }) },
    routingConfig: {},
    requestLog: {
      billingStats: () => ({
        lifetime_accounts: [
          { account_id: 'vm-07', total_cost: 800, total_tokens: 5000000 },
          { account_id: 'current-account', total_cost: 2, total_tokens: 9000 },
        ],
        accounts: [
          {
            account_id: 'vm-07',
            vm_id: 'vm-07',
            total_cost: 12.5,
            input_tokens: 1200,
            output_tokens: 300,
            cache_read_tokens: 90000,
            window_5h_tokens: 40,
            window_7d_tokens: 900,
            today: { input_tokens: 200, output_tokens: 300, cache_read_tokens: 9000, cache_creation_tokens: 500 },
          },
        ],
      }),
    },
  })
  const byId = Object.fromEntries(listed.data.items.map((vm) => [vm.id, vm]))
  assert.equal(byId['vm-07'].total_cost, 12.5)
  assert.equal(byId['vm-07'].total_tokens, 91500)
  assert.deepEqual(byId['vm-07'].lifetime_usage, { cost: 2, tokens: 9000 })
  assert.equal(byId['vm-07'].window_5h_tokens, 40)
  assert.equal(byId['vm-07'].window_7d_tokens, 900)
  // Claude input excludes cache; 今日 must count the cache buckets too (input + output alone was 500).
  assert.equal(byId['vm-07'].today_tokens, 10000)
  assert.equal(byId['vm-08'].total_tokens, 0)
  assert.deepEqual(byId['vm-08'].lifetime_usage, { cost: 0, tokens: 0 })
})

test('Codex lifetime billing prefers the current lifecycle and falls back to the OpenAI account key', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-lifetime-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  const id = 'vm-codex-01'
  fs.writeFileSync(
    path.join(root, 'vms', `${id}.json`),
    JSON.stringify({
      id,
      platform: 'openai',
      codex: { has_access: true, chatgpt_account_id: 'org-01' },
    }),
  )
  for (const [lifecycle, expected] of [
    [{ requests: 0 }, { cost: 20.5, tokens: 1000 }],
    [{ requests: 3 }, { cost: 20.5, tokens: 1000 }],
    [
      { requests: 10, total_cost: 0, total_tokens: 500 },
      { cost: 20.5, tokens: 1000 },
    ],
    [
      { requests: 108, total_cost: 8.49, total_tokens: 500, load_source: 'backfill' },
      { cost: 20.5, tokens: 1000 },
    ],
    [
      { requests: 108, total_cost: 8.49, total_tokens: 500, load_source: 'traffic_auto_open' },
      { cost: 20.5, tokens: 1000 },
    ],
    [
      { requests: 5, total_cost: 2.5, total_tokens: 180 },
      { cost: 2.5, tokens: 180, requests: 5 },
    ],
    [
      { requests: 20, total_cost: 30, total_tokens: 1500, load_source: 'backfill' },
      { cost: 30, tokens: 1500, requests: 20 },
    ],
  ]) {
    const listed = await buildVmList({
      cfg: { paths: { project: root } },
      accountQuota: { config: {}, snapshot: () => ({ accounts: [] }) },
      lifecycleTracker: { prefetchSlotLifecycleSummariesAsync: async () => new Map([[id, lifecycle]]) },
      requestLog: {
        billingStats: () => ({
          lifetime_accounts: [
            { account_id: 'openai:org-01', total_cost: 20.5, total_tokens: 1000 },
            { account_id: 'org-01', total_cost: 99, total_tokens: 9999 },
          ],
        }),
      },
    })
    assert.deepEqual(listed.data.items.find((vm) => vm.id === id).lifetime_usage, expected)
  }
})

test('PostgreSQL lifetime accounts combine archived and retained usage without assigning slot-only history', async (t) => {
  const pg = await openTestDatabase({ prefix: 'credential_lifetime' })
  t.after(() => pg.close())
  const now = Date.now()
  const at = new Date(now - 60_000).toISOString()
  const fixtures = [
    ['claude-account', 'vm-01', 'claude-account', null],
    ['openai:codex-account', 'vm-02', 'vm-02', 'openai:codex-account'],
    ['env-01', 'gemini:env-01', 'env-01', null],
    ['gemini:slot:env-01', 'gemini:env-01', 'gemini:env-01', 'gemini:slot:env-01'],
    ['gemini:credential', 'gemini:env-01', 'gemini:env-01', 'gemini:credential'],
  ]
  for (const [key, vmId, accountId, usageId] of [...fixtures, [null, 'vm-01', 'vm-01', null]]) {
    if (key) {
      await pg.pgPool.query('INSERT INTO account_lifetime_usage_archive VALUES ($1, 4, 40)', [key])
    }
    await pg.pgPool.query(
      `INSERT INTO usage_logs
        (id, created_at, vm_id, account_id, usage_account_id, status, pricing_model,
         total_cost, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens)
        VALUES ($1, $2, $3, $4, $5, 200, 'official', 2.5, 15, 5, 30, 10)`,
      [key || 'slot-only', at, vmId, accountId, usageId],
    )
  }
  const repo = new UsageLogsRepo(pg.db, { pgPool: pg.pgPool })
  const { lifetime_accounts: lifetime } = await repo.billingStatsAsync({ now })
  assert.deepEqual(
    new Map(lifetime.map((row) => [row.account_id, [row.total_cost, row.total_tokens]])),
    new Map(fixtures.map(([key]) => [key, [6.5, 100]])),
  )
})

test('usage rows of a deleted VM are not listed', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-usage-deleted-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', 'vm-02.json'), JSON.stringify({ id: 'vm-02' }))
  const usage = buildUsage({
    accountQuota: {
      snapshot: () => ({
        accounts: [
          { account_id: 'two-uuid', vm_id: 'vm-02', email: 'two@example.com', requests: 1 },
          { account_id: 'three-uuid', vm_id: 'vm-03', email: 'three@example.com', requests: 5 },
        ],
      }),
    },
    cfg: { paths: { project: root } },
    requestLog: {
      billingStats: () => ({ accounts: [{ account_id: 'three-uuid', vm_id: 'vm-03', total_cost: 3 }] }),
    },
  })
  assert.deepEqual(
    usage.data.accounts.map((a) => a.vm_id),
    ['vm-02'],
  )
  assert.equal(usage.data.totals.requests, 1)
  assert.equal(usage.data.billing.accounts[0].email, 'three@example.com')
})

test('GPT usage row without pool email takes slot email', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-gpt-usage-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-codex-01.json'),
    JSON.stringify({
      id: 'vm-codex-01',
      platform: 'openai',
      family: 'codex',
      codex_kernel: true,
      email: 'lemeryvorhees@gmail.com',
      codex: { email: 'lemeryvorhees@gmail.com' },
    }),
  )
  const usage = buildUsage({
    accountQuota: {
      snapshot: () => ({
        accounts: [{ account_id: 'vm-codex-01', vm_id: 'vm-codex-01', email: null }],
      }),
    },
    cfg: { paths: { project: root } },
    requestLog: {
      billingStats: () => ({
        accounts: [{ account_id: 'vm-codex-01', vm_id: 'vm-codex-01', total_cost: 139.87, today_cost: 24.86 }],
      }),
    },
  })
  const row = usage.data.accounts.find((a) => a.vm_id === 'vm-codex-01')
  assert.equal(row?.email, 'lemeryvorhees@gmail.com')
  assert.equal(row?.total_cost, 139.87)
})

test('HTTP server keep-alive timeouts stay strictly above HAProxy http-keep-alive and clientError silences idle ECONNRESET', () => {
  const haproxyCfg = fs.readFileSync(
    path.resolve(import.meta.dirname, '../../../../deploy/bluegreen/haproxy.cfg.example'),
    'utf8',
  )
  const match = haproxyCfg.match(/timeout\s+http-keep-alive\s+(\d+)s/i)
  assert.ok(match, 'haproxy.cfg.example must declare timeout http-keep-alive')
  const haproxyKeepAliveMs = Number(match[1]) * 1000

  const fakeServer = { keepAliveTimeout: 0, headersTimeout: 0, timeout: 123 }
  applyHttpServerTimeouts(fakeServer)
  assert.equal(fakeServer.keepAliveTimeout, HTTP_KEEP_ALIVE_TIMEOUT_MS)
  assert.equal(fakeServer.headersTimeout, HTTP_HEADERS_TIMEOUT_MS)
  assert.equal(fakeServer.timeout, 0)
  assert.ok(
    fakeServer.keepAliveTimeout > haproxyKeepAliveMs,
    `backend keepAliveTimeout (${fakeServer.keepAliveTimeout}ms) must exceed haproxy.cfg.example (${haproxyKeepAliveMs}ms)`,
  )
  assert.ok(
    fakeServer.keepAliveTimeout > 130_000,
    'backend keepAliveTimeout must also exceed existing 130s HAProxy deployments',
  )
  assert.ok(
    fakeServer.headersTimeout > fakeServer.keepAliveTimeout,
    'headersTimeout must stay strictly above keepAliveTimeout',
  )

  // Idle keep-alive ECONNRESET must destroy quietly with zero error logs and zero 400 writes.
  const logs = []
  let ended = 0
  let destroyed = 0
  handleHttpClientError(
    Object.assign(new Error('read ECONNRESET'), { code: 'ECONNRESET' }),
    {
      writable: true,
      end() {
        ended += 1
      },
      destroy() {
        destroyed += 1
      },
    },
    (line) => logs.push(line),
  )
  assert.equal(logs.length, 0)
  assert.equal(ended, 0)
  assert.equal(destroyed, 1)

  // Real malformed HTTP request must still log http_client_error and send 400 Bad Request.
  let payload = ''
  handleHttpClientError(
    Object.assign(new Error('Invalid method'), { code: 'HPE_INVALID_METHOD' }),
    {
      writable: true,
      end(chunk) {
        payload += String(chunk)
      },
      destroy() {},
    },
    (line) => logs.push(line),
  )
  assert.equal(logs.length, 1)
  assert.equal(JSON.parse(logs[0]).code, 'HPE_INVALID_METHOD')
  assert.match(payload, /^HTTP\/1\.1 400 Bad Request\r\n/)
})

test('RequestLogStore.billingStatsAsync delegates cleanly to repo.billingStatsAsync', async () => {
  const seen = []
  const store = Object.create(RequestLogStore.prototype)
  store.repo = {
    async billingStatsAsync(opts) {
      seen.push(opts)
      return { accounts: [], total: { requests: 0 } }
    },
  }
  const out = await store.billingStatsAsync({ bypass: true })
  assert.deepEqual(seen, [{ bypass: true }])
  assert.equal(out.total.requests, 0)
})

test('RequestLogStore.totalsAsync reads daily+hourly rollup + tail only after v2 backfill completes', async () => {
  const executed = []
  let rollupVersion = null
  let watermark = '2026-07-02T14:37:12.000Z'
  let v2Watermark = null
  const mockPool = {
    async query(sql, params = []) {
      const text = String(sql)
      executed.push({ sql: text, params })
      if (/FROM usage_dashboard_aggregation_watermark/i.test(text)) {
        return {
          rows: [
            {
              last_aggregated_at: watermark,
              rollup_version: rollupVersion,
              pruned_val: null,
              v2_watermark: v2Watermark != null ? JSON.stringify(v2Watermark) : null,
            },
          ],
        }
      }
      return {
        rows: [
          {
            requests: '10',
            errors: '2',
            input_tokens: '100',
            output_tokens: '50',
            cache_read_tokens: '300',
            cache_creation_tokens: '100',
            prompt_tokens: '500',
            input_cost: 0.1,
            output_cost: 0.2,
            cache_read_cost: 0.03,
            cache_creation_cost: 0.04,
            total_cost: 0.37,
          },
        ],
      }
    },
  }
  const store = Object.create(RequestLogStore.prototype)
  store.db = { engine: 'postgres' }
  store._resolvePgPool = () => mockPool
  store._canUseSharedDashboardCache = () => false

  // Before v2 backfill (version unset): must fall back to raw usage_logs query.
  const rawOut = await store.totalsAsync({ useCache: false })
  assert.equal(rawOut.requests, 10)
  assert.equal(rawOut.total_cost, 0.37)
  const rawDataSql = executed.find((q) => !/usage_dashboard_aggregation_watermark/i.test(q.sql))
  assert.ok(rawDataSql && /FROM usage_logs\s*$/i.test(rawDataSql.sql.trim()))

  // F02 blue-green guard: version = 2 without covering v2_watermark must still fall back to raw usage_logs.
  executed.length = 0
  rollupVersion = '2'
  v2Watermark = '2026-07-02T12:00:00.000Z'
  await store.totalsAsync({ useCache: false })
  const laggedSql = executed.find((q) => !/usage_dashboard_aggregation_watermark/i.test(q.sql))
  assert.ok(laggedSql && !/usage_dashboard_daily/i.test(laggedSql.sql))

  // Once v2 backfill completes AND v2_watermark covers shared watermark: must read daily + hourly + tail.
  executed.length = 0
  v2Watermark = watermark
  const aggOut = await store.totalsAsync({ useCache: false })
  assert.equal(aggOut.requests, 10)
  assert.equal(aggOut.cache_read_cost, 0.03)
  assert.equal(aggOut.cache_creation_cost, 0.04)
  const aggDataSql = executed.find((q) => !/usage_dashboard_aggregation_watermark/i.test(q.sql))
  assert.ok(aggDataSql)
  assert.match(aggDataSql.sql, /FROM usage_dashboard_daily/i)
  assert.match(aggDataSql.sql, /FROM usage_dashboard_hourly/i)
  assert.match(aggDataSql.sql, /FROM usage_logs\s+WHERE created_at >= \$/i)
  assert.deepEqual(aggDataSql.params, [
    '2026-07-02',
    '2026-07-02T00:00:00.000Z',
    '2026-07-02T14:00:00.000Z',
    '2026-07-02T14:00:00.000Z',
  ])

  // Empty watermark must fall back even when version = 2.
  executed.length = 0
  watermark = ''
  await store.totalsAsync({ useCache: false })
  const emptyWmSql = executed.find((q) => !/usage_dashboard_aggregation_watermark/i.test(q.sql))
  assert.ok(emptyWmSql && !/usage_dashboard_daily/i.test(emptyWmSql.sql))
})

test('UsageLogsRepo.billingStatsAsync schedules detached singleflight backfillMissingCostsAsync without sync fallback', async () => {
  const repo = Object.create(UsageLogsRepo.prototype)
  repo.db = {
    engine: 'postgres',
    prepare() {
      throw new Error('sync db.prepare must not run on PG GET')
    },
  }
  repo._pgPool = { query: async () => ({ rows: [] }) }
  repo._billingStatsCache = new Map()
  repo._billingStatsInflight = new Map()
  repo._billingBackfillAt = 0
  repo._billingBackfillInflight = null
  repo._cacheScope = () => 'unit-mock'
  repo.backfillMissingCosts = () => {
    throw new Error('sync backfillMissingCosts must not run on PG GET')
  }

  let releaseBackfill
  let backfillStarts = 0
  repo._pgPool.query = async (sql) => {
    if (/WHERE pricing_model IS NULL/i.test(String(sql))) {
      backfillStarts += 1
      await new Promise((r) => {
        releaseBackfill = r
      })
      return { rows: [] }
    }
    return { rows: [] }
  }
  repo._computeBillingStatsAsync = async () => ({ accounts: [], total: { requests: 0 } })

  // GET returns immediately while detached backfill is still pending.
  const out = await repo.billingStatsAsync({ now: Date.UTC(2026, 6, 2, 12, 0, 0) })
  assert.equal(out.total.requests, 0)
  assert.equal(backfillStarts, 1)
  assert.ok(repo._billingBackfillInflight, 'detached backfill must remain in-flight after GET returns')

  // Concurrent direct calls coalesce via singleflight.
  const p1 = repo.backfillMissingCostsAsync()
  const p2 = repo.backfillMissingCostsAsync()
  assert.equal(p1, p2)
  assert.equal(backfillStarts, 1)

  releaseBackfill()
  assert.equal(await p1, 0)
  assert.equal(repo._billingBackfillInflight, null)
})

test('zero-cost lifecycle is preserved when the account has no archived spend', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-zero-cost-lc-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-fresh.json'),
    JSON.stringify({ id: 'vm-fresh', claude: { has_access: true, account_uuid: 'fresh-acct' } }),
  )
  const listed = await buildVmList({
    cfg: { paths: { project: root } },
    accountQuota: { config: {}, snapshot: () => ({ accounts: [] }) },
    lifecycleTracker: {
      prefetchSlotLifecycleSummariesAsync: async () => new Map([['vm-fresh', { requests: 4, total_cost: 0 }]]),
    },
    requestLog: { billingStats: () => ({ lifetime_accounts: [] }) },
  })
  assert.deepEqual(listed.data.items[0].lifetime_usage, { cost: 0, tokens: 0, requests: 4 })
})

test('billing rollup preserves pre-prune usage_dashboard_hourly_accounts without double-counting archive', () => {
  const repo = Object.create(UsageLogsRepo.prototype)
  const now = Date.parse('2026-12-17T15:00:00.000Z')
  const sealedHourMs = Date.parse('2026-12-17T14:00:00.000Z')
  const prunedThroughMs = Date.parse('2026-12-09T06:53:09.416Z')
  const q = repo._billingRollupFromAccountAggQuery({
    accountWindows: null,
    todayStart: '2026-12-16T16:00:00.000Z',
    fiveHStart: '2026-12-17T10:00:00.000Z',
    sevenDStart: '2026-12-10T15:00:00.000Z',
    now,
    sealedHourMs,
    prunedThroughMs,
  })
  assert.ok(q, 'rollup query must stay active when prunedThroughMs is set')
  const rollupWhere = q.sql.split('FROM usage_dashboard_hourly_accounts r')[1]?.split('UNION ALL')[0] || ''
  assert.ok(!rollupWhere.includes('r.bucket_start >='), `WHERE must not drop pre-prune buckets:\n${rollupWhere}`)
  assert.match(q.sql, /AS in_lifetime/)
  assert.match(q.sql, /FALSE AS in_all[\s\S]*TRUE AS in_lifetime/)
  // Even when pruned_through >= sealedHour, rollup still serves pre-prune history.
  assert.ok(
    repo._billingRollupFromAccountAggQuery({
      accountWindows: null,
      todayStart: '2026-12-16T16:00:00.000Z',
      fiveHStart: '2026-12-17T10:00:00.000Z',
      sevenDStart: '2026-12-10T15:00:00.000Z',
      now,
      sealedHourMs,
      prunedThroughMs: sealedHourMs + 60_000,
    }),
  )

  const unpacked = repo._unpackBillingRollupRows(
    [
      {
        account_id: 'acct-1',
        vm_id: 'vm-1',
        lifetime_account_id: 'life-1',
        all_requests: 10,
        all_total_cost: 187.5,
        all_input_tokens: 1000,
        all_output_tokens: 200,
        all_cache_read_tokens: 0,
        all_cache_creation_tokens: 0,
        lifetime_requests: 2,
        lifetime_total_cost: 17.5,
        lifetime_total_tokens: 200,
      },
    ],
    { aligned: false, wantFable: false },
  )
  const assembled = repo._assembleBillingStats({
    accountWindows: null,
    now,
    todayStart: '2026-12-16T16:00:00.000Z',
    fiveHStart: '2026-12-17T10:00:00.000Z',
    sevenDStart: '2026-12-10T15:00:00.000Z',
    lifetimeRows: [{ account_id: 'life-1', total_cost: 170, total_tokens: 1000 }],
    ...unpacked,
    events: null,
    health: new Map(),
    coverage: null,
  })
  assert.equal(assembled.total.total_cost, 187.5)
  assert.equal(assembled.accounts[0].total_cost, 187.5)
  assert.deepEqual(assembled.lifetime_accounts, [{ account_id: 'life-1', total_cost: 187.5, total_tokens: 1200 }])
})

test('retention cleanup checks aggregation watermark and clamps cutoff before deleting usage_logs', async () => {
  const cutoff = '2026-12-10T00:00:00.000Z'
  assert.deepEqual(
    resolveRetentionUsageCutoff(cutoff, { lastAggregatedAt: '', v2Watermark: '"2026-12-15T00:00:00.000Z"' }),
    {
      ok: false,
      cutoff: null,
      clamped: false,
      reason: 'aggregation_watermark_empty',
    },
  )
  assert.deepEqual(
    resolveRetentionUsageCutoff(cutoff, { lastAggregatedAt: '2026-12-15T00:00:00.000Z', v2Watermark: null }),
    {
      ok: false,
      cutoff: null,
      clamped: false,
      reason: 'v2_watermark_empty',
    },
  )
  assert.equal(
    resolveRetentionUsageCutoff(cutoff, {
      lastAggregatedAt: '2026-12-08T12:30:00.000Z',
      v2Watermark: '"2026-12-15T00:00:00.000Z"',
    }).cutoff,
    '2026-12-08T12:30:00.000Z',
  )
  assert.equal(
    resolveRetentionUsageCutoff(cutoff, {
      lastAggregatedAt: '2026-12-15T00:00:00.000Z',
      v2Watermark: '"2026-12-07T06:00:00.000Z"',
    }).cutoff,
    '2026-12-07T06:00:00.000Z',
  )

  // Empty watermark: runRetentionCleanupAsync must skip DELETE FROM usage_logs.
  const seenEmpty = []
  const emptyPool = {
    async query(sql, params = []) {
      const text = String(sql)
      seenEmpty.push({ sql: text, params })
      if (/usage_dashboard_aggregation_watermark/i.test(text)) {
        return { rows: [{ last_aggregated_at: '', v2_watermark: null }] }
      }
      return { rows: [{ deleted_count: 0 }], rowCount: 0 }
    },
  }
  const skippedRes = await runRetentionCleanupAsync(emptyPool, {
    retainDays: 7,
    nowMs: Date.parse('2026-12-17T00:00:00.000Z'),
    advisoryLock: false,
  })
  assert.equal(skippedRes.usage_logs, 0)
  assert.equal(skippedRes.usage_prune_skipped, true)
  assert.equal(skippedRes.usage_prune_skip_reason, 'aggregation_watermark_empty')
  assert.equal(
    seenEmpty.some((q) => /DELETE FROM usage_logs/i.test(q.sql)),
    false,
    'must not delete usage_logs when watermark is empty',
  )

  // Lagging v2 watermark: cutoff & pruned_through must clamp to min(cutoff, wm, v2_wm).
  const seenClamped = []
  const clampedPool = {
    async query(sql, params = []) {
      const text = String(sql)
      seenClamped.push({ sql: text, params })
      if (/usage_dashboard_aggregation_watermark/i.test(text)) {
        return {
          rows: [{ last_aggregated_at: '2026-12-15T00:00:00.000Z', v2_watermark: '"2026-12-08T03:00:00.000Z"' }],
        }
      }
      if (/DELETE FROM usage_logs/i.test(text)) {
        return { rows: [{ deleted_count: 5 }], rowCount: 1 }
      }
      return { rows: [], rowCount: 0 }
    },
  }
  const clampedRes = await runRetentionCleanupAsync(clampedPool, {
    retainDays: 7,
    nowMs: Date.parse('2026-12-17T00:00:00.000Z'),
    advisoryLock: false,
  })
  assert.equal(clampedRes.usage_logs, 5)
  assert.equal(clampedRes.usage_cutoff_clamped, true)
  assert.equal(clampedRes.effective_usage_cutoff, '2026-12-08T03:00:00.000Z')
  const delCall = seenClamped.find((q) => /DELETE FROM usage_logs/i.test(q.sql))
  assert.equal(delCall.params[0], '2026-12-08T03:00:00.000Z')
  const prunedCall = seenClamped.find((q) => /INSERT INTO settings/i.test(q.sql))
  assert.equal(prunedCall.params[1], JSON.stringify('2026-12-08T03:00:00.000Z'))
})

test('dashboard aggregator full backfill never deletes pre-pruned usage_dashboard_hourly_accounts buckets', async () => {
  const minMs = Date.parse('2026-12-09T06:53:10.000Z')
  const latestMs = Date.parse('2026-12-17T15:00:00.000Z')
  const prunedThroughMs = Date.parse('2026-12-09T06:53:09.416Z')
  assert.equal(
    new Date(resolveFullBackfillStartMs({ minMs, latestMs, prunedThroughMs, schemaVersion: 2 })).toISOString(),
    '2026-12-09T07:00:00.000Z',
  )
  assert.equal(
    new Date(resolveFullBackfillStartMs({ minMs, latestMs, prunedThroughMs, schemaVersion: 1 })).toISOString(),
    '2026-12-09T06:00:00.000Z',
  )

  const seen = []
  let chunkCalls = 0
  const mockClient = {
    async query(sql, params = []) {
      const text = String(sql)
      seen.push({ sql: text, params })
      if (/pg_try_advisory_lock/i.test(text)) return { rows: [{ locked: true }] }
      if (/FROM usage_dashboard_aggregation_watermark/i.test(text)) {
        return { rows: [{ last_aggregated_at: '', last_aggregated_id: '' }] }
      }
      if (/FROM settings WHERE key IN/i.test(text)) {
        return {
          rows: [
            { key: 'dashboard_rollup_schema_version', value: '2' },
            { key: 'usage_logs_pruned_through', value: JSON.stringify('2026-12-09T06:53:09.416Z') },
          ],
        }
      }
      if (/ORDER BY created_at DESC, id DESC LIMIT 1/i.test(text)) {
        return { rows: [{ created_at: '2026-12-11T10:00:00.000Z', id: 'last-1' }] }
      }
      if (/ORDER BY created_at ASC LIMIT 1/i.test(text) && !/WHERE created_at >=/i.test(text)) {
        return { rows: [{ created_at: '2026-12-09T06:53:10.000Z' }] }
      }
      if (/WHERE created_at >= \$1 AND created_at < \$2 ORDER BY created_at ASC LIMIT 1/i.test(text)) {
        chunkCalls += 1
        if (chunkCalls === 1) return { rows: [{ created_at: '2026-12-09T07:05:00.000Z' }] }
        return { rows: [] }
      }
      return { rows: [], rowCount: 1 }
    },
    release() {},
  }
  await runDashboardAggregation({ connect: async () => mockClient }, { fullBackfill: true })
  const deletes = seen.filter((q) => /DELETE FROM usage_dashboard_hourly_accounts/i.test(q.sql))
  assert.ok(deletes.length > 0, 'chunked backfill must refresh active window')
  for (const d of deletes) {
    assert.ok(!/WHERE bucket_start < \$1/i.test(d.sql), `must never delete buckets before min_day:\n${d.sql}`)
    assert.match(d.sql, /WHERE bucket_start >= \$1/i, `delete must stay bounded at/after active range:\n${d.sql}`)
    assert.ok(
      String(d.params[0]) >= '2026-12-09T07:00:00.000Z',
      `delete lower bound ${d.params[0]} must preserve pre-pruned hours`,
    )
  }
})
