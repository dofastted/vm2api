import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openCaseDatabase } from '../lib/pg-test-db.mjs'
import { UsageLogsRepo } from '../../src/lib/db/repos/usage-logs-repo.mjs'
import { translateSqliteToPg } from '../../src/lib/db/pg/sql-compat.mjs'
import { gateVerdict } from '../../src/lib/protocol/intercept-stats.mjs'
import { codexBodyToAnthropicMessage } from '../../src/lib/protocol/codex-convert.mjs'
import { estimateWindow } from '../../src/lib/admin/window-estimate.mjs'

let seq = 0

async function freshDb(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ulrepo-'))
  const db = await openCaseDatabase(t)
  db.exec(`
    INSERT INTO users (id, email, username, password_hash) VALUES ('u1', 'a@x', 'alice', 'x'), ('u2', 'b@x', 'bob', 'x');
    INSERT INTO api_keys (id, name, key, user_id) VALUES ('k1', 'alice-key', 'sk-1', 'u1'), ('k2', 'bob-key', 'sk-2', 'u2');
    INSERT INTO vms (id, name, vm_json) VALUES ('vm-a', 'Slot A', '{}');
  `)
  return { dir, db, repo: new UsageLogsRepo(db) }
}

function storedDebugBytes(db) {
  return db
    .prepare('SELECT record_json FROM request_log_debug')
    .all()
    .reduce((sum, row) => sum + Buffer.byteLength(row.record_json, 'utf8'), 0)
}

function seed(repo, rows) {
  for (const r of rows) {
    seq++
    repo.insertSummary({
      id: `log_${seq}`,
      request_id: `req-${seq}`,
      created_at: new Date().toISOString(),
      log_mode: 'normal',
      method: 'POST',
      path: '/v1/messages',
      status: 200,
      model: 'claude-sonnet-4',
      ...r,
    })
  }
}

function assertHit(stats, prompt, read, label) {
  assert.equal(Number(stats.prompt_tokens), prompt, `${label} prompt_tokens`)
  assert.equal(Number(stats.cache_read_tokens), read, `${label} cache_read_tokens`)
  assert.equal(stats.cache_hit_rate, prompt > 0 ? read / prompt : null, `${label} cache_hit_rate`)
}

test('debugBytes counts stored JSON bytes for empty, ASCII, and UTF-8 records', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    assert.equal(storedDebugBytes(db), 0)
    assert.equal(repo.debugBytes(), 0)

    const records = [{ body: 'ascii' }, { body: '中🙂' }, { body: 'line\nquote"' }]
    records.forEach((record, i) => {
      repo.insertDebug(`debug-${i}`, `2026-10-15T21:00:0${i}.000Z`, record)
    })

    const expected = records.reduce((sum, record) => sum + Buffer.byteLength(JSON.stringify(record), 'utf8'), 0)
    assert.equal(storedDebugBytes(db), expected)
    assert.equal(repo.debugBytes(), expected)
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('trimDebugToMaxBytes removes oldest UTF-8 records until actual bytes fit', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const record = { body: '中'.repeat(10) }
    const serialized = JSON.stringify(record)
    const maxBytes = 164
    for (let i = 0; i < 5; i++) {
      repo.insertDebug(`debug-${i}`, `2026-10-15T21:00:0${i}.000Z`, record)
    }

    const before = db.prepare('SELECT record_json FROM request_log_debug').all()
    const characterCount = before.reduce((sum, row) => sum + row.record_json.length, 0)
    assert.equal(characterCount, serialized.length * 5)
    assert.ok(characterCount < maxBytes)
    assert.ok(storedDebugBytes(db) > maxBytes)

    const originalIds = db
      .prepare('SELECT request_id FROM request_log_debug ORDER BY ts ASC')
      .all()
      .map((row) => row.request_id)
    const deleted = repo.trimDebugToMaxBytes(maxBytes)
    assert.ok(deleted > 0 && deleted < originalIds.length)
    const remaining = db.prepare('SELECT request_id FROM request_log_debug ORDER BY ts ASC').all()
    const remainingIds = remaining.map((row) => row.request_id)
    assert.equal(remainingIds.length, originalIds.length - deleted)
    assert.deepEqual(remainingIds, originalIds.slice(deleted))
    assert.equal(remainingIds.at(-1), originalIds.at(-1))
    assert.ok(storedDebugBytes(db) <= maxBytes)
    assert.equal(repo.debugBytes(), storedDebugBytes(db))
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('mixed Claude/Codex usage keeps a row-wise prompt denominator on totals and windows', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    seed(repo, [
      {
        user_id: 'u1',
        api_key_id: 'k1',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        input_tokens: 5,
        cache_read_tokens: 95,
      },
      {
        user_id: 'u1',
        api_key_id: 'k1',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        via: 'codex-kernel',
        model: 'gpt-5.4',
        input_tokens: 5,
        cache_read_tokens: 95,
      },
      {
        user_id: 'u2',
        api_key_id: 'k2',
        input_tokens: 50,
        cache_read_tokens: 50,
      },
    ])
    assertHit(repo.totals(), 300, 240, 'totals')
    assertHit(repo.billingStats().total, 300, 240, 'billing.total')
    const since = new Date(Date.now() - 60_000).toISOString()
    assertHit(repo.windowStats({ since }), 300, 240, 'window')
    assertHit(repo.windowStats({ since, owner_user_id: 'u1' }), 200, 190, 'owner window')
    assertHit(repo.windowStats({ since, owner_user_id: 'u2' }), 100, 50, 'other owner')
  } finally {
    db.close()
  }
})

test('empty usage windows keep a null cache hit rate', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    assertHit(repo.totals(), 0, 0, 'empty totals')
    assertHit(repo.billingStats().total, 0, 0, 'empty billing')
    const empty = repo.windowStats({ since: '2099-01-01T00:00:00.000Z' })
    assert.equal(empty.requests, 0)
    assertHit(empty, 0, 0, 'empty window')
  } finally {
    db.close()
  }
})

test('billingStats reuses identical panel snapshots but separates account windows', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    let computes = 0
    const compute = repo._computeBillingStats.bind(repo)
    repo._computeBillingStats = (opts) => {
      computes++
      return compute(opts)
    }

    const winA = [{ account_id: 'acc-1', vm_id: 'vm-a', reset_5h: '2026-10-19T05:00:00.000Z' }]
    const winAReordered = [{ vm_id: 'vm-a', reset_5h: '2026-10-19T05:00:00.000Z', account_id: 'acc-1' }]
    const winB = [{ account_id: 'acc-1', vm_id: 'vm-a', reset_5h: '2026-10-19T06:00:00.000Z' }]

    assert.equal(repo.billingStats({ accountWindows: winA }), repo.billingStats({ accountWindows: winAReordered }))
    assert.equal(computes, 1)
    repo.billingStats({ accountWindows: winB })
    assert.equal(computes, 2)

    // Explicit historical snapshots are deterministic test/report calls and must
    // not be served from the live panel cache.
    repo.billingStats({ accountWindows: winA, now: Date.parse('2026-10-19T00:00:00.000Z') })
    repo.billingStats({ accountWindows: winA, now: Date.parse('2026-10-19T00:00:00.000Z') })
    assert.equal(computes, 4)
  } finally {
    db.close()
  }
})

test('billingStats TTL starts after a slow aggregation finishes', async (t) => {
  const { db, repo } = await freshDb(t)
  const realNow = Date.now
  try {
    let clock = 1_000_000
    Date.now = () => clock
    let computes = 0
    const compute = repo._computeBillingStats.bind(repo)
    repo._computeBillingStats = (opts) => {
      computes++
      clock += 20_000 // Simulate a scan slower than the 10-second cache TTL.
      return compute(opts)
    }
    const first = repo.billingStats()
    assert.equal(repo.billingStats(), first)
    assert.equal(computes, 1)
    clock += 10_001
    repo.billingStats()
    assert.equal(computes, 2)
  } finally {
    Date.now = realNow
    db.close()
  }
})

test('billingStats rate-limits maintenance backfill independently of cache keys', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    let backfills = 0
    repo.backfillMissingCosts = () => {
      backfills++
      return 0
    }
    repo.billingStats()
    repo.billingStats({ accountWindows: [{ account_id: 'acc-1', vm_id: 'vm-a' }] })
    repo.billingStats({ accountWindows: [{ account_id: 'acc-2', vm_id: 'vm-a' }] })
    assert.equal(backfills, 1)
  } finally {
    db.close()
  }
})

test('billingStats derives global totals from account aggregates without duplicate full scans', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    seed(repo, [
      { account_id: 'acc-1', vm_id: 'vm-a', input_tokens: 20, cache_read_tokens: 80, total_cost: 1 },
      { account_id: 'acc-2', vm_id: null, input_tokens: 40, output_tokens: 5, total_cost: 2 },
    ])
    const costSelect = repo._costSelect.bind(repo)
    let fullScans = 0
    repo._costSelect = (cond, params) => {
      if (!cond) fullScans++
      return costSelect(cond, params)
    }
    const bill = repo.billingStats({ now: Date.now() })
    assert.equal(fullScans, 0)
    assert.equal(bill.total.requests, 2)
    assert.equal(bill.total.input_tokens, 60)
    assert.equal(bill.total.output_tokens, 5)
    assert.equal(bill.total.cache_read_tokens, 80)
    assert.ok(bill.total.total_cost > 0)
    assert.equal(
      bill.total.total_cost,
      bill.accounts.reduce((sum, row) => sum + row.total_cost, 0),
    )
  } finally {
    db.close()
  }
})

test('aligned account windows re-sum per-row prompt tokens instead of mixed Anthropic formula', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const now = Date.parse('2026-09-26T12:00:00.000Z')
    seed(repo, [
      {
        created_at: '2026-09-26T10:00:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        input_tokens: 5,
        cache_read_tokens: 0,
        cache_creation_tokens: 10_000,
      },
      {
        created_at: '2026-09-26T11:30:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        input_tokens: 5,
        cache_read_tokens: 95,
      },
      {
        created_at: '2026-09-26T11:45:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        via: 'codex-kernel',
        model: 'gpt-5.4',
        input_tokens: 5,
        cache_read_tokens: 95,
      },
    ])
    const aligned = repo.billingStats({
      now,
      accountWindows: [{ account_id: 'acc-1', vm_id: 'vm-a', reset_5h: '2026-09-26T16:00:00.000Z' }],
    })
    assertHit(aligned.window_5h, 200, 190, 'aligned 5h')
    assert.equal(Number(aligned.accounts[0].window_5h.prompt_tokens), 200)
    assert.equal(Number(aligned.accounts[0].window_5h.cache_read_tokens), 190)
    const rolling = repo.billingStats({ now })
    assertHit(rolling.window_5h, 10_205, 190, 'rolling 5h')
  } finally {
    db.close()
  }
})

test('converted non-streaming Anthropic API usage stays disjoint in UsageLogsRepo totals', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const upstream = {
      model: 'gpt-5.4',
      output: [],
      usage: {
        input_tokens: 100,
        output_tokens: 5,
        input_tokens_details: { cached_tokens: 80, cache_write_tokens: 0 },
      },
    }
    const message = codexBodyToAnthropicMessage(upstream)
    seed(repo, [
      {
        user_id: 'u1',
        via: 'api-kernel',
        protocol: 'anthropic.messages',
        stream: false,
        model: 'claude-sonnet-4',
        upstream_model: upstream.model,
        pricing_model: 'unpriced',
        input_tokens: message.usage.input_tokens,
        output_tokens: message.usage.output_tokens,
        cache_read_tokens: message.usage.cache_read_input_tokens,
        cache_creation_tokens: message.usage.cache_creation_input_tokens,
      },
      {
        user_id: 'u1',
        via: 'codex-kernel',
        model: 'gpt-5.4',
        input_tokens: 20,
        cache_read_tokens: 80,
      },
    ])
    assert.equal(message.usage.input_tokens, 20)
    assert.equal(message.usage.cache_read_input_tokens, 80)
    assertHit(repo.totals(), 200, 160, 'converted+codex totals')
  } finally {
    db.close()
  }
})

test('billingStats window tokens are total including cache', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const now = Date.parse('2026-09-26T12:00:00.000Z')
    seed(repo, [
      {
        created_at: '2026-09-26T11:00:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        input_tokens: 20,
        output_tokens: 2,
        cache_read_tokens: 80,
      },
    ])
    const bill = repo.billingStats({ now })
    assert.equal(bill.accounts[0].window_5h_tokens, 102)
    const window = repo.windowStats({ since: '2026-09-26T00:00:00.000Z', until: '2026-09-26T12:00:00.000Z' })
    assert.equal(window.input_tokens + window.output_tokens + window.cache_read_tokens, 102)
  } finally {
    db.close()
  }
})

test('log coverage follows recorded prunes, not the oldest row or the current retention', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const now = Date.now()
    const iso = (msAgo) => new Date(now - msAgo).toISOString()
    db.prepare("UPDATE schema_migrations SET applied_at = ? WHERE version = '001'").run(iso(30 * 86400_000))
    seed(repo, [
      { created_at: iso(3 * 86400_000), vm_id: 'vm-a', account_id: 'acc-1', input_tokens: 1 },
      { created_at: iso(3600_000), vm_id: 'vm-a', account_id: 'acc-1', input_tokens: 1 },
    ])
    // Never pruned: a quiet stretch before the oldest row is still complete history.
    assert.equal(repo.billingStats().log_coverage_start, iso(30 * 86400_000))

    assert.equal(repo.cleanup({ retainDays: 1 }).usage_logs, 1)
    const afterPrune = Date.parse(repo.logCoverageStart())
    assert.ok(afterPrune >= now - 86400_000 && afterPrune <= Date.now() - 86400_000 + 1000)

    // Raising retention later does not bring the deleted day back.
    assert.equal(repo.cleanup({ retainDays: 7 }).usage_logs, 0)
    assert.equal(Date.parse(repo.logCoverageStart()), afterPrune)
    const week = estimateWindow({
      spentUsd: 5,
      usedRatio: 0.5,
      reset: iso(-86400_000),
      windowStart: iso(6 * 86400_000),
      coveredSince: repo.logCoverageStart(),
    })
    assert.equal(week.status, 'log_gap')
  } finally {
    db.close()
  }
})

test('lifetime usage follows the account across slots and survives repeated pruning', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const old = new Date(Date.now() - 30 * 86400_000).toISOString()
    seed(repo, [
      { created_at: old, vm_id: 'vm-01', final_account_id: 'claude-a', input_tokens: 10, total_cost: 1 },
      { vm_id: 'vm-02', account_id: 'claude-a', cache_read_tokens: 20, total_cost: 2 },
      { vm_id: 'vm-02', account_id: 'claude-b', output_tokens: 15, total_cost: 4 },
      { created_at: old, vm_id: 'vm-01', usage_account_id: 'openai:a', cache_creation_tokens: 7, total_cost: 1 },
      { vm_id: 'vm-03', usage_account_id: 'openai:a', output_tokens: 3, total_cost: 2 },
      { created_at: old, vm_id: 'vm-03', account_id: 'vm-03', input_tokens: 20, total_cost: 4 },
    ])
    const lifetime = () =>
      repo
        .billingStats({ now: Date.now() })
        .lifetime_accounts.sort((left, right) => left.account_id.localeCompare(right.account_id))
    const expected = [
      { account_id: 'claude-a', total_cost: 0.000036, total_tokens: 30 },
      { account_id: 'claude-b', total_cost: 0.000225, total_tokens: 15 },
      { account_id: 'openai:a', total_cost: 0.00007125, total_tokens: 10 },
    ]
    assert.deepEqual(lifetime(), expected)
    assert.equal(repo.cleanup({ retainDays: 7 }).usage_logs, 3)
    assert.deepEqual(lifetime(), expected)
    assert.equal(repo.cleanup({ retainDays: 7 }).usage_logs, 0)
    assert.deepEqual(lifetime(), expected)
  } finally {
    db.close()
  }
})

test('window_fable only counts fable rows since reset_7d_oi', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    const now = Date.parse('2026-09-26T12:00:00.000Z')
    seed(repo, [
      {
        created_at: '2026-09-20T11:00:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        model: 'claude-fable-5-1',
        upstream_model: 'claude-fable-5-1',
        pricing_model: 'claude-fable-5-1',
        input_tokens: 10,
        output_tokens: 1,
        total_cost: 9,
      },
      {
        created_at: '2026-09-25T11:00:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        model: 'claude-fable-5-1',
        upstream_model: 'claude-fable-5-1',
        pricing_model: 'claude-fable-5-1',
        input_tokens: 20,
        output_tokens: 2,
        total_cost: 3,
      },
      {
        created_at: '2026-09-25T11:30:00.000Z',
        vm_id: 'vm-a',
        account_id: 'acc-1',
        model: 'claude-sonnet-5',
        pricing_model: 'claude-sonnet-5',
        input_tokens: 50,
        total_cost: 8,
      },
    ])
    const bill = repo.billingStats({
      now,
      accountWindows: [
        {
          account_id: 'acc-1',
          vm_id: 'vm-a',
          reset_7d_oi: '2026-10-01T12:00:00.000Z',
        },
      ],
    })
    const fable = bill.accounts[0].window_fable
    assert.ok(fable)
    assert.equal(fable.requests, 1)
    assert.equal(fable.cost, 3)
    assert.equal(fable.tokens, 22)
    assert.equal(bill.accounts[0].window_fable, fable)
    const none = repo.billingStats({
      now,
      accountWindows: [{ account_id: 'acc-1', vm_id: 'vm-a' }],
    })
    assert.equal(none.accounts[0].window_fable, null)
  } finally {
    db.close()
  }
})

test('unpricedModels lists unpriced rows', async (t) => {
  const { db, repo } = await freshDb(t)
  try {
    seed(repo, [
      { model: 'mystery', pricing_model: 'unpriced', input_tokens: 10 },
      { model: 'mystery', pricing_model: 'unpriced', input_tokens: 4 },
      { model: 'claude-sonnet-5', pricing_model: 'sonnet-5', input_tokens: 8 },
    ])
    const rows = repo.unpricedModels()
    assert.equal(rows.length, 1)
    assert.equal(rows[0].model, 'mystery')
    assert.equal(rows[0].requests, 2)
  } finally {
    db.close()
  }
})

test('healthBuckets counts SLA success / errors per 30-minute slot and skips idle slots', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const now = Date.parse('2026-11-15T12:00:00.000Z')
    const at = (minAgo) => new Date(now - minAgo * 60_000).toISOString()
    seed(repo, [
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(5), status: 200 },
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(10), status: 500, error_code: 'api_error' },
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(31), status: 200 },
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(61), status: 200 },
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(24 * 60 - 1), status: 200 },
      { vm_id: 'vm-a', account_id: 'acc-a', created_at: at(24 * 60 + 1), status: 200 },
      { vm_id: 'vm-b', account_id: 'acc-b', created_at: at(40), status: 502 },
    ])
    const all = repo.healthBuckets({ now })
    const a = all.get('acc-a\0vm-a')
    assert.equal(a.length, 48)
    assert.deepEqual(a[47], [1, 1], 'last slot holds the two newest rows')
    assert.deepEqual(a[46], [1, 0], '31 minutes ago falls in the previous slot')
    assert.deepEqual(a[45], [1, 0], '61 minutes ago falls two slots back')
    assert.deepEqual(a[0], [1, 0], 'oldest in-range row lands in slot 0')
    assert.equal(
      a.reduce((n, [ok, err]) => n + ok + err, 0),
      5,
      'rows older than 24h are excluded',
    )
    assert.deepEqual(all.get('acc-b\0vm-b')[46], [0, 1], 'all-failure slot')
    assert.equal(all.has('acc-c\0vm-c'), false, 'idle slot has no entry')

    const byVm = repo.healthBuckets({ now, vmId: 'vm-b', slots: 84, slotMin: 120 })
    assert.equal(byVm.get('vm-b').length, 84)
    assert.deepEqual(byVm.get('vm-b')[83], [0, 1])

    const top = repo.topErrors({ vmId: 'vm-a', since: at(60) })
    assert.deepEqual(
      top.map((r) => [r.code, r.count]),
      [['api_error', 1]],
    )
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('billingStats attaches health_24h per account row', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const now = Date.now()
    seed(repo, [{ vm_id: 'vm-a', account_id: 'acc-a', created_at: new Date(now - 60_000).toISOString(), status: 200 }])
    const row = repo.billingStats({ now }).accounts.find((r) => r.account_id === 'acc-a')
    assert.equal(row.health_24h.length, 48)
    assert.deepEqual(row.health_24h[47], [1, 0])
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

// Locks the arithmetic of the per-window accumulator (#1497): it sums rows in a
// single pass instead of building an intermediate row object per event, and the
// edges below are where a rewrite would silently change a number.
test('aligned windows keep boundary, sign, unpriced and Fable rules per row', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const now = Date.parse('2026-11-20T12:00:00.000Z')
    const H = 3600_000
    const DAY = 24 * H
    const at = (ms) => new Date(now - ms).toISOString()
    const row = (created_at, extra) => ({
      vm_id: 'vm-a',
      account_id: 'acc-1',
      created_at,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      // An explicit pricing_model keeps the maintenance backfill, which repairs
      // rows with pricing_model IS NULL, from rewriting the costs seeded below.
      pricing_model: 'claude-sonnet-4',
      ...extra,
    })
    seed(repo, [
      // exactly on the 5h window start: inside
      row(at(4 * H), { input_tokens: 10, total_cost: 0.01 }),
      // one millisecond earlier: outside the 5h window, inside 7d
      row(at(4 * H + 1), { input_tokens: 20, total_cost: 0.02 }),
      // a negative cost contributes nothing to cost but still counts its tokens
      row(at(H), { input_tokens: 7, total_cost: -5 }),
      // unpriced with tokens counts; unpriced without tokens does not
      row(at(2 * H), { input_tokens: 5, pricing_model: 'unpriced' }),
      row(at(3 * H), { input_tokens: 0, pricing_model: 'unpriced' }),
      // Fable rows: one inside the 7d_oi window, one a millisecond before it
      row(at(2 * DAY), { input_tokens: 100, total_cost: 0.5, upstream_model: 'claude-fable-5-2' }),
      row(at(4 * DAY + 1), { input_tokens: 1000, total_cost: 9, upstream_model: 'claude-fable-5-2' }),
    ])
    // An unparseable timestamp must drop out of every window, not land in all of them.
    db.prepare(
      `INSERT INTO usage_logs (id, request_id, created_at, account_id, vm_id, status, input_tokens, total_cost)
       VALUES ('log_bad', 'req-bad', 'not-a-date', 'acc-1', 'vm-a', 200, 999, 7)`,
    ).run()

    const stats = repo.billingStats({
      now,
      accountWindows: [
        {
          account_id: 'acc-1',
          vm_id: 'vm-a',
          reset_5h: new Date(now + H).toISOString(),
          reset_7d: new Date(now + 2 * DAY).toISOString(),
          reset_7d_oi: new Date(now + 3 * DAY).toISOString(),
        },
        // An account with no rows at all: the empty bucket carries no prompt_tokens.
        { account_id: 'acc-2', vm_id: 'vm-b', reset_5h: new Date(now + H).toISOString() },
      ],
    })
    const acc = stats.accounts.find((a) => a.account_id === 'acc-1')
    assert.deepEqual(
      {
        requests: acc.window_5h.requests,
        prompt_tokens: acc.window_5h.prompt_tokens,
        total_cost: acc.window_5h.total_cost,
        unpriced: acc.window_5h.unpriced,
      },
      { requests: 4, prompt_tokens: 22, total_cost: 0.01, unpriced: 1 },
    )
    assert.deepEqual(
      {
        requests: acc.window_7d.requests,
        prompt_tokens: acc.window_7d.prompt_tokens,
        total_cost: acc.window_7d.total_cost,
      },
      { requests: 7, prompt_tokens: 1142, total_cost: 9.53 },
    )
    // Only the Fable row inside the 7d_oi window, so the filter and the window start compose.
    assert.deepEqual(acc.window_fable, {
      cost: 0.5,
      tokens: 100,
      requests: 1,
      unpriced: 0,
      start: new Date(now - 4 * DAY).toISOString(),
    })
    const empty = stats.accounts.find((a) => a.account_id === 'acc-2')
    assert.equal(empty, undefined, 'an account with no usage rows has no account row')
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('ownerBilling runs a single grouped query and computes totals from items', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    seed(repo, [
      {
        vm_id: 'vm-a',
        api_key_id: 'k1',
        status: 200,
        input_tokens: 10,
        output_tokens: 5,
        total_cost: 1,
        actual_cost: 2,
      },
      {
        vm_id: 'vm-a',
        api_key_id: 'k1',
        status: 500,
        error_code: 'upstream_error',
        input_tokens: 4,
        output_tokens: 1,
        total_cost: 0.5,
        actual_cost: 1,
      },
      {
        vm_id: null,
        api_key_id: 'k2',
        status: 200,
        input_tokens: 20,
        output_tokens: 8,
        total_cost: 3,
        actual_cost: null,
      },
    ])
    const sqls = []
    const origPrepare = db.prepare.bind(db)
    db.prepare = (sql) => {
      sqls.push(String(sql))
      return origPrepare(sql)
    }
    let billed
    try {
      billed = repo.ownerBilling({ groupBy: 'vm' })
    } finally {
      db.prepare = origPrepare
    }
    assert.equal(sqls.length, 1, 'ownerBilling must execute a single grouped query without a duplicate totalsSql scan')
    assert.equal(billed.items.length, 2)
    assert.equal(billed.totals.requests, 3)
    assert.equal(billed.totals.ok, 2)
    assert.equal(billed.totals.fail, 1)
    assert.equal(billed.totals.tokens_in, 34)
    assert.equal(billed.totals.tokens_out, 14)
    assert.equal(billed.totals.cost_usd, 6)
    assert.equal(billed.totals.official_cost_usd, 4.5)
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('_pruneUsage archives and deletes old rows in bounded batches without losing lifetime totals', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const oldStart = Date.parse('2026-01-01T00:00:00.000Z')
    db.exec('BEGIN')
    for (let i = 0; i < 12; i += 1) {
      repo.insertSummary({
        id: `old_${String(i).padStart(3, '0')}`,
        request_id: `req-old-${i}`,
        created_at: new Date(oldStart + i * 1000).toISOString(),
        account_id: 'acc-archive',
        status: 200,
        input_tokens: 10,
        output_tokens: 5,
        total_cost: 0.25,
      })
    }
    repo.insertSummary({
      id: 'new_001',
      request_id: 'req-new-1',
      created_at: '2026-06-01T00:00:00.000Z',
      account_id: 'acc-archive',
      status: 200,
      input_tokens: 100,
      output_tokens: 50,
      total_cost: 5,
    })
    db.exec('COMMIT')

    const cutoff = '2026-02-01T00:00:00.000Z'
    const deleted = repo._pruneUsage(cutoff, { batchSize: 5 })
    assert.equal(deleted, 12)
    assert.equal(repo.count(), 1)
    const archived = db
      .prepare('SELECT total_cost, total_tokens FROM account_lifetime_usage_archive WHERE account_id = ?')
      .get('acc-archive')
    assert.equal(archived.total_cost, 3)
    assert.equal(archived.total_tokens, 180)
    assert.equal(repo._prunedThrough(), cutoff)
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('windowStats orders minute buckets ascending and repriceRangeAsync uses composite keyset + id-sorted UNNEST', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const sqls = []
    const origPrepare = db.prepare.bind(db)
    db.prepare = (sql) => {
      sqls.push(String(sql))
      return origPrepare(sql)
    }
    try {
      repo.windowStats({ since: '2026-01-01T00:00:00.000Z', until: '2026-01-01T01:00:00.000Z' })
    } finally {
      db.prepare = origPrepare
    }
    assert.ok(
      sqls.some((s) => /GROUP BY minute\s+ORDER BY minute ASC/i.test(s)),
      'windowStats must explicitly ORDER BY minute ASC for PG parity',
    )

    // Verify PG repriceRangeAsync path uses (created_at, id) keyset, id-sorted UNNEST UPDATE, and resets watermark.
    const pgQueries = []
    const fakePgDb = {
      engine: 'postgres',
      prepare: (s) => db.prepare(s),
    }
    const pgRepo = new UsageLogsRepo(fakePgDb)
    const fakePool = {
      async query(sql, params = []) {
        const text = String(sql)
        pgQueries.push({ sql: text, params })
        if (/SELECT id, created_at, model/i.test(text)) {
          return {
            rows: [
              {
                id: 'log-z',
                created_at: '2026-06-01T10:02:00.000Z',
                model: 'claude-sonnet-4-5',
                upstream_model: 'claude-sonnet-4-5',
                requested_model: 'claude-sonnet-4-5',
                input_tokens: 1000,
                output_tokens: 500,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                cache_creation_5m_tokens: 0,
                cache_creation_1h_tokens: 0,
                web_search_requests: 0,
                total_cost: 0,
                pricing_model: null,
              },
              {
                id: 'log-a',
                created_at: '2026-06-01T10:01:00.000Z',
                model: 'claude-sonnet-4-5',
                upstream_model: 'claude-sonnet-4-5',
                requested_model: 'claude-sonnet-4-5',
                input_tokens: 2000,
                output_tokens: 1000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                cache_creation_5m_tokens: 0,
                cache_creation_1h_tokens: 0,
                web_search_requests: 0,
                total_cost: 0,
                pricing_model: null,
              },
            ],
          }
        }
        return { rows: [], rowCount: 1 }
      },
      async connect() {
        return {
          async query(sql, params = []) {
            pgQueries.push({ sql: String(sql), params })
            return { rows: [{ locked: false }], rowCount: 1 }
          },
          release() {},
        }
      },
    }
    const res = await pgRepo.repriceRangeAsync({
      since: '2026-06-01T10:00:00.000Z',
      until: '2026-06-01T11:00:00.000Z',
      pgPool: fakePool,
      awaitAggregation: true,
    })
    assert.equal(res.rows, 2)
    assert.equal(res.changed, 2)
    const selectQ = pgQueries.find((q) => /SELECT id, created_at, model/i.test(q.sql))
    const updateQ = pgQueries.find((q) => /UPDATE usage_logs AS u/i.test(q.sql))
    const wmQ = pgQueries.find((q) => /UPDATE usage_dashboard_aggregation_watermark/i.test(q.sql))
    assert.ok(selectQ && /ORDER BY created_at DESC, id DESC/i.test(selectQ.sql))
    assert.ok(updateQ && /FROM UNNEST\(/i.test(updateQ.sql))
    assert.deepEqual(updateQ.params[0], ['log-a', 'log-z'], 'UNNEST UPDATE ids must be sorted ascending')
    assert.ok(wmQ, 'repriceRangeAsync must rewind dashboard aggregation watermark')
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('protocolEntryStats uses a single SQL scan without keywords and matches protocolEntryStatsAsync', async (t) => {
  const { dir, db, repo } = await freshDb(t)
  try {
    const since = '2026-11-20T00:00:00.000Z'
    const routeVerdict = gateVerdict({
      kind: 'pass',
      by: 'jev',
      route: { kind: 'pool', target: 'pool_alpha', score: 0.7 },
    })
    seed(repo, [
      // Before `since` — must be excluded
      {
        created_at: '2026-11-19T23:59:59.000Z',
        path: '/v1/messages',
        status: 403,
        via: 'hard-regex',
        error_code: 'policy_blocked',
        error_message: '请求被协议拦截: oldword',
      },
      // Non-inference non-blocked — must be excluded
      {
        created_at: '2026-11-20T01:00:00.000Z',
        path: '/v1/models',
        status: 200,
      },
      // Warmup intercept on inference path — counted in total, excluded from passed/passes
      {
        created_at: '2026-11-20T01:05:00.000Z',
        path: '/v1/messages',
        via: 'warmup-intercept',
        status: 200,
      },
      // Passed inference with routed hop
      {
        created_at: '2026-11-20T01:10:00.000Z',
        path: '/v1/messages',
        status: 200,
        attempt_count: 1,
        intercept: routeVerdict,
      },
      // Passed inference with routed verdict but attempt_count=0 (not hopped -> not in routes)
      {
        created_at: '2026-11-20T01:12:00.000Z',
        path: '/v1/responses',
        status: 503,
        attempt_count: 0,
        error_message: 'distinct upstream error A',
        intercept: routeVerdict,
      },
      // Passed inference with upstream refusal
      {
        created_at: '2026-11-20T01:15:00.000Z',
        path: '/v1/chat/completions',
        status: 400,
        attempt_count: 1,
        error_code: 'content_filter_refusal',
        error_message: 'distinct upstream error B',
        intercept: gateVerdict({ kind: 'pass', by: 'regex' }),
      },
      // Blocked rows (two messages collapsing to keyword 'alpha', one to 'beta', one on non-inference path)
      {
        created_at: '2026-11-20T01:20:00.000Z',
        path: '/v1/messages',
        status: 403,
        via: 'hard-regex',
        final_state: 'policy_blocked',
        error_code: 'policy_blocked',
        error_message: '请求被协议拦截: rule-1: alpha',
        intercept: gateVerdict({ kind: 'block', by: 'hard-regex', keyword: 'alpha', rule: 'r1' }),
      },
      {
        created_at: '2026-11-20T01:21:00.000Z',
        path: '/v1/messages',
        status: 403,
        via: 'jev',
        final_state: 'policy_blocked',
        error_code: 'policy_blocked',
        error_message: '请求被协议拦截: rule-2: alpha',
        intercept: gateVerdict({ kind: 'block', by: 'jev', keyword: 'alpha', rule: 'r2' }),
      },
      {
        created_at: '2026-11-20T01:22:00.000Z',
        path: '/v1/other',
        status: 403,
        via: 'distill-detect',
        final_state: 'distill_blocked',
        error_code: 'distill_blocked',
        error_message: '请求被协议拦截: beta',
        intercept: gateVerdict({ kind: 'block', by: 'distill', keyword: 'beta' }),
      },
      // Blocked row with empty error_message — counted in blocked/blocks
      {
        created_at: '2026-11-20T01:23:00.000Z',
        path: '/v1/messages',
        status: 503,
        via: 'refusal-guard',
        final_state: 'refusal_device',
        error_code: 'refusal_guard',
        error_message: '',
        intercept: gateVerdict({ kind: 'block', by: 'refusal', keyword: 'device' }),
      },
    ])

    // Count exact SQL statements prepared during protocolEntryStats()
    const preparedSqls = []
    const origPrepare = db.prepare.bind(db)
    db.prepare = (sql) => {
      preparedSqls.push(sql)
      return origPrepare(sql)
    }
    let syncStats
    try {
      syncStats = repo.protocolEntryStats({ since })
    } finally {
      db.prepare = origPrepare
    }

    assert.equal(preparedSqls.length, 1, 'protocolEntryStats must execute only 1 single-scan SQL query')
    assert.doesNotMatch(preparedSqls[0], /LIMIT\s+50/i, 'separate keywords SQL must be removed')

    // Verify SQL translates cleanly to PostgreSQL ($1 bind, no residual ?)
    const translated = translateSqliteToPg(preparedSqls[0])
    assert.equal(translated.special, null)
    assert.match(translated.sql, /\$1/)
    assert.doesNotMatch(translated.sql, /\?/)

    assert.equal(syncStats.since, since)
    assert.equal(syncStats.total, 8)
    assert.equal(syncStats.blocked, 4)
    assert.equal(syncStats.passed, 3)
    assert.equal(syncStats.upstreamRefusals, 1)
    assert.equal(Object.hasOwn(syncStats, 'keywords'), false, 'dead keywords field must not be emitted')
    assert.deepEqual(syncStats.routes, [{ kind: 'pool', target: 'pool_alpha', count: 1 }])
    assert.equal(
      syncStats.blocks.reduce((sum, r) => sum + r.count, 0),
      4,
    )
    assert.equal(
      syncStats.passes.reduce((sum, r) => sum + r.count, 0),
      3,
    )

    // Fallback path (no pgPool / isolated SQLite): degrades to sync and matches identically
    let fallbackCalls = 0
    const origSync = repo.protocolEntryStats.bind(repo)
    repo.protocolEntryStats = (opts) => {
      fallbackCalls += 1
      return origSync(opts)
    }
    try {
      const fallbackStats = await repo.protocolEntryStatsAsync({ since })
      assert.equal(fallbackCalls, 1)
      assert.deepEqual(fallbackStats, syncStats)
    } finally {
      repo.protocolEntryStats = origSync
    }

    // Async pgPool path via _readRowsAsync (simulate PG returning bigint strings)
    const asyncSqls = []
    repo._readRowsAsync = async (sql, params) => {
      asyncSqls.push({ sql, params })
      return db
        .prepare(sql)
        .all(...params)
        .map((row) => ({
          ...row,
          blocked: String(row.blocked),
          hopped: String(row.hopped),
          warmup: String(row.warmup),
          count: String(row.count),
          upstream_refusals: String(row.upstream_refusals),
        }))
    }
    const asyncStats = await repo.protocolEntryStatsAsync({ since })
    assert.equal(asyncSqls.length, 1, 'protocolEntryStatsAsync must issue only 1 async query')
    assert.deepEqual(asyncSqls[0].params, [since])
    assert.deepEqual(asyncStats, syncStats)
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
